//! Tests for [`HeadingCache`]: decoding stored tuples against a shared heading
//! must give exactly what a full `Tuple` decode gives, including rejecting
//! tuples whose values do not conform to their heading (TTM Prescription 9 /
//! Proscription 1 stay enforced on the fast path).

use crate::storage::heap::*;
use proptest::prelude::*;
use relvar_core::tuple;
use relvar_core::types::{ScalarType, TupleType};
use relvar_core::values::ScalarValue;
use std::collections::BTreeMap;

fn encode(tuple: &Tuple) -> Vec<u8> {
    postcard::to_allocvec(tuple).unwrap()
}

/// Encodes a heading and values in `Tuple`'s wire shape without validating
/// them, to build records a well-behaved writer would never produce.
fn encode_raw(heading: &TupleType, values: &BTreeMap<String, ScalarValue>) -> Vec<u8> {
    postcard::to_allocvec(&(heading, values)).unwrap()
}

fn id_name_heading() -> TupleType {
    TupleType::new()
        .with_attribute("id", ScalarType::Int)
        .with_attribute("name", ScalarType::String)
}

#[test]
fn decodes_same_tuple_as_full_decode() {
    let mut cache = HeadingCache::default();
    for t in [
        tuple! { id: 1i64, name: "Alice" },
        tuple! { id: 2i64, name: "Bob" },
    ] {
        assert_eq!(cache.decode(&encode(&t)).unwrap(), t);
    }
}

#[test]
fn tuples_with_same_heading_share_it() {
    let mut cache = HeadingCache::default();
    let a = cache
        .decode(&encode(&tuple! { id: 1i64, name: "A" }))
        .unwrap();
    let b = cache
        .decode(&encode(&tuple! { id: 2i64, name: "B" }))
        .unwrap();
    assert!(std::ptr::eq(a.tuple_type(), b.tuple_type()));
}

#[test]
fn heading_change_mid_scan_decodes_correctly() {
    let mut cache = HeadingCache::default();
    let a = tuple! { id: 1i64, name: "A" };
    let b = tuple! { sku: "X-1", qty: 7i64 };
    let c = tuple! { id: 3i64, name: "C" };
    assert_eq!(cache.decode(&encode(&a)).unwrap(), a);
    assert_eq!(cache.decode(&encode(&b)).unwrap(), b);
    assert_eq!(cache.decode(&encode(&c)).unwrap(), c);
}

#[test]
fn rejects_type_mismatch_on_cache_hit() {
    let mut cache = HeadingCache::default();
    cache
        .decode(&encode(&tuple! { id: 1i64, name: "A" }))
        .unwrap();

    let mut values = BTreeMap::new();
    values.insert("id".to_string(), ScalarValue::String("not an int".into()));
    values.insert("name".to_string(), ScalarValue::String("B".into()));
    let bad = encode_raw(&id_name_heading(), &values);

    assert!(matches!(
        cache.decode(&bad),
        Err(HeapError::Serialization(_))
    ));
}

#[test]
fn rejects_missing_value_on_cache_miss() {
    let mut cache = HeadingCache::default();
    let mut values = BTreeMap::new();
    values.insert("id".to_string(), ScalarValue::Int(1));
    let bad = encode_raw(&id_name_heading(), &values);

    assert!(matches!(
        cache.decode(&bad),
        Err(HeapError::Serialization(_))
    ));
}

#[test]
fn rejects_truncated_record() {
    let mut cache = HeadingCache::default();
    let bytes = encode(&tuple! { id: 1i64, name: "Alice" });
    cache.decode(&bytes).unwrap();
    assert!(cache.decode(&bytes[..bytes.len() - 2]).is_err());
}

proptest! {
    /// Any interleaving of two headings decodes exactly like a full decode.
    #[test]
    fn matches_full_decode_for_any_interleaving(
        rows in proptest::collection::vec((any::<bool>(), any::<i64>(), "[a-z]{0,8}"), 0..40)
    ) {
        let mut cache = HeadingCache::default();
        for (first, n, s) in rows {
            let t = if first {
                tuple! { id: n, name: s.as_str() }
            } else {
                tuple! { sku: s.as_str(), qty: n, ok: true }
            };
            let bytes = encode(&t);
            let expected: Tuple = postcard::from_bytes(&bytes).unwrap();
            prop_assert_eq!(cache.decode(&bytes).unwrap(), expected);
        }
    }
}
