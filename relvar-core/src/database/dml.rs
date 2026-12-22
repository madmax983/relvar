//! Data Manipulation Language (DML) primitives.
//!
//! Pure functions computing what a `DELETE` or `UPDATE` changes in a
//! relation. They are decoupled from the `Database` struct and the storage
//! engine so they can be tested on their own.

use crate::collections::HashSet;
use crate::error::DatabaseError;
use crate::values::{Relation, Tuple};

/// The net difference between a relation's value before and after a
/// statement: the new value is the old one without `removed` and with
/// `added`.
///
/// Both parts are exact: every tuple of `removed` is in the old value and
/// not in the new one, every tuple of `added` is in the new value and not in
/// the old one. Every check that reads only the change relies on that
/// (`verify/verus/delta_check.rs`, `is_change`).
#[derive(Debug, Clone)]
pub(crate) struct RelationChange {
    pub(crate) removed: Relation,
    pub(crate) added: Relation,
}

impl RelationChange {
    /// The value `current` has after this change.
    pub(crate) fn apply_to(&self, current: &Relation) -> Relation {
        let mut value = current.clone();
        value.remove_all(&self.removed);
        value.extend_unchecked(&self.added);
        value
    }
}

/// What deleting the tuples that satisfy `predicate` changes in `current`.
pub(crate) fn change_of_delete<F>(current: &Relation, predicate: F) -> RelationChange
where
    F: Fn(&Tuple) -> bool,
{
    let relation_type = current.relation_type();
    let matching = current.tuples().filter(|tuple| predicate(tuple)).cloned();
    RelationChange {
        removed: Relation::from_body_unchecked(relation_type.clone(), matching.collect()),
        added: Relation::new(relation_type.clone()),
    }
}

/// What replacing each tuple that satisfies `predicate` by `updater`'s
/// result changes in `current`, and how many tuples satisfied `predicate`.
///
/// # Errors
///
/// [`DatabaseError::TupleMismatch`] if a replacement does not conform to the
/// relation's heading.
pub(crate) fn change_of_update<F, U>(
    current: &Relation,
    predicate: F,
    updater: U,
) -> Result<(RelationChange, usize), DatabaseError>
where
    F: Fn(&Tuple) -> bool,
    U: Fn(&Tuple) -> Tuple,
{
    let relation_type = current.relation_type();
    let mut matched = HashSet::new();
    let mut replacements = HashSet::new();
    let mut update_count = 0;
    for tuple in current.tuples().filter(|tuple| predicate(tuple)) {
        let replacement = updater(tuple);
        if !replacement.conforms_to(relation_type.tuple_type()) {
            return Err(DatabaseError::TupleMismatch);
        }
        replacements.insert(replacement);
        matched.insert(tuple.clone());
        update_count += 1;
    }
    // Net out tuples the update leaves in place: a replacement may equal a
    // matched tuple (its own or another's) or one the update did not touch.
    matched.retain(|tuple| !replacements.contains(tuple));
    replacements.retain(|tuple| !current.contains(tuple));
    let change = RelationChange {
        removed: Relation::from_body_unchecked(relation_type.clone(), matched),
        added: Relation::from_body_unchecked(relation_type.clone(), replacements),
    };
    Ok((change, update_count))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tuple;
    use crate::types::{RelationType, ScalarType, TupleType};

    #[test]
    fn test_change_of_delete() -> Result<(), Box<dyn core::error::Error>> {
        let heading = TupleType::new().with_attribute("id", ScalarType::Int);
        let rel_type = RelationType::new(heading);
        let mut rel = Relation::new(rel_type);
        rel.insert(tuple! { id: 1i64 })?;
        rel.insert(tuple! { id: 2i64 })?;

        // Delete id == 1
        let change = change_of_delete(&rel, |t| t.get_typed::<i64>("id").unwrap_or_default() == 1);
        let new_rel = change.apply_to(&rel);

        assert_eq!(change.removed.cardinality(), 1);
        assert!(change.added.is_empty());
        assert_eq!(new_rel.cardinality(), 1);
        assert_eq!(
            new_rel
                .tuples()
                .next()
                .unwrap()
                .get_typed::<i64>("id")
                .unwrap(),
            2
        );
        Ok(())
    }

    #[test]
    fn test_change_of_update() -> Result<(), Box<dyn core::error::Error>> {
        let heading = TupleType::new().with_attribute("id", ScalarType::Int);
        let rel_type = RelationType::new(heading);
        let mut rel = Relation::new(rel_type.clone());
        rel.insert(tuple! { id: 1i64 })?;
        rel.insert(tuple! { id: 2i64 })?;

        // Update id == 1 to id == 10
        let (change, count) = change_of_update(
            &rel,
            |t| t.get_typed::<i64>("id").unwrap_or_default() == 1,
            |_t| tuple! { id: 10i64 },
        )?;
        let new_rel = change.apply_to(&rel);

        assert_eq!(count, 1);
        assert_eq!(new_rel.cardinality(), 2);

        let mut ids: Vec<i64> = new_rel
            .tuples()
            .map(|t| t.get_typed::<i64>("id").unwrap_or_default())
            .collect();
        ids.sort();
        assert_eq!(ids, vec![2, 10]);
        Ok(())
    }

    #[test]
    fn test_change_of_update_no_match() -> Result<(), Box<dyn core::error::Error>> {
        let heading = TupleType::new().with_attribute("id", ScalarType::Int);
        let rel_type = RelationType::new(heading);
        let mut rel = Relation::new(rel_type.clone());
        rel.insert(tuple! { id: 1i64 })?;
        rel.insert(tuple! { id: 2i64 })?;

        // Update id == 3 to id == 10 (no match)
        let (change, count) = change_of_update(
            &rel,
            |t| t.get_typed::<i64>("id").unwrap_or_default() == 3,
            |_t| tuple! { id: 10i64 },
        )?;
        let new_rel = change.apply_to(&rel);

        assert_eq!(count, 0);
        assert_eq!(new_rel.cardinality(), 2);
        Ok(())
    }

    #[test]
    fn test_change_of_update_tuple_mismatch() -> Result<(), Box<dyn core::error::Error>> {
        let heading = TupleType::new().with_attribute("id", ScalarType::Int);
        let rel_type = RelationType::new(heading);
        let mut rel = Relation::new(rel_type.clone());
        rel.insert(tuple! { id: 1i64 })?;

        // Update id == 1 to wrong attribute
        let result = change_of_update(
            &rel,
            |t| t.get_typed::<i64>("id").unwrap_or_default() == 1,
            |_t| tuple! { wrong_id: 10i64 },
        );

        assert!(matches!(result, Err(DatabaseError::TupleMismatch)));
        Ok(())
    }

    fn ids(rel: &Relation) -> Vec<i64> {
        let mut ids: Vec<i64> = rel
            .tuples()
            .filter_map(|t| t.get_typed::<i64>("id"))
            .collect();
        ids.sort_unstable();
        ids
    }

    fn numbers(values: &[i64]) -> Relation {
        let heading = TupleType::new().with_attribute("id", ScalarType::Int);
        let tuples = values.iter().map(|&id| tuple! { id: id });
        Relation::from_tuples(RelationType::new(heading), tuples).unwrap()
    }

    #[test]
    fn an_identity_update_changes_nothing() {
        let (change, count) = change_of_update(&numbers(&[1, 2]), |_| true, Tuple::clone).unwrap();
        assert_eq!(count, 2);
        assert!(change.removed.is_empty() && change.added.is_empty());
    }

    #[test]
    fn a_shift_onto_other_matched_tuples_is_netted_out() {
        // {1, 2, 3} -> {2, 3, 4}: only 1 leaves and only 4 is new.
        let current = numbers(&[1, 2, 3]);
        let shift = |t: &Tuple| tuple! { id: t.get_typed::<i64>("id").unwrap() + 1 };
        let (change, count) = change_of_update(&current, |_| true, shift).unwrap();
        assert_eq!(count, 3);
        assert_eq!(ids(&change.removed), [1]);
        assert_eq!(ids(&change.added), [4]);
        assert_eq!(ids(&change.apply_to(&current)), [2, 3, 4]);
    }

    #[test]
    fn an_update_onto_an_untouched_tuple_only_removes() {
        let current = numbers(&[1, 2]);
        let is_one = |t: &Tuple| t.get_typed::<i64>("id") == Some(1);
        let (change, _) = change_of_update(&current, is_one, |_| tuple! { id: 2i64 }).unwrap();
        assert_eq!(ids(&change.removed), [1]);
        assert!(change.added.is_empty());
    }
}
