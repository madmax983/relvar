//! Storage engine trait and implementations.
//!
//! This module defines the `StorageEngine` trait that abstracts over different
//! storage backends (in-memory, persistent, etc.). The trait provides the minimal
//! interface needed by the Database to store and retrieve relations.
//!
//! # TTM Compliance
//!
//! The storage engine is purely an implementation detail (RM Proscription 3).
//! The logical relational model is independent of how data is physically stored.

use crate::constraints::ConstraintCatalog;
use crate::types::RelationType;
use crate::values::{Relation, Tuple};
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use thiserror::Error;

pub(crate) mod in_memory;

pub use in_memory::InMemoryEngine;

/// Isolation level of a transaction.
///
/// TTM treats each transaction as an atomic, isolated unit of work. The
/// levels below refine what "isolated" means when transactions overlap in
/// time; stronger levels hide more concurrent activity at the cost of more
/// aborted transactions.
///
/// Guarantees (from weakest to strongest):
///
/// - [`IsolationLevel::ReadCommitted`]: every read observes the latest
///   committed state. A transaction can observe a tuple inserted (or
///   removed) by a transaction that commits mid-way through it —
///   non-repeatable reads and phantoms are possible.
/// - [`IsolationLevel::RepeatableRead`]: the transaction observes a fixed
///   snapshot taken when it begins. Re-reading any data returns the same
///   result for the life of the transaction, no matter what other
///   transactions commit meanwhile.
/// - [`IsolationLevel::Serializable`]: everything repeatable read
///   guarantees, plus the commit is rejected with
///   [`StorageError::SerializationFailure`] when a concurrent transaction
///   committed changes that overlap this transaction's read or write sets.
///   The effect is as if overlapping transactions had run one after the
///   other (first-committer-wins).
///
/// The default is [`IsolationLevel::RepeatableRead`], matching the
/// historical behavior of [`Database::begin`].
///
/// See [`StorageEngine::begin_transaction_with_isolation`] and
/// [`Database::begin_transaction_with_level`](crate::database::Database::begin_transaction_with_level).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum IsolationLevel {
    /// Each read observes the latest committed state.
    ReadCommitted,
    /// All reads observe the transaction's begin snapshot.
    #[default]
    RepeatableRead,
    /// Repeatable read plus first-committer-wins conflict validation.
    Serializable,
}

/// The grim reality of physical storage.
///
/// Even the most pristine relational algebra must eventually touch the cold, hard disk.
/// This enum represents the various ways persistence can fail. From the tragic
/// loss of a file (`IoError`) to the phantom menace of a missing relation
/// (`RelationNotFound`).
///
/// # Recovery
/// - **RelationNotFound:** Double check your system catalog. Are you querying a relvar that hasn't been defined yet? Ensure `create_relvar` was called.
/// - **RelationAlreadyExists:** You're attempting to define a relvar with a name that is already taken. Choose a unique name or drop the existing one.
///
/// # Examples
///
/// ```
/// use relvar_core::storage_engine::StorageError;
///
/// // An attempt to query a relation that the Storage Engine cannot find in its catalog.
/// // The proper response is to ensure the table was created before querying.
/// let err = StorageError::RelationNotFound("EMPLOYEES".to_string());
/// assert!(err.to_string().contains("EMPLOYEES not found"));
/// ```
#[derive(Debug, Error)]
pub enum StorageError {
    /// The relation already exists.
    #[error("Relation {0} already exists")]
    RelationAlreadyExists(String),

    /// The relation was not found.
    #[error("Relation {0} not found")]
    RelationNotFound(String),

    /// A relation error occurred.
    #[error("Relation error: {0}")]
    Relation(String),

    /// A transaction failed serializable validation: a concurrent
    /// transaction committed changes overlapping this transaction's read
    /// or write sets. Retry the transaction.
    #[error("Serialization failure: {0}")]
    SerializationFailure(String),

    /// The bounded transaction pool is exhausted: too many concurrently
    /// live transactions. Commit or abort one and retry; the bound is
    /// fixed at engine open and never grows.
    #[error("Transaction pool exhausted: {active} live transactions at capacity {capacity}")]
    TransactionPoolExhausted {
        /// Live transactions holding pool slots when the begin failed.
        active: usize,
        /// The fixed pool capacity chosen at engine open.
        capacity: usize,
    },

    /// The bounded transaction-history ring is exhausted: too many
    /// commits piled up behind a long-lived transaction for old snapshots
    /// to stay accurate. End the oldest live transaction and retry.
    #[error("Transaction history exhausted: {len} retained records at capacity {capacity}")]
    TransactionHistoryExhausted {
        /// Retained finished-transaction records when the finish failed.
        len: usize,
        /// The fixed history-ring capacity (four times the pool capacity).
        capacity: usize,
    },

    /// The bounded version pool is exhausted: too many uncommitted tuple
    /// versions. Commit or abort the writing transaction(s) and retry; the
    /// bound is fixed at engine open and never grows.
    #[error("Version pool exhausted: {used} uncommitted versions at capacity {capacity}")]
    VersionPoolExhausted {
        /// Uncommitted versions holding pool records when the claim failed.
        used: usize,
        /// The fixed version-pool capacity chosen at engine open.
        capacity: usize,
    },

    /// The bounded version-buffer pool is exhausted: too many page working
    /// buffers checked out. This indicates unexpected re-entrant page work;
    /// it is a typed error, never a panic.
    #[error("Version buffer pool exhausted: {used} buffers checked out at capacity {capacity}")]
    VersionBufferExhausted {
        /// Buffers checked out when the acquire failed.
        used: usize,
        /// The fixed buffer capacity chosen at engine open.
        capacity: usize,
    },

    /// The bounded version-claimant table is exhausted: too many distinct
    /// transactions hold uncommitted version claims. End one of those
    /// transactions and retry; the bound is fixed at engine open and never
    /// grows.
    #[error(
        "Version claimant table exhausted: {active} claiming transactions at capacity {capacity}"
    )]
    VersionClaimantsExhausted {
        /// Distinct transactions holding claims when the claim failed.
        active: usize,
        /// The fixed claimant-table capacity chosen at engine open.
        capacity: usize,
    },

    /// A general storage error occurred.
    #[error("Storage error: {0}")]
    Other(String),
}

/// Metadata about a stored relation.
#[derive(Debug, Clone)]
pub struct RelationMetadata {
    /// The name of the relation.
    pub name: String,
    /// The type (heading) of the relation.
    pub relation_type: RelationType,
}

/// Trait for storage engine backends.
///
/// This trait abstracts over different storage implementations:
/// - `InMemoryEngine` - Pure in-memory storage (no I/O)
/// - `PersistentEngine` - Disk-based storage (in relvar-storage crate)
///
/// # Examples
///
/// ```
/// use relvar_core::storage_engine::{StorageEngine, InMemoryEngine};
/// use relvar_core::types::{TupleType, RelationType, ScalarType};
///
/// let mut engine = InMemoryEngine::new();
///
/// let rel_type = RelationType::new(
///     TupleType::new().with_attribute("id", ScalarType::Int)
/// );
///
/// engine.create_relation("TEST", rel_type).unwrap();
/// assert!(engine.relation_exists("TEST"));
/// ```
pub trait StorageEngine: Send + Sync {
    /// The snapshot type used for transactions.
    type Snapshot: Send + Sync;

    /// Create a new relation.
    ///
    /// # Errors
    ///
    /// Returns `StorageError::RelationAlreadyExists` if a relation with this name
    /// already exists.
    fn create_relation(
        &mut self,
        name: &str,
        relation_type: RelationType,
    ) -> Result<(), StorageError>;

    /// Drop an existing relation.
    ///
    /// # Errors
    ///
    /// Returns `StorageError::RelationNotFound` if the relation doesn't exist.
    fn drop_relation(&mut self, name: &str) -> Result<(), StorageError>;

    /// Check if a relation exists.
    fn relation_exists(&self, name: &str) -> bool;

    /// Get metadata for a relation.
    ///
    /// # Errors
    ///
    /// Returns `StorageError::RelationNotFound` if the relation doesn't exist.
    fn get_relation_metadata(&self, name: &str) -> Result<RelationMetadata, StorageError>;

    /// List all relation names.
    fn list_relations(&self) -> Vec<String>;

    /// Load a relation (scan all tuples).
    ///
    /// # Errors
    ///
    /// Returns `StorageError::RelationNotFound` if the relation doesn't exist.
    fn load_relation(&self, name: &str) -> Result<Relation, StorageError>;

    /// Store a relation (replaces all tuples).
    ///
    /// This is used for bulk operations like delete/update that rebuild the relation.
    ///
    /// # Errors
    ///
    /// Returns `StorageError::RelationNotFound` if the relation doesn't exist.
    fn store_relation(&mut self, name: &str, relation: &Relation) -> Result<(), StorageError>;

    /// Change a relation's value by removing the tuples of `removed` and
    /// then adding those of `added`.
    ///
    /// The result is the same as storing the changed value with
    /// [`store_relation`](Self::store_relation), as one atomic change, but
    /// an engine can do it at the cost of the change instead of the
    /// relation. Removing a tuple the relation does not have, or adding one
    /// it has, does nothing.
    ///
    /// The default implementation loads the relation and stores the changed
    /// value.
    ///
    /// # Errors
    ///
    /// Returns `StorageError::RelationNotFound` if the relation doesn't
    /// exist, or an error if `removed` or `added` has another heading. The
    /// relation is then unchanged.
    fn apply_changes(
        &mut self,
        name: &str,
        removed: &Relation,
        added: &Relation,
    ) -> Result<(), StorageError> {
        let changed = self
            .load_relation(name)?
            .difference_into(removed)
            .map_err(|e| StorageError::Relation(e.to_string()))?
            .union_into(added)
            .map_err(|e| StorageError::Relation(e.to_string()))?;
        self.store_relation(name, &changed)
    }

    /// Insert a single tuple.
    ///
    /// # Errors
    ///
    /// Returns `StorageError::RelationNotFound` if the relation doesn't exist.
    fn insert_tuple(&mut self, name: &str, tuple: Tuple) -> Result<(), StorageError>;

    /// Begin a transaction (save current state).
    ///
    /// Equivalent to
    /// [`begin_transaction_with_isolation`](Self::begin_transaction_with_isolation)
    /// at [`IsolationLevel::default`].
    ///
    /// # Errors
    ///
    /// Yields an error if transaction creation fails.
    fn begin_transaction(&mut self) -> Result<Self::Snapshot, StorageError>;

    /// Begin a transaction at the given isolation level
    /// (TTM transaction semantics).
    ///
    /// The isolation level controls which concurrent changes this
    /// transaction can observe while it runs:
    ///
    /// - [`IsolationLevel::ReadCommitted`]: each read observes the latest
    ///   committed state.
    /// - [`IsolationLevel::RepeatableRead`]: all reads observe the state as
    ///   of the transaction's start.
    /// - [`IsolationLevel::Serializable`]: like repeatable read, plus the
    ///   commit fails with
    ///   [`StorageError::SerializationFailure`] when a concurrent
    ///   transaction committed changes that overlap this transaction's
    ///   read/write sets (first-committer-wins).
    ///
    /// The default implementation ignores the level and delegates to
    /// [`begin_transaction`](Self::begin_transaction), preserving the
    /// engine's existing snapshot semantics. Engines with genuine
    /// multi-version concurrency control should override this method.
    ///
    /// # Errors
    ///
    /// Yields an error if transaction creation fails, or if the engine
    /// cannot provide the requested level.
    fn begin_transaction_with_isolation(
        &mut self,
        _level: IsolationLevel,
    ) -> Result<Self::Snapshot, StorageError> {
        self.begin_transaction()
    }

    /// Commit a transaction (discard snapshot).
    ///
    /// # Contract
    ///
    /// If this method returns `Err`, the transaction is no longer active in
    /// the engine: the engine must have ended it (aborted, best-effort)
    /// before returning the error, and the snapshot is consumed. Callers
    /// such as [`Database::commit`](crate::database::Database::commit) rely
    /// on this to drop their own transaction state without stranding an
    /// engine-side transaction.
    ///
    /// # Errors
    ///
    /// Yields an error if commit fails — e.g.
    /// [`StorageError::SerializationFailure`] when a serializable
    /// transaction's commit validation rejects it.
    fn commit_transaction(&mut self, _snapshot: Self::Snapshot) -> Result<(), StorageError> {
        Ok(())
    }

    /// Rollback a transaction (restore snapshot).
    ///
    /// # Errors
    ///
    /// Yields an error if rollback fails.
    fn rollback_transaction(&mut self, snapshot: Self::Snapshot) -> Result<(), StorageError>;

    /// Persists the database's declarative constraints
    /// (TTM RM Prescription 16: a database contains its constraints).
    ///
    /// [`Database`](crate::database::Database) calls this with the complete
    /// constraint catalog every time a constraint definition changes
    /// (`set_*_constraints`, [`drop_relvar`](crate::database::Database::drop_relvar)),
    /// and never inside a transaction. The catalog replaces whatever the
    /// engine stored before. A persistent engine must store it durably and
    /// atomically: after a crash, either the previous or the new catalog is
    /// read back, never a mixture.
    ///
    /// When [`drop_relation`](Self::drop_relation) succeeds, an engine that
    /// persists constraints should also forget the constraints declared on
    /// the dropped relation, so a crash between the two calls cannot leave
    /// constraints naming a relation that no longer exists.
    ///
    /// The default implementation stores nothing (the engine does not
    /// persist constraints, as with [`InMemoryEngine`]).
    ///
    /// # Errors
    ///
    /// Yields an error if the catalog cannot be stored; the engine's
    /// previously stored catalog is then still in effect.
    fn store_constraints(&mut self, _catalog: &ConstraintCatalog) -> Result<(), StorageError> {
        Ok(())
    }

    /// Returns the constraint catalog last stored with
    /// [`store_constraints`](Self::store_constraints), if any.
    ///
    /// [`Database::new`](crate::database::Database::new) calls this to
    /// restore the constraints of a reopened database. It cannot fail:
    /// engines read (and reject malformed) stored constraints when they are
    /// opened, which is a fallible step of their own constructors.
    ///
    /// `None` means the engine holds no stored constraints (a new database,
    /// one written before constraints were persisted, or an engine that
    /// does not persist them). The default implementation returns `None`.
    fn load_constraints(&self) -> Option<ConstraintCatalog> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tuple;
    use crate::types::{ScalarType, TupleType};

    /// An engine without its own `apply_changes`.
    #[derive(Default)]
    struct Plain(InMemoryEngine);

    impl StorageEngine for Plain {
        type Snapshot = <InMemoryEngine as StorageEngine>::Snapshot;
        fn create_relation(&mut self, name: &str, ty: RelationType) -> Result<(), StorageError> {
            self.0.create_relation(name, ty)
        }
        fn drop_relation(&mut self, name: &str) -> Result<(), StorageError> {
            self.0.drop_relation(name)
        }
        fn relation_exists(&self, name: &str) -> bool {
            self.0.relation_exists(name)
        }
        fn get_relation_metadata(&self, name: &str) -> Result<RelationMetadata, StorageError> {
            self.0.get_relation_metadata(name)
        }
        fn list_relations(&self) -> Vec<String> {
            self.0.list_relations()
        }
        fn load_relation(&self, name: &str) -> Result<Relation, StorageError> {
            self.0.load_relation(name)
        }
        fn store_relation(&mut self, name: &str, value: &Relation) -> Result<(), StorageError> {
            self.0.store_relation(name, value)
        }
        fn insert_tuple(&mut self, name: &str, tuple: Tuple) -> Result<(), StorageError> {
            self.0.insert_tuple(name, tuple)
        }
        fn begin_transaction(&mut self) -> Result<Self::Snapshot, StorageError> {
            self.0.begin_transaction()
        }
        fn rollback_transaction(&mut self, snapshot: Self::Snapshot) -> Result<(), StorageError> {
            self.0.rollback_transaction(snapshot)
        }
    }

    fn numbers(name: &str, values: &[i64]) -> Relation {
        let heading = TupleType::new().with_attribute(name, ScalarType::Int);
        let relation_type = RelationType::new(heading.clone());
        let tuples = values
            .iter()
            .map(|&value| Tuple::new(heading.clone(), [(name.to_string(), value.into())]).unwrap());
        Relation::from_tuples(relation_type, tuples).unwrap()
    }

    fn check_apply_changes(mut engine: impl StorageEngine) {
        let start = numbers("n", &[1, 2, 3]);
        engine
            .create_relation("R", start.relation_type().clone())
            .unwrap();
        engine.store_relation("R", &start).unwrap();

        // 9 is absent and 3 is present: both are no-ops.
        engine
            .apply_changes("R", &numbers("n", &[1, 9]), &numbers("n", &[3, 4]))
            .unwrap();
        let expected = numbers("n", &[2, 3, 4]);
        assert_eq!(engine.load_relation("R").unwrap(), expected);
        // The value handed in earlier is a value: it did not change.
        assert!(start.contains(&tuple! { n: 1i64 }));

        let (none, other) = (numbers("n", &[]), numbers("m", &[1]));
        assert!(engine.apply_changes("R", &other, &none).is_err());
        assert!(engine.apply_changes("R", &none, &other).is_err());
        assert!(matches!(
            engine.apply_changes("S", &none, &none),
            Err(StorageError::RelationNotFound(_))
        ));
        assert_eq!(engine.load_relation("R").unwrap(), expected);
    }

    #[test]
    fn default_apply_changes_stores_the_changed_value() {
        check_apply_changes(Plain::default());
    }

    #[test]
    fn in_memory_apply_changes_changes_the_value() {
        check_apply_changes(InMemoryEngine::new());
    }
}
