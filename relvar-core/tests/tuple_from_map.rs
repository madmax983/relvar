//! `Tuple::from_map`: building a tuple from an owned map (issue #1259).
//!
//! `from_map` must accept and reject exactly what `Tuple::new` does
//! (Verus: `lemma_conformance_check_exact` in `verify/verus/model.rs`), while
//! keeping the caller's map instead of rebuilding it.

use std::collections::BTreeMap;
use std::sync::Arc;

use proptest::prelude::*;
use relvar_core::types::{ScalarType, TupleType};
use relvar_core::values::{ScalarValue, Tuple, TupleError};

fn heading() -> Arc<TupleType> {
    Arc::new(
        TupleType::new()
            .with_attribute("id", ScalarType::Int)
            .with_attribute("name", ScalarType::String),
    )
}

fn values(pairs: &[(&str, ScalarValue)]) -> BTreeMap<String, ScalarValue> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_string(), value.clone()))
        .collect()
}

#[test]
fn from_map_builds_a_conforming_tuple() {
    let map = values(&[
        ("id", ScalarValue::Int(1)),
        ("name", ScalarValue::String("Alice".into())),
    ]);

    let tuple = Tuple::from_map(heading(), map.clone()).unwrap();

    assert_eq!(tuple, Tuple::new(heading(), map).unwrap());
}

#[test]
fn from_map_shares_the_heading_arc() {
    let heading = heading();
    let map = values(&[
        ("id", ScalarValue::Int(1)),
        ("name", ScalarValue::String("Alice".into())),
    ]);

    let _tuple = Tuple::from_map(Arc::clone(&heading), map).unwrap();

    // The tuple holds the caller's heading rather than a copy of it.
    assert_eq!(Arc::strong_count(&heading), 2);
}

#[test]
fn from_map_rejects_a_missing_attribute() {
    let map = values(&[("id", ScalarValue::Int(1))]);

    let result = Tuple::from_map(heading(), map);

    assert!(matches!(result, Err(TupleError::MissingValue(name)) if name == "name"));
}

#[test]
fn from_map_rejects_an_attribute_outside_the_heading() {
    let map = values(&[
        ("id", ScalarValue::Int(1)),
        ("name", ScalarValue::String("Alice".into())),
        ("age", ScalarValue::Int(30)),
    ]);

    let result = Tuple::from_map(heading(), map);

    assert!(matches!(result, Err(TupleError::AttributeNotFound(name)) if name == "age"));
}

/// Same count as the heading, but one name swapped for an unknown one: the
/// count shortcut must not mistake it for a conforming tuple.
#[test]
fn from_map_rejects_a_swapped_attribute_with_the_right_count() {
    let map = values(&[("id", ScalarValue::Int(1)), ("nam", ScalarValue::Int(2))]);

    let result = Tuple::from_map(heading(), map);

    assert!(matches!(result, Err(TupleError::AttributeNotFound(name)) if name == "nam"));
}

#[test]
fn from_map_rejects_a_type_mismatch() {
    let map = values(&[
        ("id", ScalarValue::String("one".into())),
        ("name", ScalarValue::String("Alice".into())),
    ]);

    let result = Tuple::from_map(heading(), map);

    assert!(matches!(result, Err(TupleError::TypeMismatch(name, _, _)) if name == "id"));
}

#[test]
fn from_map_builds_the_empty_tuple_of_the_empty_heading() {
    let tuple = Tuple::from_map(TupleType::new(), BTreeMap::new()).unwrap();

    assert_eq!(tuple.degree(), 0);
}

#[test]
fn from_map_rejects_any_value_for_the_empty_heading() {
    let map = values(&[("id", ScalarValue::Int(1))]);

    let result = Tuple::from_map(TupleType::new(), map);

    assert!(matches!(result, Err(TupleError::AttributeNotFound(_))));
}

fn arb_value() -> impl Strategy<Value = ScalarValue> {
    prop_oneof![
        any::<i64>().prop_map(ScalarValue::Int),
        any::<bool>().prop_map(ScalarValue::Bool),
        "[a-z]{0,3}".prop_map(ScalarValue::String),
    ]
}

fn arb_type() -> impl Strategy<Value = ScalarType> {
    prop_oneof![
        Just(ScalarType::Int),
        Just(ScalarType::Bool),
        Just(ScalarType::String),
    ]
}

proptest! {
    /// `from_map` and `Tuple::new` agree on every input: both accept with the
    /// same tuple, or both reject with the same error.
    #[test]
    fn from_map_agrees_with_new(
        attrs in prop::collection::btree_map("[a-d]", arb_type(), 0..4),
        map in prop::collection::btree_map("[a-e]", arb_value(), 0..5),
    ) {
        let heading = attrs
            .into_iter()
            .fold(TupleType::new(), |h, (name, ty)| h.with_attribute(name, ty));

        let via_new = Tuple::new(heading.clone(), map.clone());
        let via_from_map = Tuple::from_map(heading, map);

        // `TupleError` has no `PartialEq`; its `Debug` names the variant and
        // every field.
        prop_assert_eq!(format!("{via_from_map:?}"), format!("{via_new:?}"));
    }
}
