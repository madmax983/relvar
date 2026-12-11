//! Prepared per-batch constraint validation for the insert path (v0.11).
//!
//! Two prepared plans hoist every invariant lookup out of the per-tuple
//! validation loop:
//!
//! - [`InsertContentPlan`]: the relation heading (one `get_relation_metadata`
//!   per batch instead of per tuple) and the type/CHECK/foreign-key
//!   definition lookups. A foreign key to another relvar is decided by one
//!   probe of that relvar's [`KeyIndex`] entry for the referenced key (ADR
//!   0005): the entry holds exactly the key's values, so no referenced
//!   relation is loaded. Only when the entry is absent (the index could not
//!   be warmed) is the referenced relation loaded, lazily on the first
//!   tuple's content check and once per FK per batch, into a probe set.
//!   The laziness keeps load-failure precedence identical to the old
//!   per-tuple loader (a failing load still surfaces after the current
//!   tuple's heading/type/CHECK checks).
//! - [`InsertKeyPlan`]: the key attribute lists and key-index lookup keys
//!   (no per-tuple allocation of the `(relation name, key attributes)`
//!   lookup key).
//!
//! Semantics are identical to the unbatched validators: same checks, same
//! per-tuple order (heading, type, CHECK, foreign keys, then keys), same
//! errors. Callers run the content phase for every tuple before the key
//! phase, preserving the previous error precedence.

use crate::collections::{HashMap, HashSet};
use crate::constraints::{
    AttributeConstraints, CheckConstraints, ConstraintManagerError, ForeignKey,
    ForeignKeyConstraints, ForeignKeyError,
};
use crate::database::Database;
use crate::database::golden_rule::foreign_key_violation;
use crate::database::key_index::{
    KeyIndex, StagedKeyValues, extract_key_values, key_attribute_lists, key_extraction_error,
};
use crate::error::DatabaseError;
use crate::storage_engine::StorageEngine;
use crate::types::RelationType;
use crate::values::{ScalarValue, Tuple};
use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;

/// One foreign key with its referenced key combinations pre-built.
///
/// The probe set holds the referenced-attribute value combinations of every
/// tuple in the referenced relation, so per-tuple validation is a single
/// set-membership probe instead of a full relation scan.
struct PreparedForeignKey<'a> {
    foreign_key: &'a ForeignKey,
    referenced_keys: HashSet<Vec<ScalarValue>>,
}

/// One foreign key decided by probing the referenced relvar's key index.
///
/// The index entry holds the referenced key's values in *key attribute
/// order*, which may differ from the order the foreign key lists its
/// referenced attributes in. `probe_attributes` are the referencing
/// attributes permuted into key order: position `j` names the referencing
/// attribute that maps to the key's `j`-th attribute. Building the probe in
/// that order makes membership in the entry equivalent to "some referenced
/// tuple matches" (`verify/verus/fk_probe.rs`).
struct IndexedForeignKey<'a> {
    probe_attributes: Vec<&'a String>,
    referenced_keys: &'a HashSet<Vec<ScalarValue>>,
}

impl IndexedForeignKey<'_> {
    /// `Ok(true)` when `tuple` references no existing key value. Same
    /// missing-attribute error as
    /// [`ForeignKey::would_violate_against_set`].
    fn would_violate(&self, tuple: &Tuple) -> Result<bool, ConstraintManagerError> {
        let value_of = |attribute: &String| {
            tuple.get(attribute).ok_or_else(|| {
                ConstraintManagerError::ForeignKeyViolation(
                    ForeignKeyError::MissingAttribute(attribute.to_string()).to_string(),
                )
            })
        };
        if let [attribute] = self.probe_attributes.as_slice() {
            // `Vec<ScalarValue>` borrows as `[ScalarValue]`: no allocation.
            let value = value_of(attribute)?;
            return Ok(!self.referenced_keys.contains(core::slice::from_ref(value)));
        }
        let mut values = Vec::with_capacity(self.probe_attributes.len());
        for attribute in &self.probe_attributes {
            values.push(value_of(attribute)?.clone());
        }
        Ok(!self.referenced_keys.contains(&values))
    }
}

/// How one foreign key to another relvar is decided.
enum ForeignKeyCheck<'a> {
    /// By a probe of the referenced relvar's key-index entry.
    Indexed(IndexedForeignKey<'a>),
    /// Against a probe set built from a load of the referenced relation,
    /// when the index entry was absent.
    Loaded(PreparedForeignKey<'a>),
}

impl ForeignKeyCheck<'_> {
    fn would_violate(&self, tuple: &Tuple) -> Result<bool, ConstraintManagerError> {
        match self {
            Self::Indexed(probe) => probe.would_violate(tuple),
            Self::Loaded(prepared) => prepared
                .foreign_key
                .would_violate_against_set(tuple, &prepared.referenced_keys)
                .map_err(|e| ConstraintManagerError::ForeignKeyViolation(e.to_string())),
        }
    }
}

/// The key-index entry for the key `fk` references, with the referencing
/// attributes permuted into that key's attribute order.
///
/// `None` when the referenced relvar has no declared key equal (as a set)
/// to the foreign key's referenced attributes, or when the index has no
/// entry for it; the caller then falls back to loading the relation.
fn indexed_foreign_key<'a, E: StorageEngine>(
    db: &'a Database<E>,
    fk: &'a ForeignKey,
) -> Option<IndexedForeignKey<'a>> {
    let referenced = fk.referenced_relation_name();
    let referenced_attributes = fk.referenced_attributes();
    let constraints = db.constraints.get_key_constraints(referenced)?;
    let key_attributes = constraints
        .primary_key()
        .map(|pk| pk.attributes())
        .into_iter()
        .chain(
            constraints
                .candidate_keys()
                .iter()
                .map(|ck| ck.attributes()),
        )
        .find(|key| {
            key.len() == referenced_attributes.len()
                && key.iter().all(|a| referenced_attributes.contains(a))
        })?;
    let mut probe_attributes = Vec::with_capacity(key_attributes.len());
    for key_attribute in key_attributes {
        let position = referenced_attributes
            .iter()
            .position(|a| a == key_attribute)?;
        probe_attributes.push(fk.foreign_key_attributes().get(position)?);
    }
    let (_, referenced_keys) = db
        .key_index
        .get_key_value(&(referenced.to_string(), key_attributes.to_vec()))?;
    Some(IndexedForeignKey {
        probe_attributes,
        referenced_keys,
    })
}

/// Prepared per-batch validation state for heading, type, CHECK, and
/// foreign-key constraints.
///
/// Construct with [`prepare`](Self::prepare), then call
/// [`validate_tuple_content`](Self::validate_tuple_content) per tuple.
/// Same order and errors as `ConstraintManager::validate_tuple_type`
/// followed by `validate_tuple_content_constraints`.
pub(crate) struct InsertContentPlan<'a, E: StorageEngine> {
    db: &'a Database<E>,
    engine: &'a E,
    relation_name: String,
    relation_type: RelationType,
    type_constraints: Option<&'a HashMap<String, AttributeConstraints>>,
    check_constraints: Option<&'a CheckConstraints>,
    fk_constraints: Option<&'a ForeignKeyConstraints>,
    /// Foreign keys to other relvars, in declaration order.
    other_fks: Vec<ForeignKeyCheck<'a>>,
    /// Foreign keys from the relation to itself. They are checked by
    /// [`validate_self_references`](Self::validate_self_references) once the
    /// whole batch is known, because a batch tuple may reference another
    /// batch tuple (or itself).
    self_referencing_fks: Vec<PreparedForeignKey<'a>>,
    fks_prepared: bool,
}

impl<'a, E: StorageEngine> InsertContentPlan<'a, E> {
    /// Prepare content validation for inserting into `relation_name`.
    ///
    /// Fetches the heading once and resolves the type/CHECK/foreign-key
    /// definitions once. Referenced relations are loaded on the first
    /// [`validate_tuple_content`](Self::validate_tuple_content) call.
    pub(crate) fn prepare(db: &'a Database<E>, relation_name: &str) -> Result<Self, DatabaseError> {
        let metadata = db.engine.get_relation_metadata(relation_name)?;
        Ok(Self {
            db,
            engine: &db.engine,
            relation_name: relation_name.to_string(),
            relation_type: metadata.relation_type,
            type_constraints: db.constraints.get_type_constraints(relation_name),
            check_constraints: db.constraints.get_check_constraints(relation_name),
            fk_constraints: db.constraints.get_foreign_key_constraints(relation_name),
            other_fks: Vec::new(),
            self_referencing_fks: Vec::new(),
            fks_prepared: false,
        })
    }

    /// Validate heading conformance, type constraints, CHECK constraints,
    /// and foreign keys for one tuple.
    pub(crate) fn validate_tuple_content(&mut self, tuple: &Tuple) -> Result<(), DatabaseError> {
        if !tuple.conforms_to(self.relation_type.tuple_type()) {
            return Err(DatabaseError::Constraint(
                ConstraintManagerError::TupleMismatch,
            ));
        }

        if let Some(attr_constraints) = self.type_constraints {
            for (attr_name, constraints) in attr_constraints {
                if let Some(value) = tuple.get(attr_name)
                    && !constraints.is_satisfied_by(value).map_err(|e| {
                        ConstraintManagerError::TypeConstraintViolation(e.to_string())
                    })?
                {
                    return Err(DatabaseError::Constraint(
                        ConstraintManagerError::TypeConstraintViolation(format!(
                            "Attribute {} violates constraint",
                            attr_name
                        )),
                    ));
                }
            }
        }

        if let Some(check_constraints) = self.check_constraints {
            check_constraints.are_all_satisfied_by(tuple).map_err(|e| {
                DatabaseError::Constraint(ConstraintManagerError::CheckConstraintViolation(e))
            })?;
        }

        // Resolve each foreign key once per batch, on first use. A key to
        // another relvar probes that relvar's key-index entry; only when the
        // entry is absent is the referenced relation loaded into a probe
        // set. Lazy so a load failure surfaces exactly where the old
        // per-tuple loader raised it.
        if !self.fks_prepared {
            self.fks_prepared = true;
            if let Some(fk_constraints) = self.fk_constraints {
                let mut other = Vec::with_capacity(fk_constraints.foreign_keys().len());
                let mut self_referencing = Vec::new();
                for fk in fk_constraints.foreign_keys() {
                    let is_self = fk.referenced_relation_name() == self.relation_name;
                    if !is_self && let Some(probe) = indexed_foreign_key(self.db, fk) {
                        other.push(ForeignKeyCheck::Indexed(probe));
                        continue;
                    }
                    let referenced = self.engine.load_relation(fk.referenced_relation_name())?;
                    let referenced_keys = fk
                        .referenced_key_set(&referenced)
                        .map_err(|e| ConstraintManagerError::ForeignKeyViolation(e.to_string()))?;
                    let prepared = PreparedForeignKey {
                        foreign_key: fk,
                        referenced_keys,
                    };
                    if is_self {
                        self_referencing.push(prepared);
                    } else {
                        other.push(ForeignKeyCheck::Loaded(prepared));
                    }
                }
                self.other_fks = other;
                self.self_referencing_fks = self_referencing;
            }
        }

        for check in &self.other_fks {
            if check.would_violate(tuple)? {
                return Err(DatabaseError::Constraint(
                    ConstraintManagerError::ForeignKeyViolation(
                        "Foreign key constraint violated".to_string(),
                    ),
                ));
            }
        }

        Ok(())
    }

    /// Validate the relation's foreign keys to itself against the candidate
    /// post-insert state (TTM RM Prescription 23).
    ///
    /// Call once, after [`validate_tuple_content`](Self::validate_tuple_content)
    /// succeeded for every tuple of `batch`. The referenced side of a
    /// self-referencing foreign key is the relation *after* the insert, so
    /// the probe set is the existing key values plus the batch's own: a
    /// tuple may reference itself or another tuple of the same batch.
    pub(crate) fn validate_self_references(
        &mut self,
        batch: &[Tuple],
    ) -> Result<(), DatabaseError> {
        for prepared in &mut self.self_referencing_fks {
            let referenced_attributes = prepared.foreign_key.referenced_attributes();
            for tuple in batch {
                let mut values = Vec::with_capacity(referenced_attributes.len());
                for attribute in referenced_attributes {
                    let value = tuple.get(attribute).ok_or_else(|| {
                        ConstraintManagerError::ForeignKeyViolation(format!(
                            "Missing attribute in tuple: {attribute}"
                        ))
                    })?;
                    values.push(value.clone());
                }
                prepared.referenced_keys.insert(values);
            }
            for tuple in batch {
                if prepared
                    .foreign_key
                    .would_violate_against_set(tuple, &prepared.referenced_keys)
                    .map_err(|e| ConstraintManagerError::ForeignKeyViolation(e.to_string()))?
                {
                    return Err(foreign_key_violation(
                        &self.relation_name,
                        prepared.foreign_key,
                    ));
                }
            }
        }
        Ok(())
    }
}

/// One key constraint with its index lookup key precomputed.
struct PlannedKey {
    /// Whether this is the primary key (selects the violation error).
    is_primary: bool,
    /// Key attributes, cloned once per batch.
    attributes: Vec<String>,
    /// Precomputed `(relation name, key attributes)` index lookup key.
    index_key: (String, Vec<String>),
}

impl PlannedKey {
    fn new(relation_name: &str, is_primary: bool, attributes: &[String]) -> Self {
        let attributes = attributes.to_vec();
        Self {
            is_primary,
            index_key: (relation_name.to_string(), attributes.clone()),
            attributes,
        }
    }
}

/// Prepared per-batch validation state for key constraints.
///
/// Fully owned (no borrows): build with [`prepare`](Self::prepare) after
/// the content phase and after warming the key index, then call
/// [`validate_tuple_keys`](Self::validate_tuple_keys) per tuple. Same
/// errors as the previous per-tuple key validation.
pub(crate) struct InsertKeyPlan {
    planned_keys: Vec<PlannedKey>,
}

impl InsertKeyPlan {
    /// Precompute the key attribute lists and index lookup keys for
    /// `relation_name`. The caller must have warmed the key index first
    /// (see `ensure_key_index`); no writes may happen between warming and
    /// the per-tuple checks.
    pub(crate) fn prepare<E: StorageEngine>(db: &Database<E>, relation_name: &str) -> Self {
        let mut planned_keys = Vec::new();
        // Primary key first, then candidate keys — the same ordering the
        // previous per-tuple validation used.
        if let Some(key_lists) = key_attribute_lists(db, relation_name) {
            for (is_primary, attributes) in key_lists {
                planned_keys.push(PlannedKey::new(relation_name, is_primary, &attributes));
            }
        }
        Self { planned_keys }
    }

    /// Validate key constraints for one tuple against the key index.
    ///
    /// `batch_sets` tracks key values seen earlier in the current batch (one
    /// set per key) so bulk inserts still catch within-batch duplicates.
    ///
    /// Returns the extracted key values staged for index insertion; the
    /// caller must apply them only after the corresponding write succeeds.
    pub(crate) fn validate_tuple_keys(
        &self,
        key_index: &KeyIndex,
        tuple: &Tuple,
        batch_sets: &mut Vec<HashSet<Vec<ScalarValue>>>,
    ) -> Result<StagedKeyValues, DatabaseError> {
        while batch_sets.len() < self.planned_keys.len() {
            batch_sets.push(HashSet::new());
        }

        let mut staged = Vec::with_capacity(self.planned_keys.len());
        for (planned, seen) in self.planned_keys.iter().zip(batch_sets.iter_mut()) {
            let values =
                extract_key_values(&planned.attributes, tuple).map_err(key_extraction_error)?;
            // The caller warmed the index before the key phase, so the
            // entry exists.
            debug_assert!(key_index.contains_key(&planned.index_key));
            let dominated = key_index
                .get(&planned.index_key)
                .is_some_and(|existing| existing.contains(&values))
                || !seen.insert(values.clone());
            if dominated {
                return Err(if planned.is_primary {
                    DatabaseError::Constraint(ConstraintManagerError::PrimaryKeyViolation)
                } else {
                    DatabaseError::Constraint(ConstraintManagerError::CandidateKeyViolation)
                });
            }
            staged.push((planned.attributes.clone(), values));
        }
        Ok(staged)
    }
}
