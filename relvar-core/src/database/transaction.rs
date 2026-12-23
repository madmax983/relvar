//! Database Transaction Control (TCL) operations.

use crate::database::Database;
use crate::database::key_index_undo::KeyIndexUndo;
use crate::error::DatabaseError;
use crate::storage_engine::{IsolationLevel, StorageEngine};
use alloc::string::ToString;

impl<E: StorageEngine> Database<E> {
    /// Rejects a schema or constraint definition (DDL) issued inside a
    /// transaction.
    ///
    /// DDL is not transactional: engines do not roll back relvar creation
    /// or removal (and persistent engines write their catalog immediately),
    /// and constraint definitions live outside the engine snapshot. Running
    /// DDL inside a transaction could therefore leave a rolled-back
    /// database whose schema or constraints no longer match its data,
    /// breaking the Golden Rule (RM Prescription 23). It is rejected
    /// instead; commit or roll back first.
    pub(crate) fn ensure_no_transaction(&self, operation: &str) -> Result<(), DatabaseError> {
        if self.in_transaction {
            return Err(DatabaseError::TransactionError(format!(
                "{operation} is not permitted inside a transaction: schema and \
                 constraint definitions are not transactional; commit or roll back first"
            )));
        }
        Ok(())
    }

    /// Begins a new transaction.
    ///
    /// This establishes a savepoint (snapshot) of the database. Any changes made
    /// subsequently are provisional until [`commit`](Self::commit) is called.
    ///
    /// Transactions cover data manipulation only. Schema and constraint
    /// definitions ([`create_relvar`](Self::create_relvar),
    /// [`drop_relvar`](Self::drop_relvar), the `set_*_constraints` methods
    /// and the assertion methods [`add_assertion`](Self::add_assertion),
    /// [`add_declarative_assertion`](Self::add_declarative_assertion) and
    /// [`remove_assertion`](Self::remove_assertion)) are not transactional
    /// and are rejected with [`DatabaseError::TransactionError`] while a
    /// transaction is active.
    ///
    /// The transaction runs at [`IsolationLevel::default`]
    /// ([`IsolationLevel::RepeatableRead`]); use
    /// [`begin_transaction_with_level`](Self::begin_transaction_with_level)
    /// to choose another level.
    ///
    /// # ACID Guarantees
    ///
    /// - **Isolation**: The transaction sees a consistent snapshot of the data.
    /// - **Atomicity**: Changes are not visible to other transactions until commit.
    ///
    /// # Errors
    ///
    /// Returns `DatabaseError::TransactionError` if a transaction is already active.
    /// Nested transactions are not currently supported.
    ///
    /// # Examples
    ///
    /// ```
    /// use relvar_core::database::Database;
    /// use relvar_core::storage_engine::InMemoryEngine;
    ///
    /// let mut db = Database::new(InMemoryEngine::new());
    /// db.begin().unwrap();
    /// ```
    pub fn begin(&mut self) -> Result<(), DatabaseError> {
        self.begin_transaction_with_level(IsolationLevel::default())
    }

    /// Begins a new transaction at the given isolation level.
    ///
    /// The level governs which concurrent changes this transaction can
    /// observe while it runs; see [`IsolationLevel`] for the guarantees of
    /// each level. Engines without multi-version concurrency control (such
    /// as [`InMemoryEngine`](crate::storage_engine::InMemoryEngine)) accept
    /// any level but keep their existing snapshot semantics.
    ///
    /// # Errors
    ///
    /// Returns `DatabaseError::TransactionError` if a transaction is already active.
    /// Nested transactions are not currently supported.
    ///
    /// # Examples
    ///
    /// ```
    /// use relvar_core::database::Database;
    /// use relvar_core::storage_engine::{InMemoryEngine, IsolationLevel};
    ///
    /// let mut db = Database::new(InMemoryEngine::new());
    /// db.begin_transaction_with_level(IsolationLevel::ReadCommitted).unwrap();
    /// assert_eq!(db.isolation_level(), Some(IsolationLevel::ReadCommitted));
    /// ```
    pub fn begin_transaction_with_level(
        &mut self,
        level: IsolationLevel,
    ) -> Result<(), DatabaseError> {
        if self.in_transaction {
            return Err(DatabaseError::TransactionError(
                "Transaction already in progress".to_string(),
            ));
        }

        let snapshot = self.engine.begin_transaction_with_isolation(level)?;
        self.transaction_snapshot = Some(snapshot);
        // Rollback must restore the key index alongside the engine state
        // (#23): record how to undo each change made to it from here on.
        self.key_index_undo = Some(KeyIndexUndo::default());
        self.transaction_isolation = Some(level);
        self.in_transaction = true;
        Ok(())
    }

    /// Returns the isolation level of the active transaction, if any.
    ///
    /// Returns `None` when no transaction is in progress.
    ///
    /// # Examples
    ///
    /// ```
    /// use relvar_core::database::Database;
    /// use relvar_core::storage_engine::{InMemoryEngine, IsolationLevel};
    ///
    /// let mut db = Database::new(InMemoryEngine::new());
    /// assert_eq!(db.isolation_level(), None);
    /// db.begin().unwrap();
    /// assert_eq!(db.isolation_level(), Some(IsolationLevel::RepeatableRead));
    /// ```
    pub fn isolation_level(&self) -> Option<IsolationLevel> {
        self.transaction_isolation
    }

    /// Commits the current transaction.
    ///
    /// Makes all changes since [`begin`](Self::begin) permanent and visible to others.
    ///
    /// A [`IsolationLevel::Serializable`] transaction whose commit validation
    /// fails (a concurrent transaction committed overlapping changes) is
    /// aborted instead: its changes are discarded and the error is returned.
    /// Either way the database is left with no transaction in progress.
    ///
    /// # Errors
    ///
    /// Returns `DatabaseError::TransactionError` if no transaction is in progress.
    /// Returns the engine's error (e.g. a serialization failure) if the
    /// commit itself fails.
    ///
    /// # Durability
    ///
    /// With a persistent storage engine, the transaction survives a crash once
    /// this returns `Ok`. If it returns an error because the log could not be
    /// flushed, whether it committed is known only after a reopen.
    ///
    /// # Examples
    ///
    /// ```
    /// use relvar_core::database::Database;
    /// use relvar_core::storage_engine::InMemoryEngine;
    ///
    /// let mut db = Database::new(InMemoryEngine::new());
    /// db.begin().unwrap();
    /// db.commit().unwrap();
    /// ```
    pub fn commit(&mut self) -> Result<(), DatabaseError> {
        if !self.in_transaction {
            return Err(DatabaseError::TransactionError(
                "No transaction in progress".to_string(),
            ));
        }

        if let Some(snapshot) = self.transaction_snapshot.take()
            && let Err(engine_error) = self.engine.commit_transaction(snapshot)
        {
            // Contract (`StorageEngine::commit_transaction`): a failed
            // commit ends the engine-side transaction, so unwind the
            // database-side transaction state too. This covers e.g. a
            // serializable validation failure, where the engine aborted
            // the transaction instead of committing it.
            self.restore_key_index();
            self.transaction_isolation = None;
            self.in_transaction = false;
            return Err(engine_error.into());
        }

        // The index already reflects the committed state; drop the undo log.
        self.key_index_undo = None;

        self.transaction_isolation = None;
        self.in_transaction = false;
        Ok(())
    }

    /// Rolls back the current transaction.
    ///
    /// Discards all changes made since [`begin`](Self::begin), restoring the database
    /// to its state at the start of the transaction.
    ///
    /// # Errors
    ///
    /// Returns `DatabaseError::TransactionError` if no transaction is in progress.
    ///
    /// # Examples
    ///
    /// ```
    /// use relvar_core::database::Database;
    /// use relvar_core::storage_engine::InMemoryEngine;
    ///
    /// let mut db = Database::new(InMemoryEngine::new());
    /// db.begin().unwrap();
    /// db.rollback().unwrap();
    /// ```
    pub fn rollback(&mut self) -> Result<(), DatabaseError> {
        if !self.in_transaction {
            return Err(DatabaseError::TransactionError(
                "No transaction in progress".to_string(),
            ));
        }

        if let Some(snapshot) = self.transaction_snapshot.take() {
            self.engine.rollback_transaction(snapshot)?;
        }

        // Restore the key index to its pre-transaction state (#23).
        self.restore_key_index();

        self.transaction_isolation = None;
        self.in_transaction = false;
        Ok(())
    }
}
