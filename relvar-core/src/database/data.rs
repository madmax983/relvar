//! Database Data Manipulation (DML) and Query operations.

use super::dml::{RelationChange, change_of_delete, change_of_update};
use super::insert_plan::{InsertContentPlan, InsertKeyPlan};
use super::key_index::StagedKeyValues;
use crate::collections::HashSet;
use crate::database::Database;
use crate::error::DatabaseError;
use crate::storage_engine::StorageEngine;
use crate::values::{Relation, ScalarValue, Tuple};
use alloc::string::ToString;
use alloc::vec::Vec;

impl<E: StorageEngine> Database<E> {
    /// - Any constraint is violated (Key, Foreign Key, Type, Check)
    /// - A database assertion is violated ([`DatabaseError::AssertionViolation`]);
    ///   the insert is rolled back
    /// # Examples
    ///
    /// ```
    /// use relvar_core::database::Database;
    /// use relvar_core::storage_engine::InMemoryEngine;
    /// use relvar_core::types::{RelationType, TupleType, ScalarType};
    /// use relvar_core::tuple;
    ///
    /// let mut db = Database::new(InMemoryEngine::new());
    /// let heading = TupleType::new().with_attribute("id", ScalarType::Int);
    /// db.create_relvar("USERS", RelationType::new(heading)).unwrap();
    ///
    /// db.insert("USERS", tuple!{ id: 1i64 }).unwrap();
    /// ```
    pub fn insert(&mut self, relation_name: &str, tuple: Tuple) -> Result<(), DatabaseError> {
        self.ensure_complete()?;
        self.ensure_not_virtual(relation_name)?;
        let staged_keys = self.validate_insert(relation_name, &tuple)?;

        // Guard the insert so it can be undone if a database assertion is
        // violated (no-op when no assertions are registered).
        let guard = self.begin_statement_guard(&[relation_name], false)?;

        // Insert into engine, restoring the pre-insert state if it fails.
        // The relation's key-index entries are dropped first: if the undo
        // fails too, storage may not match them any more.
        if let Err(op_error) = self.engine.insert_tuple(relation_name, tuple) {
            self.remove_key_index(relation_name);
            self.abort_statement(guard)?;
            return Err(op_error.into());
        }

        // Enforce database assertions against the post-insert state,
        // undoing the insert on violation.
        self.finish_statement(guard, &[relation_name])?;

        // The key index is updated only once the insert is fully committed:
        // a failed write or a rolled-back assertion must not leave phantom
        // index entries behind.
        self.apply_staged_key_values(relation_name, [staged_keys]);
        Ok(())
    }

    /// Insert many tuples into a base relvar in a single operation.
    ///
    /// The batch is atomic: every tuple is validated (heading conformance,
    /// type/CHECK/foreign-key constraints, and key uniqueness) before anything
    /// is written. If any tuple fails validation, the whole batch is rejected
    /// and the relation is left unchanged.
    ///
    /// TTM Proscription 2 (no duplicate tuples) holds: duplicate key values
    /// are rejected when key constraints exist, and fully duplicate tuples
    /// collapse to one via set semantics otherwise.
    ///
    /// # Performance
    ///
    /// Unlike calling [`insert`](Self::insert) in a loop, this validates key
    /// constraints against the in-memory key index instead of loading the
    /// relation per tuple, so total cost is O(N) in the batch size rather
    /// than O(N^2).
    ///
    /// # Errors
    ///
    /// Yields an error if:
    /// - The relation doesn't exist ([`DatabaseError::RelationNotFound`])
    /// - The relation is virtual ([`DatabaseError::CannotModifyVirtualRelvar`])
    /// - Any tuple doesn't match the relation type ([`DatabaseError::TupleMismatch`])
    /// - A key constraint is violated ([`crate::constraints::ConstraintManagerError::PrimaryKeyViolation`], [`crate::constraints::ConstraintManagerError::CandidateKeyViolation`])
    /// - A foreign key constraint is violated ([`crate::constraints::ConstraintManagerError::ForeignKeyViolation`])
    /// - A type constraint is violated ([`crate::constraints::ConstraintManagerError::TypeConstraintViolation`])
    /// - A CHECK constraint is violated ([`crate::constraints::ConstraintManagerError::CheckConstraintViolation`])
    ///
    /// A database assertion is violated ([`DatabaseError::AssertionViolation`]);
    /// the whole batch is rolled back.
    ///
    /// # Examples
    ///
    /// ```
    /// use relvar_core::database::Database;
    /// use relvar_core::storage_engine::InMemoryEngine;
    /// use relvar_core::types::{RelationType, TupleType, ScalarType};
    /// use relvar_core::tuple;
    ///
    /// let mut db = Database::new(InMemoryEngine::new());
    /// let heading = TupleType::new().with_attribute("id", ScalarType::Int);
    /// db.create_relvar("USERS", RelationType::new(heading)).unwrap();
    ///
    /// db.bulk_insert("USERS", vec![
    ///     tuple!{ id: 1i64 },
    ///     tuple!{ id: 2i64 },
    ///     tuple!{ id: 3i64 },
    /// ]).unwrap();
    /// assert_eq!(db.query("USERS").unwrap().cardinality(), 3);
    /// ```
    pub fn bulk_insert(
        &mut self,
        relation_name: &str,
        tuples: Vec<Tuple>,
    ) -> Result<(), DatabaseError> {
        self.ensure_complete()?;
        self.ensure_not_virtual(relation_name)?;
        if !self.engine.relation_exists(relation_name) {
            return Err(DatabaseError::RelationNotFound(relation_name.to_string()));
        }
        if tuples.is_empty() {
            return Ok(());
        }

        // Validate every tuple up front so a failure leaves the relation
        // unchanged (atomic batch). v0.11: the content plan hoists the
        // heading fetch and the type/CHECK/foreign-key definition lookups
        // out of the per-tuple loop (referenced relations are loaded once
        // per FK per batch, on first use); same checks, same order, same
        // errors.
        self.warm_foreign_key_targets(relation_name);
        let mut content_plan = InsertContentPlan::prepare(self, relation_name)?;
        for tuple in &tuples {
            content_plan.validate_tuple_content(tuple)?;
        }
        // Foreign keys to the relvar itself are checked against the
        // candidate post-insert state (existing tuples plus the batch).
        content_plan.validate_self_references(&tuples)?;

        // Check key constraints for the whole batch against the key index,
        // catching duplicates both against existing data and within the
        // batch. The key index is warmed once here (after the content
        // phase, preserving the previous error precedence) and the key
        // plan precomputes the attribute lists and index lookup keys.
        // Staged values are applied to the index only after all writes
        // below succeed.
        self.ensure_key_index(relation_name)?;
        let key_plan = InsertKeyPlan::prepare(self, relation_name);
        let mut batch_sets: Vec<HashSet<Vec<ScalarValue>>> = Vec::new();
        let mut staged_batch: Vec<StagedKeyValues> = Vec::with_capacity(tuples.len());
        for tuple in &tuples {
            staged_batch.push(key_plan.validate_tuple_keys(
                &self.key_index,
                tuple,
                &mut batch_sets,
            )?);
        }

        let relation_type = self
            .engine
            .get_relation_metadata(relation_name)?
            .relation_type;
        let nothing = Relation::new(relation_type.clone());
        // Validated above: every tuple conforms to the heading.
        let batch = Relation::from_tuples_unchecked(relation_type, tuples);

        // Guard the batch. Outside a user transaction the whole batch runs
        // inside a single engine transaction: any write failure or assertion
        // violation rolls it back. Inside a user transaction the writes join
        // that transaction; with assertions registered the pre-batch value
        // is kept so a violation undoes just this statement.
        let atomic = !self.in_transaction;
        let guard = self.begin_statement_guard(&[relation_name], atomic)?;

        // All validation passed: write the batch as one change, restoring
        // the pre-batch state if it fails.
        if let Err(write_error) = self.engine.apply_changes(relation_name, &nothing, &batch) {
            // A best-effort undo may fail, so the key index may no longer
            // describe storage: drop the relation's entries so they are
            // rebuilt on next use.
            self.remove_key_index(relation_name);
            // Best-effort undo; the original write error is what the caller
            // sees.
            let _ = self.abort_statement(guard);
            return Err(write_error.into());
        }

        // Enforce database assertions against the post-batch state, undoing
        // the batch on violation, then commit the batch's own transaction.
        self.finish_statement(guard, &[relation_name])?;

        // Publish the staged index entries only once the batch is fully
        // committed: a failed write or a rolled-back assertion must not
        // leave phantom entries in the key index.
        self.apply_staged_key_values(relation_name, staged_batch);
        Ok(())
    }

    /// Query a relation (base or virtual).
    ///
    /// # Examples
    ///
    /// ```
    /// use relvar_core::database::Database;
    /// use relvar_core::storage_engine::InMemoryEngine;
    /// use relvar_core::types::{TupleType, RelationType, ScalarType};
    /// use relvar_core::tuple;
    ///
    /// let mut db = Database::new(InMemoryEngine::new());
    /// let rel_type = RelationType::new(
    ///     TupleType::new().with_attribute("id", ScalarType::Int)
    /// );
    /// db.create_relvar("TEST", rel_type).unwrap();
    /// db.insert("TEST", tuple! { id: 1i64 }).unwrap();
    ///
    /// let result = db.query("TEST").unwrap();
    /// assert_eq!(result.cardinality(), 1);
    /// ```
    ///
    /// # Errors
    ///
    /// Returns `DatabaseError::RelationNotFound` if the relation doesn't exist.
    /// # Examples
    ///
    /// ```
    /// use relvar_core::database::Database;
    /// use relvar_core::storage_engine::InMemoryEngine;
    /// use relvar_core::types::{RelationType, TupleType, ScalarType};
    /// use relvar_core::tuple;
    ///
    /// let mut db = Database::new(InMemoryEngine::new());
    /// let heading = TupleType::new().with_attribute("id", ScalarType::Int);
    /// db.create_relvar("USERS", RelationType::new(heading)).unwrap();
    /// db.insert("USERS", tuple!{ id: 1i64 }).unwrap();
    ///
    /// let rel = db.query("USERS").unwrap();
    /// assert_eq!(rel.cardinality(), 1);
    /// ```
    pub fn query(&self, relation_name: &str) -> Result<Relation, DatabaseError> {
        // Check if this is a virtual relvar
        if let Some(virtual_relvar) = self.virtual_relvars.get(relation_name) {
            return (virtual_relvar.evaluator)(self);
        }

        // Otherwise, load from engine
        Ok(self.engine.load_relation(relation_name)?)
    }

    /// Delete tuples matching a predicate.
    ///
    /// Obtains the total count of tuples removed from the relation.
    ///
    /// # Errors
    ///
    /// Yields an error if:
    /// - The relation doesn't exist ([`DatabaseError::RelationNotFound`])
    /// - Deleting the tuples would violate a foreign key constraint in another relation
    ///   ([`crate::constraints::ConstraintManagerError::ForeignKeyViolation`])
    /// - A database assertion is violated ([`DatabaseError::AssertionViolation`]);
    ///   the delete is rolled back
    ///
    /// # Performance
    ///
    /// The predicate is an arbitrary function, so the relation is scanned
    /// once to find the matching tuples: O(N) in its cardinality. Checking,
    /// writing and indexing the change then cost O(K) in the number of
    /// deleted tuples, except that a foreign key from the relation to itself
    /// is checked against the whole new value.
    ///
    /// # Examples
    ///
    /// ```
    /// use relvar_core::database::Database;
    /// use relvar_core::storage_engine::InMemoryEngine;
    /// use relvar_core::types::{TupleType, RelationType, ScalarType};
    /// use relvar_core::tuple;
    ///
    /// let mut db = Database::new(InMemoryEngine::new());
    /// let rel_type = RelationType::new(
    ///     TupleType::new().with_attribute("id", ScalarType::Int)
    /// );
    /// db.create_relvar("TEST", rel_type).unwrap();
    /// db.insert("TEST", tuple! { id: 1i64 }).unwrap();
    /// db.insert("TEST", tuple! { id: 2i64 }).unwrap();
    ///
    /// // Delete id 1
    /// let deleted_count = db.delete("TEST", |t| {
    ///     t.get_typed::<i64>("id").unwrap() == 1
    /// }).unwrap();
    ///
    /// assert_eq!(deleted_count, 1);
    /// assert_eq!(db.query("TEST").unwrap().cardinality(), 1);
    /// ```
    /// # Examples
    ///
    /// ```
    /// use relvar_core::database::Database;
    /// use relvar_core::storage_engine::InMemoryEngine;
    /// use relvar_core::types::{RelationType, TupleType, ScalarType};
    /// use relvar_core::tuple;
    ///
    /// let mut db = Database::new(InMemoryEngine::new());
    /// let heading = TupleType::new().with_attribute("id", ScalarType::Int);
    /// db.create_relvar("USERS", RelationType::new(heading)).unwrap();
    /// db.insert("USERS", tuple!{ id: 1i64 }).unwrap();
    /// db.insert("USERS", tuple!{ id: 2i64 }).unwrap();
    ///
    /// let deleted_count = db.delete("USERS", |t| t.get_typed::<i64>("id").unwrap() == 1).unwrap();
    /// assert_eq!(deleted_count, 1);
    /// ```
    pub fn delete<F>(&mut self, relation_name: &str, predicate: F) -> Result<usize, DatabaseError>
    where
        F: Fn(&Tuple) -> bool,
    {
        self.ensure_complete()?;
        self.ensure_not_virtual(relation_name)?;

        let current = self.query(relation_name)?;
        let change = change_of_delete(&current, predicate);
        let delete_count = change.removed.cardinality();
        self.write_change(relation_name, current, &change)?;
        Ok(delete_count)
    }

    /// Update tuples matching a predicate.
    ///
    /// Obtains the total count of tuples modified during the operation.
    ///
    /// # Errors
    ///
    /// Yields an error if:
    /// - The relation doesn't exist ([`DatabaseError::RelationNotFound`])
    /// - The updated tuple doesn't match the relation type ([`DatabaseError::TupleMismatch`])
    /// - A key constraint is violated ([`crate::constraints::ConstraintManagerError::PrimaryKeyViolation`], [`crate::constraints::ConstraintManagerError::CandidateKeyViolation`])
    /// - A foreign key constraint is violated ([`crate::constraints::ConstraintManagerError::ForeignKeyViolation`])
    /// - A type constraint is violated ([`crate::constraints::ConstraintManagerError::TypeConstraintViolation`])
    /// - A CHECK constraint is violated ([`crate::constraints::ConstraintManagerError::CheckConstraintViolation`])
    /// - A database assertion is violated ([`DatabaseError::AssertionViolation`]);
    ///   the update is rolled back
    ///
    /// # Performance
    ///
    /// The predicate is an arbitrary function, so the relation is scanned
    /// once to find the matching tuples: O(N) in its cardinality. Checking,
    /// writing and indexing the change then cost O(K) in the number of
    /// updated tuples: the tuples the update leaves alone satisfied every
    /// constraint before it and still do. Two foreign-key cases add a pass
    /// over the relation: one from the relation to itself, and an update
    /// that changes a referencing value.
    ///
    /// # Examples
    ///
    /// ```
    /// use relvar_core::database::Database;
    /// use relvar_core::storage_engine::InMemoryEngine;
    /// use relvar_core::types::{TupleType, RelationType, ScalarType};
    /// use relvar_core::tuple;
    ///
    /// let mut db = Database::new(InMemoryEngine::new());
    /// let rel_type = RelationType::new(
    ///     TupleType::new()
    ///         .with_attribute("id", ScalarType::Int)
    ///         .with_attribute("salary", ScalarType::Int)
    /// );
    /// db.create_relvar("EMPLOYEES", rel_type).unwrap();
    /// db.insert("EMPLOYEES", tuple! { id: 1i64, salary: 50000i64 }).unwrap();
    ///
    /// // Give a 10% raise to employee 1
    /// let count = db.update(
    ///     "EMPLOYEES",
    ///     |t| t.get_typed::<i64>("id").unwrap() == 1,
    ///     |t| {
    ///         let old_salary = t.get_typed::<i64>("salary").unwrap();
    ///         tuple! {
    ///             id: t.get_typed::<i64>("id").unwrap(),
    ///             salary: old_salary + (old_salary / 10)
    ///         }
    ///     }
    /// ).unwrap();
    ///
    /// assert_eq!(count, 1);
    /// let employees = db.query("EMPLOYEES").unwrap();
    /// let emp1 = employees.tuples().next().unwrap();
    /// assert_eq!(emp1.get_typed::<i64>("salary").unwrap(), 55000);
    /// ```
    /// # Examples
    ///
    /// ```
    /// use relvar_core::database::Database;
    /// use relvar_core::storage_engine::InMemoryEngine;
    /// use relvar_core::types::{RelationType, TupleType, ScalarType};
    /// use relvar_core::values::ScalarValue;
    /// use relvar_core::tuple;
    ///
    /// let mut db = Database::new(InMemoryEngine::new());
    /// let heading = TupleType::new().with_attribute("id", ScalarType::Int);
    /// db.create_relvar("USERS", RelationType::new(heading)).unwrap();
    /// db.insert("USERS", tuple!{ id: 1i64 }).unwrap();
    ///
    /// let updated_count = db.update(
    ///     "USERS",
    ///     |t| t.get_typed::<i64>("id").unwrap() == 1,
    ///     |t| { let mut t2 = t.clone(); t2.set("id".to_string(), ScalarValue::Int(2)).unwrap(); t2 }
    /// ).unwrap();
    /// assert_eq!(updated_count, 1);
    /// ```
    pub fn update<F, U>(
        &mut self,
        relation_name: &str,
        predicate: F,
        updater: U,
    ) -> Result<usize, DatabaseError>
    where
        F: Fn(&Tuple) -> bool,
        U: Fn(&Tuple) -> Tuple,
    {
        self.ensure_complete()?;
        self.ensure_not_virtual(relation_name)?;

        let current = self.query(relation_name)?;
        let (change, update_count) = change_of_update(&current, predicate, updater)?;
        self.write_change(relation_name, current, &change)?;
        Ok(update_count)
    }

    // --- Helper Methods ---

    /// Validates `change` to `relation_name`, whose value is `current`,
    /// writes it, and keeps the key index in step: the shared second half of
    /// [`delete`](Self::delete) and [`update`](Self::update).
    fn write_change(
        &mut self,
        relation_name: &str,
        current: Relation,
        change: &RelationChange,
    ) -> Result<(), DatabaseError> {
        // Golden Rule: the candidate post-statement state must satisfy every
        // constraint before anything is written. The state before does, so
        // only what the change touches is checked (ADR 0012).
        self.warm_key_indexes_for_change(relation_name, &current, change)?;
        self.validate_change(relation_name, &current, change)?;
        let index_delta = self.key_index_delta(relation_name, &current, change)?;
        // An in-memory engine shares its stored body with this value and
        // would copy it on write while both exist.
        drop(current);

        // Guard the statement so it can be undone if a database assertion is
        // violated (no-op when no assertions are registered).
        let guard = self.begin_statement_guard(&[relation_name], false)?;

        // Write the change, restoring the pre-statement state if it fails.
        let written = self
            .engine
            .apply_changes(relation_name, &change.removed, &change.added);
        if let Err(op_error) = written {
            self.remove_key_index(relation_name);
            self.abort_statement(guard)?;
            return Err(op_error.into());
        }

        // Enforce database assertions against the post-statement state,
        // undoing the statement on violation.
        self.finish_statement(guard, &[relation_name])?;

        // Update the key index (#23) only once the statement has taken
        // effect, so a rollback cannot leave it reflecting a state that
        // never happened.
        self.apply_key_index_delta(relation_name, index_delta);
        Ok(())
    }

    pub(crate) fn ensure_not_virtual(&self, relation_name: &str) -> Result<(), DatabaseError> {
        if self.virtual_relvars.contains_key(relation_name) {
            Err(DatabaseError::CannotModifyVirtualRelvar(
                relation_name.to_string(),
            ))
        } else {
            Ok(())
        }
    }

    pub(crate) fn validate_insert(
        &mut self,
        relation_name: &str,
        tuple: &Tuple,
    ) -> Result<StagedKeyValues, DatabaseError> {
        // v0.11: prepared per-batch plans; same checks, same order, same
        // errors as the unbatched validators.
        self.warm_foreign_key_targets(relation_name);
        let mut content_plan = InsertContentPlan::prepare(self, relation_name)?;
        content_plan.validate_tuple_content(tuple)?;
        content_plan.validate_self_references(core::slice::from_ref(tuple))?;

        // Key validation against the in-memory key index (#23): O(1) per key
        // with no relation load. The index is warmed once here (after the
        // content phase, preserving the previous error precedence).
        // Returns the key values staged for index insertion once the write
        // succeeds.
        self.ensure_key_index(relation_name)?;
        let key_plan = InsertKeyPlan::prepare(self, relation_name);
        let mut batch_sets = Vec::new();
        key_plan.validate_tuple_keys(&self.key_index, tuple, &mut batch_sets)
    }
}
