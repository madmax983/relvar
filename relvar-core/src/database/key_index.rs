//! In-memory key index for O(1) key-constraint lookups.
//!
//! The [`Database`](crate::database::Database) maintains a [`KeyIndex`]
//! mapping each relation name, then each of its key attribute lists, to the
//! set of key values currently present in the relation. Key validation on
//! insert consults this index instead of loading the whole relation, which
//! keeps insertion O(1) per tuple rather than O(N).
//!
//! The index is:
//! - populated when key constraints are set
//!   ([`Database::set_key_constraints`](crate::database::Database::set_key_constraints)),
//! - updated on every write path ([`Database::insert`](crate::database::Database::insert),
//!   [`Database::bulk_insert`](crate::database::Database::bulk_insert),
//!   [`Database::delete`](crate::database::Database::delete),
//!   [`Database::update`](crate::database::Database::update)),
//! - cleared on [`Database::drop_relvar`](crate::database::Database::drop_relvar),
//! - put back when a transaction rolls back
//!   ([`Database::rollback`](crate::database::Database::rollback)), from an
//!   undo log of the transaction's changes to it (ADR 0012),
//! - dropped for a relation whenever a write to it fails part way or
//!   cannot be undone, so it is rebuilt from storage on next use.
//!
//! Besides one entry per declared key, a relation with foreign keys to
//! other relvars has one *reference entry* per foreign key: the set of its
//! referencing values, permuted into the referenced key's attribute order
//! ([`reference_attribute_lists`]). When a statement changes the referenced
//! relvar but not the referencing one, the foreign key holds exactly when
//! that set is a subset of the new value's keys (ADR 0010), so the
//! referencing relvar is not loaded. A reference entry is kept by exactly
//! the same paths as a key entry: it is one more projection of the same
//! relation.
//!
//! Invariant: while an entry `(R, K)` is present it holds exactly the
//! `K`-values of `R`'s current value as this `Database` sees it. Key checks
//! need "no missing values" (else a duplicate slips in); foreign-key checks
//! on insert probe the referenced key's entry too (ADR 0005), so they also
//! need "no phantom values" (else a dangling reference slips in). An absent
//! entry claims nothing: callers rebuild it or fall back to a load.
//!
//! This lives at the `Database` layer rather than on the [`StorageEngine`]
//! trait so both the in-memory and persistent engines benefit without any
//! trait changes.

use crate::collections::{HashMap, HashSet};
use crate::constraints::{
    ConstraintManager, ConstraintManagerError, ForeignKey, KeyConstraintError,
};
use crate::database::Database;
use crate::database::dml::RelationChange;
use crate::error::DatabaseError;
use crate::storage_engine::StorageEngine;
use crate::values::{Relation, ScalarValue, Tuple};
use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;

/// In-memory index of key and reference values, per relation.
///
/// Maps a relation name to its [`RelationIndex`]. A relation is present
/// only with an entry for *every* one of its current index lists (its keys,
/// then its foreign keys' reference lists), so "is the relation indexed?"
/// is one borrowed lookup. Used for O(1) key-constraint lookups on insert
/// and for foreign-key checks in both directions (ADR 0005, ADR 0010).
pub(crate) type KeyIndex = HashMap<String, RelationIndex>;

/// The index entries of one relation, one per index list, in the order
/// [`index_attribute_lists`] gives: the key lists (primary key first, as
/// [`key_attribute_lists`] orders them), then the reference lists. Insert
/// plans stage values positionally in this order, so a relation has few
/// lists and they are found by a short scan, not by hashing.
#[derive(Debug, Clone, Default)]
pub(crate) struct RelationIndex {
    pub(crate) lists: Vec<IndexedList>,
}

/// One index list's entry: the list's values in every tuple of the
/// relation, as a set.
#[derive(Debug, Clone)]
pub(crate) struct IndexedList {
    pub(crate) kind: ListKind,
    pub(crate) attributes: Vec<String>,
    pub(crate) values: HashSet<Vec<ScalarValue>>,
}

/// What an index list is kept for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ListKind {
    /// The primary key: each value belongs to exactly one tuple.
    PrimaryKey,
    /// A candidate key: each value belongs to exactly one tuple.
    CandidateKey,
    /// The referencing values of a foreign key, which several tuples may
    /// share.
    Reference,
}

/// What one statement changes in one index list: `removed` are values the
/// list holds and no tuple has after the statement, `added` are values it
/// does not hold and some tuple has after it. Applying it to the list for
/// the old value gives the list for the new one
/// (`verify/verus/key_index_delta.rs`, `theorem_delta_exact`).
#[derive(Debug, Default)]
pub(crate) struct ListDelta {
    removed: Vec<Vec<ScalarValue>>,
    added: Vec<Vec<ScalarValue>>,
}

impl RelationIndex {
    /// The entry for `attributes`, if the relation indexes that list.
    pub(crate) fn entry(&self, attributes: &[String]) -> Option<&HashSet<Vec<ScalarValue>>> {
        self.lists
            .iter()
            .find(|list| list.attributes == attributes)
            .map(|list| &list.values)
    }
}

/// Values staged for index insertion: one tuple's values for each of its
/// relation's index lists, in [`RelationIndex`] order.
///
/// Produced during validation and applied to the index only after the
/// corresponding write succeeds, so a failed write cannot leave phantom
/// entries behind.
pub(crate) type StagedKeyValues = Vec<Vec<ScalarValue>>;

/// Extract the key values for `key_attributes` from `tuple`.
///
/// Mirrors [`CandidateKey`](crate::constraints::CandidateKey)'s extraction so
/// index entries compare equal to what constraint validation checks.
///
/// v0.11: `pub(crate)` so the prepared insert validation plan can reuse it.
pub(crate) fn extract_key_values(
    key_attributes: &[String],
    tuple: &Tuple,
) -> Result<Vec<ScalarValue>, KeyConstraintError> {
    let mut values = Vec::with_capacity(key_attributes.len());
    for attr in key_attributes {
        match tuple.get(attr) {
            Some(value) => values.push(value.clone()),
            None => return Err(KeyConstraintError::TupleMissingAttribute(attr.clone())),
        }
    }
    Ok(values)
}

/// Key attribute lists for a relation, primary key first.
///
/// Returns `None` when the relation has no key constraints.
///
/// v0.11: `pub(crate)` so the prepared insert validation plan shares the
/// key-ordering logic.
pub(crate) fn key_attribute_lists<E: StorageEngine>(
    db: &Database<E>,
    relation_name: &str,
) -> Option<Vec<(bool, Vec<String>)>> {
    let constraints = db.constraints.get_key_constraints(relation_name)?;
    let mut lists = Vec::new();
    if let Some(pk) = constraints.primary_key() {
        // `true` marks the primary key for violation error reporting.
        lists.push((true, pk.attributes().to_vec()));
    }
    for ck in constraints.candidate_keys() {
        lists.push((false, ck.attributes().to_vec()));
    }
    Some(lists)
}

/// The declared key of `fk`'s referenced relvar that `fk` references, and
/// `fk`'s referencing attributes permuted into that key's attribute order.
///
/// A foreign key references exactly one declared key, compared as sets
/// (`validate_foreign_key_declaration`), but may list the attributes in
/// another order. Position `j` of the returned list names the referencing
/// attribute that maps to the key's `j`-th attribute, so the referencing
/// values taken in that order compare equal to the matching referenced
/// tuple's key-index vector (`verify/verus/fk_probe.rs`,
/// `lemma_probe_vector_matches`).
///
/// `None` when no declared key of the referenced relvar has exactly the
/// referenced attributes.
pub(crate) fn foreign_key_alignment<'a>(
    constraints: &'a ConstraintManager,
    fk: &'a ForeignKey,
) -> Option<(&'a [String], Vec<&'a String>)> {
    let referenced_attributes = fk.referenced_attributes();
    let key_constraints = constraints.get_key_constraints(fk.referenced_relation_name())?;
    let key_attributes = key_constraints
        .primary_key()
        .map(|pk| pk.attributes())
        .into_iter()
        .chain(
            key_constraints
                .candidate_keys()
                .iter()
                .map(|ck| ck.attributes()),
        )
        .find(|key| {
            key.len() == referenced_attributes.len()
                && key.iter().all(|a| referenced_attributes.contains(a))
        })?;
    let mut aligned = Vec::with_capacity(key_attributes.len());
    for key_attribute in key_attributes {
        let position = referenced_attributes
            .iter()
            .position(|a| a == key_attribute)?;
        aligned.push(fk.foreign_key_attributes().get(position)?);
    }
    Some((key_attributes, aligned))
}

/// The attribute lists of `relation_name`'s reference entries: for each of
/// its foreign keys to *another* relvar, the referencing attributes in the
/// referenced key's attribute order ([`foreign_key_alignment`]), each list
/// once and none equal to one of the relation's own key lists (that entry
/// already holds the same projection).
///
/// Self-referencing foreign keys have none: their referenced side is the
/// relation's own new value, which the statement check has in hand.
pub(crate) fn reference_attribute_lists(
    constraints: &ConstraintManager,
    relation_name: &str,
) -> Vec<Vec<String>> {
    let Some(foreign_keys) = constraints.get_foreign_key_constraints(relation_name) else {
        return Vec::new();
    };
    let key_lists = constraints.get_key_constraints(relation_name);
    let is_key_list = |list: &[String]| {
        key_lists.is_some_and(|keys| {
            keys.primary_key().is_some_and(|pk| pk.attributes() == list)
                || keys
                    .candidate_keys()
                    .iter()
                    .any(|ck| ck.attributes() == list)
        })
    };
    let mut lists: Vec<Vec<String>> = Vec::new();
    for fk in foreign_keys.foreign_keys() {
        if fk.referenced_relation_name() == relation_name {
            continue;
        }
        let Some((_, aligned)) = foreign_key_alignment(constraints, fk) else {
            continue;
        };
        let list: Vec<String> = aligned.into_iter().cloned().collect();
        if !is_key_list(&list) && !lists.contains(&list) {
            lists.push(list);
        }
    }
    lists
}

/// Every attribute list the index keeps an entry for: the relation's key
/// lists, then its reference lists.
fn index_attribute_lists<E: StorageEngine>(
    db: &Database<E>,
    relation_name: &str,
) -> Vec<(ListKind, Vec<String>)> {
    let mut lists: Vec<(ListKind, Vec<String>)> = key_attribute_lists(db, relation_name)
        .unwrap_or_default()
        .into_iter()
        .map(|(is_primary, attributes)| {
            let kind = if is_primary {
                ListKind::PrimaryKey
            } else {
                ListKind::CandidateKey
            };
            (kind, attributes)
        })
        .collect();
    lists.extend(
        reference_attribute_lists(&db.constraints, relation_name)
            .into_iter()
            .map(|attributes| (ListKind::Reference, attributes)),
    );
    lists
}

/// The distinct `attributes` values of `relation`'s tuples.
pub(crate) fn key_values_of(
    attributes: &[String],
    relation: &Relation,
) -> Result<HashSet<Vec<ScalarValue>>, DatabaseError> {
    let mut values = HashSet::with_capacity(relation.cardinality());
    for tuple in relation.tuples() {
        values.insert(extract_key_values(attributes, tuple).map_err(key_extraction_error)?);
    }
    Ok(values)
}

/// Map a key-extraction failure the same way
/// [`ConstraintManager::validate_key_constraints_single_tuple`] does.
///
/// v0.11: `pub(crate)` so the prepared insert validation plan can reuse it.
pub(crate) fn key_extraction_error(error: KeyConstraintError) -> DatabaseError {
    DatabaseError::Constraint(ConstraintManagerError::TransactionError(error.to_string()))
}

impl<E: StorageEngine> Database<E> {
    /// Rebuild the key index entries for a relation from its stored data.
    ///
    /// Drops any existing entries for the relation first, so this also
    /// handles key constraints being replaced.
    pub(crate) fn rebuild_key_index(&mut self, relation_name: &str) -> Result<(), DatabaseError> {
        if index_attribute_lists(self, relation_name).is_empty() {
            // Nothing to index: skip the load.
            self.set_relation_index(relation_name, Some(RelationIndex::default()));
            return Ok(());
        }
        let relation = self.engine.load_relation(relation_name)?;
        self.rebuild_key_index_from(relation_name, &relation)
    }

    /// Rebuild the key index entries for a relation from an in-hand copy.
    ///
    /// For callers that already hold the relation and would otherwise pay
    /// for a redundant load.
    pub(crate) fn rebuild_key_index_from(
        &mut self,
        relation_name: &str,
        relation: &Relation,
    ) -> Result<(), DatabaseError> {
        self.remove_key_index(relation_name);
        let mut index = RelationIndex::default();
        for (kind, attributes) in index_attribute_lists(self, relation_name) {
            let values = key_values_of(&attributes, relation)?;
            index.lists.push(IndexedList {
                kind,
                attributes,
                values,
            });
        }
        self.set_relation_index(relation_name, Some(index));
        Ok(())
    }

    /// Replaces the relation's whole index (`None` drops it), recording the
    /// old one if a transaction may have to restore it.
    fn set_relation_index(&mut self, relation_name: &str, index: Option<RelationIndex>) {
        let before = match index {
            Some(index) => self.key_index.insert(relation_name.to_string(), index),
            None => self.key_index.remove(relation_name),
        };
        if let Some(undo) = &mut self.key_index_undo {
            undo.note_whole(relation_name, before);
        }
    }

    /// What replacing `current`, the relation's value, by `current` without
    /// `change.removed` and with `change.added` does to each of the
    /// relation's index lists, in order. Building the index first if it is
    /// absent is the caller's job.
    ///
    /// # Performance
    ///
    /// O(changed tuples), plus one pass over `current` for each foreign key
    /// whose referencing value left some tuple: another tuple may still
    /// have it.
    pub(crate) fn key_index_delta(
        &self,
        relation_name: &str,
        current: &Relation,
        change: &RelationChange,
    ) -> Result<Vec<ListDelta>, DatabaseError> {
        let Some(index) = self.key_index.get(relation_name) else {
            return Ok(Vec::new());
        };
        let mut deltas = Vec::with_capacity(index.lists.len());
        for list in &index.lists {
            let added = key_values_of(&list.attributes, &change.added)?;
            let mut removed = key_values_of(&list.attributes, &change.removed)?;
            removed.retain(|values| !added.contains(values));
            if list.kind == ListKind::Reference && !removed.is_empty() {
                for tuple in current.tuples() {
                    if removed.is_empty() {
                        break;
                    }
                    let values = extract_key_values(&list.attributes, tuple)
                        .map_err(key_extraction_error)?;
                    if removed.contains(&values) && !change.removed.contains(tuple) {
                        removed.remove(&values);
                    }
                }
            }
            deltas.push(ListDelta {
                removed: removed.into_iter().collect(),
                added: added
                    .into_iter()
                    .filter(|values| !list.values.contains(values))
                    .collect(),
            });
        }
        Ok(deltas)
    }

    /// Applies a [`key_index_delta`](Self::key_index_delta) once the write
    /// it was computed for has taken effect.
    pub(crate) fn apply_key_index_delta(&mut self, relation_name: &str, deltas: Vec<ListDelta>) {
        let Some(index) = self.key_index.get_mut(relation_name) else {
            return;
        };
        for (position, (list, delta)) in index.lists.iter_mut().zip(deltas).enumerate() {
            for values in &delta.removed {
                list.values.remove(values);
            }
            match &mut self.key_index_undo {
                Some(undo) => {
                    list.values.extend(delta.added.iter().cloned());
                    undo.note_values(relation_name, position, delta.removed, delta.added);
                }
                None => list.values.extend(delta.added),
            }
        }
    }

    /// Ensure index entries exist for every key and every reference list of
    /// the relation, building them lazily from stored data when missing.
    ///
    /// This is a safety net: the index is normally built eagerly when key
    /// constraints are set, but a relation whose entries were dropped (a
    /// failed write, a reopened database) heals itself on the next use
    /// instead of validating against stale entries.
    pub(crate) fn ensure_key_index(&mut self, relation_name: &str) -> Result<(), DatabaseError> {
        if !self.key_index.contains_key(relation_name) {
            self.rebuild_key_index(relation_name)?;
        }
        Ok(())
    }

    /// The entry for `attributes` of `relation_name`, if present.
    pub(crate) fn index_entry(
        &self,
        relation_name: &str,
        attributes: &[String],
    ) -> Option<&HashSet<Vec<ScalarValue>>> {
        self.key_index.get(relation_name)?.entry(attributes)
    }

    /// Warm the key-index entries of every relvar that `relation_name`'s
    /// foreign keys reference (other than itself), so the insert plan can
    /// decide those keys by an index probe (ADR 0005).
    ///
    /// Best effort: if warming a target fails, its entry stays absent and
    /// the insert plan falls back to loading the referenced relation, which
    /// raises the same error at the point the old per-tuple check did. That
    /// keeps error precedence unchanged.
    pub(crate) fn warm_foreign_key_targets(&mut self, relation_name: &str) {
        let Some(foreign_keys) = self.constraints.get_foreign_key_constraints(relation_name) else {
            return;
        };
        let targets: Vec<String> = foreign_keys
            .foreign_keys()
            .iter()
            .map(|fk| fk.referenced_relation_name())
            .filter(|target| *target != relation_name)
            .map(ToString::to_string)
            .collect();
        for target in targets {
            // Ignored on purpose; see the doc comment.
            let _ = self.ensure_key_index(&target);
        }
    }

    /// Warm the reference entries of every relvar that references one of
    /// `changed` through a foreign key and is not itself in `changed`, so
    /// the statement check can decide those foreign keys without loading
    /// the referencing relvar (ADR 0010).
    ///
    /// Best effort, like [`warm_foreign_key_targets`](Self::warm_foreign_key_targets):
    /// a target whose warm fails keeps no entry, and the check falls back
    /// to loading it, which raises the same error where it always did.
    pub(crate) fn warm_referencing_entries(&mut self, changed: &[&str]) {
        let mut referencing: Vec<String> = Vec::new();
        for name in changed {
            for (source, _) in self.constraints.referencing_foreign_keys(name) {
                if !changed.contains(&source.as_str()) && !referencing.contains(source) {
                    referencing.push(source.clone());
                }
            }
        }
        for source in referencing {
            // Ignored on purpose; see the doc comment.
            let _ = self.ensure_key_index(&source);
        }
    }

    /// Drop the index entries of every relvar whose foreign keys reference
    /// `relation_name`: their reference entries are in `relation_name`'s key
    /// order, which a redeclared key may change.
    pub(crate) fn remove_referencing_entries(&mut self, relation_name: &str) {
        let referencing: Vec<String> = self
            .constraints
            .referencing_foreign_keys(relation_name)
            .iter()
            .map(|(source, _)| source.clone())
            .collect();
        for source in referencing {
            self.remove_key_index(&source);
        }
    }

    /// Apply staged key and reference values to the index after a
    /// successful write, one [`StagedKeyValues`] per written tuple.
    ///
    /// Must only be called once the corresponding tuples are stored; never
    /// call it for a write that failed, or the index will hold phantom
    /// entries. Only a present index is updated: an absent one claims
    /// nothing, and starting one from the staged values alone would miss
    /// the values already stored. Staged values that do not line up with
    /// the relation's lists drop its index instead, to be rebuilt on use.
    pub(crate) fn apply_staged_key_values(
        &mut self,
        relation_name: &str,
        staged: impl IntoIterator<Item = StagedKeyValues>,
    ) {
        let Some(index) = self.key_index.get_mut(relation_name) else {
            return;
        };
        let mut undone: Vec<Vec<Vec<ScalarValue>>> = Vec::new();
        if self.key_index_undo.is_some() {
            undone.resize_with(index.lists.len(), Vec::new);
        }
        let mut aligned = true;
        for values in staged {
            if values.len() != index.lists.len() {
                aligned = false;
                break;
            }
            for (position, (list, values)) in index.lists.iter_mut().zip(values).enumerate() {
                match undone.get_mut(position) {
                    Some(undone) => {
                        if list.values.insert(values.clone()) {
                            undone.push(values);
                        }
                    }
                    None => {
                        list.values.insert(values);
                    }
                }
            }
        }
        if let Some(undo) = &mut self.key_index_undo {
            for (position, added) in undone.into_iter().enumerate() {
                undo.note_values(relation_name, position, Vec::new(), added);
            }
        }
        if !aligned {
            self.remove_key_index(relation_name);
        }
    }

    /// Drop all key index entries for a relation.
    pub(crate) fn remove_key_index(&mut self, relation_name: &str) {
        self.set_relation_index(relation_name, None);
    }

    /// Puts the key index back to its state at the start of the
    /// transaction that is ending without effect.
    pub(crate) fn restore_key_index(&mut self) {
        if let Some(undo) = self.key_index_undo.take() {
            undo.undo(&mut self.key_index);
        }
    }
}
