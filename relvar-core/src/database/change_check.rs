//! Validating a change to one relvar by looking at the change.
//!
//! The Golden Rule (TTM RM Prescription 23) asks whether the state *after* a
//! statement satisfies every constraint. The state before it does, because
//! every earlier statement was held to the same rule. So a constraint can
//! only fail through a tuple the statement adds or a referenced value it
//! takes away, and those are all this module looks at (ADR 0012):
//!
//! | constraint | what can break it | how it is decided |
//! |---|---|---|
//! | primary, candidate key | an added tuple | probe of the key index |
//! | type, CHECK | an added tuple | evaluated on that tuple |
//! | foreign key to another relvar | an added tuple | probe of the referenced key's index |
//! | foreign key from another relvar | a key value removed | probe of its reference entry |
//! | foreign key to itself | either | the whole new value |
//!
//! `verify/verus/delta_check.rs` proves that each decision equals checking
//! the whole new value.

use super::dml::RelationChange;
use super::golden_rule::{check_foreign_key, foreign_key_violation};
use super::insert_plan::indexed_foreign_key;
use super::key_index::{
    ListKind, extract_key_values, foreign_key_alignment, key_extraction_error, key_values_of,
};
use crate::collections::HashSet;
use crate::constraints::{ConstraintManagerError, ForeignKey};
use crate::database::Database;
use crate::error::DatabaseError;
use crate::storage_engine::StorageEngine;
use crate::values::Relation;
use alloc::string::String;
use alloc::vec::Vec;

impl<E: StorageEngine> Database<E> {
    /// Builds the index entries [`validate_change`](Self::validate_change)
    /// probes, where they are absent: the relvar's own (from `current`, its
    /// value), those of the relvars its added tuples reference, and those of
    /// the relvars that reference it.
    pub(crate) fn warm_key_indexes_for_change(
        &mut self,
        name: &str,
        current: &Relation,
        change: &RelationChange,
    ) -> Result<(), DatabaseError> {
        if !self.key_index.contains_key(name) {
            self.rebuild_key_index_from(name, current)?;
        }
        if !change.added.is_empty() {
            self.warm_foreign_key_targets(name);
        }
        if !change.removed.is_empty() {
            self.warm_referencing_entries(&[name]);
        }
        Ok(())
    }

    /// Checks that applying `change` to base relvar `name`, whose value is
    /// `current`, leaves every constraint except the database assertions
    /// satisfied.
    ///
    /// Requires that they are satisfied now, and that
    /// [`warm_key_indexes_for_change`](Self::warm_key_indexes_for_change)
    /// ran first.
    ///
    /// # Errors
    ///
    /// The violation as a [`DatabaseError::Constraint`], in the order keys,
    /// type and CHECK constraints, the relvar's own foreign keys, foreign
    /// keys that reference it; or a storage error if a relvar that is not
    /// indexed cannot be loaded.
    pub(crate) fn validate_change(
        &self,
        name: &str,
        current: &Relation,
        change: &RelationChange,
    ) -> Result<(), DatabaseError> {
        self.validate_added_keys(name, change)?;
        for tuple in change.added.tuples() {
            self.constraints.validate_type_constraints(name, tuple)?;
            self.constraints.validate_check_constraints(name, tuple)?;
        }

        let own = self
            .constraints
            .get_foreign_key_constraints(name)
            .map(|own| own.foreign_keys())
            .unwrap_or_default();
        for fk in own {
            if fk.referenced_relation_name() == name {
                let new_value = change.apply_to(current);
                check_foreign_key(name, fk, &new_value, &new_value)?;
            } else {
                self.validate_added_references(name, fk, change)?;
            }
        }

        for (referencing, fk) in self.constraints.referencing_foreign_keys(name) {
            if referencing != name {
                self.validate_removed_keys(referencing, fk, current, change)?;
            }
        }
        Ok(())
    }

    /// Checks that no added tuple repeats a key value that a tuple staying
    /// in the relvar, or another added tuple, has.
    fn validate_added_keys(
        &self,
        name: &str,
        change: &RelationChange,
    ) -> Result<(), DatabaseError> {
        if change.added.is_empty() {
            return Ok(());
        }
        let lists = self
            .key_index
            .get(name)
            .map(|index| index.lists.as_slice())
            .unwrap_or_default();
        for list in lists {
            let violation = match list.kind {
                ListKind::PrimaryKey => ConstraintManagerError::PrimaryKeyViolation,
                ListKind::CandidateKey => ConstraintManagerError::CandidateKeyViolation,
                ListKind::Reference => continue,
            };
            let freed = key_values_of(&list.attributes, &change.removed)?;
            let mut seen = HashSet::with_capacity(change.added.cardinality());
            for tuple in change.added.tuples() {
                let values =
                    extract_key_values(&list.attributes, tuple).map_err(key_extraction_error)?;
                let held = list.values.contains(&values) && !freed.contains(&values);
                if held || !seen.insert(values) {
                    return Err(violation.into());
                }
            }
        }
        Ok(())
    }

    /// Checks that every added tuple of `name` references an existing tuple
    /// through `fk`, a foreign key to another relvar.
    fn validate_added_references(
        &self,
        name: &str,
        fk: &ForeignKey,
        change: &RelationChange,
    ) -> Result<(), DatabaseError> {
        if change.added.is_empty() {
            return Ok(());
        }
        let Some(probe) = indexed_foreign_key(self, fk) else {
            let referenced = self.engine.load_relation(fk.referenced_relation_name())?;
            return check_foreign_key(name, fk, &change.added, &referenced);
        };
        for tuple in change.added.tuples() {
            if probe.would_violate(tuple)? {
                return Err(foreign_key_violation(name, fk));
            }
        }
        Ok(())
    }

    /// Checks that no tuple of `referencing` references, through `fk`, a key
    /// value the change takes away.
    fn validate_removed_keys(
        &self,
        referencing: &str,
        fk: &ForeignKey,
        current: &Relation,
        change: &RelationChange,
    ) -> Result<(), DatabaseError> {
        if change.removed.is_empty() {
            return Ok(());
        }
        let entry = foreign_key_alignment(&self.constraints, fk).and_then(|(key, aligned)| {
            let list: Vec<String> = aligned.into_iter().cloned().collect();
            Some((key, self.index_entry(referencing, &list)?))
        });
        let Some((key, references)) = entry else {
            let referencing_value = self.engine.load_relation(referencing)?;
            return check_foreign_key(
                referencing,
                fk,
                &referencing_value,
                &change.apply_to(current),
            );
        };
        let still_there = key_values_of(key, &change.added)?;
        for values in key_values_of(key, &change.removed)? {
            if references.contains(&values) && !still_there.contains(&values) {
                return Err(foreign_key_violation(referencing, fk));
            }
        }
        Ok(())
    }
}
