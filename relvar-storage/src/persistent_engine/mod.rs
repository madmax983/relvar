//! Persistent storage engine implementation using heap files and catalog.

use crate::collections::{HashMap, HashSet};
use crate::mvcc::{
    DEFAULT_TXN_POOL_CAPACITY, DEFAULT_VERSION_BUFFER_CAPACITY, DEFAULT_VERSION_POOL_CAPACITY,
    TxnPool, VersionPool,
};
use crate::provider::{DefaultProvider, DeviceProvider, WAL_DEVICE};
use crate::storage::StorageManager;
use crate::storage::manager::VisibleVersion;
use crate::sync::RwLock;
use crate::wal::{TransactionId, WalManager, WalRecord, recover};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use relvar_core::constraints::ConstraintCatalog;
use relvar_core::storage_engine::{IsolationLevel, RelationMetadata, StorageEngine, StorageError};
use relvar_core::types::RelationType;
use relvar_core::values::{Relation, Tuple};
use relvar_storage_core::device::BlockDevice;
#[cfg(feature = "std")]
use std::path::Path;

#[cfg(feature = "std")]
pub(crate) mod lock;

/// How many tuples a statement logs and inserts at a time. The tuples of one
/// batch that go to the same heap page cost one page write together.
const INSERT_BATCH: usize = 256;

/// Recovery that redoes at least this many tuple changes ends with a
/// checkpoint. Fewer take about as long as the checkpoint would.
const REDO_CHECKPOINT_CHANGES: usize = 1000;

mod auto_checkpoint;
mod value_cache;
pub use auto_checkpoint::{AutoCheckpoint, DEFAULT_AUTO_CHECKPOINT_WAL_BYTES};
pub use value_cache::DEFAULT_VALUE_CACHE_TUPLES;
use value_cache::ValueCache;

/// Per-transaction isolation bookkeeping.
///
/// Records what a live transaction has observed and changed so that
/// [`IsolationLevel::Serializable`] commit validation (first-committer-wins)
/// can detect overlapping concurrent transactions.
#[derive(Debug)]
struct TxnState {
    /// The isolation level the transaction began with.
    level: IsolationLevel,
    /// Length of the engine's commit log when this transaction began.
    /// Transactions committed at or after this index are concurrent with it.
    begin_commit_index: usize,
    /// Relations this transaction has read.
    read_relations: HashSet<String>,
    /// Relations this transaction has written (DML).
    written_relations: HashSet<String>,
}

/// Mutable isolation bookkeeping shared across the engine's read and write paths.
///
/// Kept behind a lock because the read path (`load_relation`) only has `&self`.
#[derive(Debug, Default)]
struct TxnTracker {
    /// Live-transaction bookkeeping, keyed by transaction id.
    states: HashMap<TransactionId, TxnState>,
    /// Committed writers per relation, in commit order. Only transactions
    /// that committed appear here; rolled-back writers never do.
    relation_writers: HashMap<String, Vec<TransactionId>>,
    /// Transaction ids in commit order.
    commit_order: Vec<TransactionId>,
}

/// Snapshot for persistent transactions.
///
/// Represents the state of a transaction at a specific point in time.
///
/// An opaque handle: pass it back to
/// [`commit_transaction`](StorageEngine::commit_transaction),
/// [`rollback_transaction`](StorageEngine::rollback_transaction) or
/// [`PersistentEngine::resume_transaction`]. Per TTM RM Proscription 6 the
/// internal transaction id is not exposed (not even through `Debug`):
///
/// ```compile_fail,E0616
/// use relvar_core::storage_engine::StorageEngine;
/// use relvar_storage::PersistentEngine;
///
/// let dir = tempfile::tempdir().unwrap();
/// let mut engine = PersistentEngine::open(dir.path()).unwrap();
/// let snapshot = engine.begin_transaction().unwrap();
/// let _internal_id = snapshot.txn_id; // private field
/// ```
#[derive(Clone)]
pub struct PersistentSnapshot {
    /// The transaction ID (storage-internal).
    pub(crate) txn_id: TransactionId,
}

impl core::fmt::Debug for PersistentSnapshot {
    /// Opaque rendering: the internal transaction id is not shown
    /// (TTM RM Proscription 6).
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PersistentSnapshot").finish_non_exhaustive()
    }
}

/// Persistent storage engine using heap files and JSON catalog.
///
/// This engine persists all data to disk using:
/// - Heap files for tuple storage (one file per relation)
/// - JSON catalog for metadata
///
/// # Persistence & Concurrency
///
/// The engine implements ACID properties using standard techniques:
///
/// - **Durability (WAL):** A Write-Ahead Log ensures that all changes are recorded
///   before being applied to the data files. A commit makes the log durable
///   with one device flush; the data files follow at the next checkpoint
///   (ADR 0011). In the event of a crash, the engine redoes committed
///   transactions and undoes uncommitted ones during recovery.
/// - **Isolation (MVCC):** Multi-Version Concurrency Control allows multiple
///   transactions to read and write simultaneously without locking. What each
///   transaction observes is governed by its [`IsolationLevel`]:
///   [`IsolationLevel::ReadCommitted`] re-reads the latest committed state on
///   every read, while [`IsolationLevel::RepeatableRead`] and
///   [`IsolationLevel::Serializable`] observe a fixed snapshot taken when the
///   transaction begins. Serializable additionally validates at commit time
///   that no concurrent transaction committed overlapping changes
///   (first-committer-wins); the loser is aborted with
///   [`StorageError::SerializationFailure`]. Writes create new versions of
///   tuples rather than overwriting them in place.
///
/// # Examples
///
/// ```no_run
/// use relvar_storage::PersistentEngine;
/// use relvar_core::storage_engine::StorageEngine;
/// use relvar_core::types::{TupleType, RelationType, ScalarType};
///
/// let mut engine = PersistentEngine::open("my_db").unwrap();
///
/// let rel_type = RelationType::new(
///     TupleType::new()
///         .with_attribute("id", ScalarType::Int)
///         .with_attribute("name", ScalarType::String)
/// );
///
/// engine.create_relation("EMPLOYEES", rel_type).unwrap();
/// ```
pub struct PersistentEngine<P: DeviceProvider = DefaultProvider> {
    /// Write-Ahead Log manager.
    wal: WalManager<P::Device>,
    /// The next transaction id to hand out.
    ///
    /// A plain value rather than an atomic generator: only `&mut self`
    /// hands out ids, and targets without 64-bit atomics (Cortex-M) still
    /// get a `Sync` engine.
    next_txn_id: TransactionId,
    /// Active transaction table for MVCC.
    txn_pool: TxnPool,
    /// Set of committed transaction IDs for visibility checks.
    committed_txns: crate::mvcc::CommittedTxns,
    /// Live transactions whose Begin record is in the log. A transaction
    /// logs it with its first change, so one that changes nothing writes
    /// nothing.
    logged_txns: HashSet<TransactionId>,
    /// Current transaction context for operations.
    current_txn: Option<TransactionId>,
    /// Isolation bookkeeping for live transactions (read/write sets,
    /// commit order). Behind a lock because reads only have `&self`.
    txn_tracker: RwLock<TxnTracker>,
    /// When the engine checkpoints on its own (ADR 0004).
    auto_checkpoint: AutoCheckpoint,
    /// The error of the last automatic checkpoint that failed, until
    /// [`take_auto_checkpoint_error`](PersistentEngine::take_auto_checkpoint_error)
    /// takes it.
    auto_checkpoint_error: Option<StorageError>,
    /// Current relvar values kept between statements (ADR 0013). Behind a
    /// lock because reads only have `&self`.
    value_cache: RwLock<ValueCache>,
    /// Compare every value the cache answers with a heap scan.
    #[cfg(any(test, feature = "sim"))]
    check_value_cache: bool,
    /// Storage Manager for physical data handling. It owns the device
    /// provider, which for a directory holds the exclusive directory lock
    /// for the engine's lifetime. Declared last so the lock is released
    /// only after every other field (WAL, heap files) has been dropped.
    storage_manager: RwLock<StorageManager<P>>,
}

#[cfg(feature = "std")]
impl PersistentEngine<crate::provider::DirectoryProvider> {
    /// Open or create a database at the specified path.
    ///
    /// If the database directory does not exist, it will be created along with
    /// an empty catalog. If the database already exists, the catalog is loaded
    /// from disk.
    ///
    /// The engine owns the directory exclusively while it is open: it holds
    /// an OS file lock on `<path>/LOCK` until it is dropped, so a second
    /// engine (in this or another process) cannot open the same directory.
    ///
    /// # Errors
    ///
    /// Yields an error if I/O operations fail, or if another engine holds
    /// the directory lock.
    ///
    /// # Examples
    /// ```
    /// use relvar_storage::PersistentEngine;
    /// use tempfile::tempdir;
    /// let dir = tempdir().unwrap();
    /// let opened = PersistentEngine::open(dir.path()).unwrap();
    /// ```
    pub fn open<A: AsRef<Path>>(path: A) -> Result<Self, StorageError> {
        Self::open_with_capacity(path, DEFAULT_TXN_POOL_CAPACITY)
    }

    /// Opens a database with a bounded transaction pool of `txn_pool_capacity`
    /// concurrently live transactions.
    ///
    /// [`PersistentEngine::open`] uses [`DEFAULT_TXN_POOL_CAPACITY`]. Pass a
    /// smaller bound on memory-constrained targets; beginning past it fails
    /// with a typed
    /// [`StorageError::TransactionPoolExhausted`](relvar_core::storage_engine::StorageError::TransactionPoolExhausted)
    /// instead of growing past it.
    ///
    /// The version pool uses [`DEFAULT_VERSION_POOL_CAPACITY`] records and
    /// [`DEFAULT_VERSION_BUFFER_CAPACITY`] page working buffers; see
    /// [`open_with_pool_capacities`](Self::open_with_pool_capacities) to tune
    /// it.
    ///
    /// # Errors
    ///
    /// Yields an error if I/O operations fail.
    pub fn open_with_capacity<A: AsRef<Path>>(
        path: A,
        txn_pool_capacity: usize,
    ) -> Result<Self, StorageError> {
        Self::open_with_pool_capacities(
            path,
            txn_pool_capacity,
            DEFAULT_VERSION_POOL_CAPACITY,
            DEFAULT_VERSION_BUFFER_CAPACITY,
        )
    }

    /// Opens a database with bounded transaction and version pools.
    ///
    /// `version_pool_capacity` bounds the number of concurrently uncommitted
    /// tuple versions; `version_buffer_capacity` bounds the checked-out page
    /// working buffers. Exhausting either fails the write with a typed
    /// [`StorageError::VersionPoolExhausted`](relvar_core::storage_engine::StorageError::VersionPoolExhausted)
    /// or
    /// [`StorageError::VersionBufferExhausted`](relvar_core::storage_engine::StorageError::VersionBufferExhausted)
    /// instead of allocating past the bound or panicking.
    ///
    /// The version pool's claimant table is sized from `txn_pool_capacity`:
    /// outstanding claims always belong to live transactions, so the bound
    /// can never trigger spuriously.
    ///
    /// # Errors
    ///
    /// Yields an error if I/O operations fail.
    pub fn open_with_pool_capacities<A: AsRef<Path>>(
        path: A,
        txn_pool_capacity: usize,
        version_pool_capacity: usize,
        version_buffer_capacity: usize,
    ) -> Result<Self, StorageError> {
        let provider = crate::provider::DirectoryProvider::open(path)?;
        PersistentEngine::open_on_with_pool_capacities(
            provider,
            txn_pool_capacity,
            version_pool_capacity,
            version_buffer_capacity,
        )
    }
}

impl<P: DeviceProvider> PersistentEngine<P> {
    /// Opens or creates the database `provider` holds: its WAL, catalog and
    /// heaps are the provider's devices (see [`crate::provider`]).
    ///
    /// # Errors
    ///
    /// Yields an error if a device fails or recovery fails.
    ///
    /// # Examples
    /// ```
    /// use relvar_storage::PersistentEngine;
    /// use relvar_storage::provider::MemProvider;
    /// let engine = PersistentEngine::open_on(MemProvider::new()).unwrap();
    /// ```
    pub fn open_on(provider: P) -> Result<Self, StorageError> {
        Self::open_on_with_pool_capacities(
            provider,
            DEFAULT_TXN_POOL_CAPACITY,
            DEFAULT_VERSION_POOL_CAPACITY,
            DEFAULT_VERSION_BUFFER_CAPACITY,
        )
    }

    /// [`open_on`](Self::open_on) with bounded transaction and version
    /// pools (see
    /// [`open_with_pool_capacities`](PersistentEngine::open_with_pool_capacities)).
    ///
    /// # Errors
    ///
    /// Yields an error if a device fails or recovery fails.
    pub fn open_on_with_pool_capacities(
        mut provider: P,
        txn_pool_capacity: usize,
        version_pool_capacity: usize,
        version_buffer_capacity: usize,
    ) -> Result<Self, StorageError> {
        let wal_device = provider.open_device(WAL_DEVICE)?;

        // Initialize StorageManager (catalog and heaps) with a
        // caller-owned, fixed-capacity version pool.
        let version_pool = VersionPool::with_capacities(
            version_pool_capacity,
            version_buffer_capacity,
            txn_pool_capacity,
        );
        let storage_manager = StorageManager::with_version_pool(provider, version_pool)?;

        // A blank device becomes an empty log.
        let mut wal = WalManager::open_on(wal_device)
            .map_err(|e| StorageError::Other(format!("WAL error: {e}")))?;
        // Perform crash recovery if needed
        let recovery_result =
            recover(&mut wal).map_err(|e| StorageError::Other(format!("Recovery error: {}", e)))?;

        // Create engine instance
        let mut engine = Self {
            wal,
            // Seed transaction ID generator with max ID from WAL + 1 to avoid reuse
            next_txn_id: TransactionId::new(recovery_result.max_txn_id.value() + 1),
            txn_pool: TxnPool::new(txn_pool_capacity),
            committed_txns: recovery_result.committed_txns, // Populate from recovery
            logged_txns: HashSet::new(),
            current_txn: None,
            txn_tracker: RwLock::new(TxnTracker::default()),
            auto_checkpoint: AutoCheckpoint::default(),
            auto_checkpoint_error: None,
            value_cache: RwLock::new(ValueCache::new(DEFAULT_VALUE_CACHE_TUPLES)),
            #[cfg(any(test, feature = "sim"))]
            check_value_cache: cfg!(test),
            storage_manager: RwLock::new(storage_manager),
        };

        // Undo transactions the crash left in flight.
        engine.undo_crashed_transactions(&recovery_result.crashed_txns)?;
        // Then redo what committed transactions changed since the last
        // checkpoint. The result stays in memory: the log still holds every
        // change, so a crash before the next checkpoint redoes them again.
        let redone = engine
            .storage_manager
            .write()
            .map_err(|_| StorageError::Other("StorageManager lock poisoned".to_string()))?
            .redo_committed_changes(recovery_result.committed_changes, &engine.committed_txns)?;
        // The next open would do the same work again: when it was a lot, a
        // checkpoint now saves it that. Its failure is no reason to refuse
        // the database, which has been recovered.
        if redone >= REDO_CHECKPOINT_CHANGES
            && let Err(error) = engine.checkpoint()
        {
            engine.auto_checkpoint_error = Some(error);
        }

        Ok(engine)
    }

    /// Recovery undo: physically removes the heap changes of transactions
    /// that were live when the process stopped, then logs an Abort record
    /// for each so later opens need not repeat the pass.
    ///
    /// The pass runs over every relation, not only those named by the
    /// crashed transactions' WAL records: write records are buffered and
    /// may never have reached the log. (No heap page reaches its device
    /// before the log records about it are durable, so every transaction
    /// that left something on a heap has a Begin record in the log and the
    /// crashed set is complete.)
    /// It removes versions whose creator never committed and clears
    /// deletion marks whose deleter never committed; at open no
    /// transaction is live, so "never committed" means aborted or crashed.
    ///
    /// Crash safety: heaps are synced before the Abort records are logged,
    /// and the pass is idempotent, so a crash at any point is repaired by
    /// the next open.
    fn undo_crashed_transactions(
        &mut self,
        crashed_txns: &HashSet<TransactionId>,
    ) -> Result<(), StorageError> {
        if crashed_txns.is_empty() {
            return Ok(());
        }
        self.storage_manager
            .write()
            .map_err(|_| StorageError::Other("StorageManager lock poisoned".to_string()))?
            .undo_uncommitted_versions(&self.committed_txns)?;

        let mut crashed: Vec<TransactionId> = crashed_txns.iter().copied().collect();
        crashed.sort();
        for txn_id in crashed {
            self.wal
                .log(WalRecord::Abort { txn_id })
                .map_err(|e| StorageError::Other(format!("WAL error: {e}")))?;
        }
        self.flush_wal()
    }

    /// Performs a checkpoint: makes the heaps durable, reclaims dead tuple
    /// versions and, when no transaction is live, truncates the WAL.
    ///
    /// The engine also runs it on its own once the WAL reaches the
    /// [`AutoCheckpoint`] threshold (see
    /// [`set_auto_checkpoint`](Self::set_auto_checkpoint)); calling it
    /// directly works under every policy.
    ///
    /// A checkpoint:
    /// 1. Flushes the WAL, then syncs every heap file.
    /// 2. Garbage-collects versions no snapshot can observe (in every
    ///    relation when no transaction is live, else in the open heaps).
    /// 3. With a transaction live, logs a checkpoint record. Recovery still
    ///    needs the live transactions' records, so the log is kept.
    /// 4. With none live (quiescent), truncates the WAL (ADR 0003). GC has
    ///    then removed every version created by a transaction that never
    ///    committed and cleared every deletion mark such a transaction left,
    ///    so once the heaps are synced again no version on disk names a
    ///    non-committed transaction. The committed set is compacted to "every
    ///    id below the next transaction id", and the log is restarted with a
    ///    single checkpoint record carrying that watermark. Recovery rebuilds
    ///    the same committed set from it, and the next transaction id never
    ///    goes back.
    ///
    /// # Errors
    ///
    /// Yields an error if a heap sync, garbage collection or a WAL operation
    /// fails. A crash or error at any point leaves a database that reopens
    /// correctly: either the old log or the truncated one is durable.
    ///
    /// # Examples
    /// ```
    /// use relvar_storage::PersistentEngine;
    /// use tempfile::tempdir;
    /// let dir = tempdir().unwrap();
    /// let mut engine = PersistentEngine::open(dir.path()).unwrap();
    /// engine.checkpoint().unwrap();
    /// ```
    pub fn checkpoint(&mut self) -> Result<(), StorageError> {
        // CRITICAL: Flush WAL first to ensure all prior modifications are logged
        self.flush_wal()?;

        // Now safe to flush heap files (dirty pages to disk)
        self.sync_heaps()?;

        // Garbage collect old versions. The pool resolves each deleter's
        // commit LSN, so reclamation stays constrained by live snapshots.
        // A quiescent checkpoint truncates the WAL, which needs every heap
        // collected, including heaps not opened in this session.
        let quiescent = self.txn_pool.active_count() == 0;
        let gc_lsn = self.get_checkpoint_lsn();
        let txn_pool = &self.txn_pool;
        let committed_txns = &self.committed_txns;
        let mut storage = self
            .storage_manager
            .write()
            .map_err(|_| StorageError::Other("StorageManager lock poisoned".to_string()))?;
        if quiescent {
            storage.garbage_collect_every_relation(gc_lsn, committed_txns, txn_pool)?;
        } else {
            storage.garbage_collect_versions(gc_lsn, committed_txns, txn_pool)?;
            storage.flush_heap_files()?;
        }
        drop(storage);

        if !quiescent {
            // Live transactions still need their records for recovery.
            let min_active_lsn = self.get_checkpoint_lsn();
            self.log_checkpoint_record(min_active_lsn)?;
            return self.flush_wal();
        }
        self.truncate_wal()
    }

    /// The quiescent half of [`checkpoint`](Self::checkpoint): makes GC's
    /// page writes durable, raises the committed watermark to the next
    /// transaction id and restarts the WAL with one checkpoint record.
    ///
    /// Order matters. The heaps are synced before the watermark goes into
    /// the log: a durable watermark with a non-durable GC could count an
    /// aborted transaction's surviving version as committed. If the restart
    /// fails before its commit point the old log stays, and it agrees with
    /// the compacted set on every version left on disk.
    fn truncate_wal(&mut self) -> Result<(), StorageError> {
        self.sync_heaps()?;
        self.committed_txns.compact(self.next_txn_id);
        let base = WalRecord::Checkpoint {
            min_active_lsn: self.wal.current_lsn(),
            dirty_pages: Default::default(),
            committed_below: self.committed_txns.below(),
        };
        self.wal
            .restart(base)
            .map_err(|e| StorageError::Other(format!("WAL truncation error: {e}")))?;
        Ok(())
    }

    /// Syncs every heap file to its device.
    fn sync_heaps(&mut self) -> Result<(), StorageError> {
        self.storage_manager
            .write()
            .map_err(|_| StorageError::Other("StorageManager lock poisoned".to_string()))?
            .flush_heap_files()
    }

    /// Bytes of records in the durable WAL. A quiescent
    /// [`checkpoint`](Self::checkpoint) brings it back down to one record.
    #[must_use]
    pub fn wal_bytes(&self) -> u64 {
        self.wal.log_bytes()
    }

    /// The automatic checkpoint policy. A new engine uses
    /// [`AutoCheckpoint::default`]: a checkpoint once the WAL reaches
    /// [`DEFAULT_AUTO_CHECKPOINT_WAL_BYTES`].
    #[must_use]
    pub const fn auto_checkpoint(&self) -> AutoCheckpoint {
        self.auto_checkpoint
    }

    /// Sets when the engine checkpoints on its own (ADR 0004).
    ///
    /// Under [`AutoCheckpoint::AtWalBytes`], every transaction end (commit
    /// or rollback, autocommit included) that leaves no transaction live
    /// runs [`checkpoint`](Self::checkpoint) when [`wal_bytes`](Self::wal_bytes)
    /// has reached the threshold, so the log is truncated without the
    /// caller asking. [`AutoCheckpoint::Disabled`] leaves it to manual
    /// checkpoints, which work under every policy.
    ///
    /// # Examples
    ///
    /// ```
    /// use core::num::NonZeroU64;
    /// use relvar_core::storage_engine::StorageEngine;
    /// use relvar_core::tuple;
    /// use relvar_core::types::{RelationType, ScalarType, TupleType};
    /// use relvar_storage::PersistentEngine;
    /// use relvar_storage::persistent_engine::AutoCheckpoint;
    /// use relvar_storage::provider::MemProvider;
    ///
    /// let mut engine = PersistentEngine::open_on(MemProvider::new()).unwrap();
    /// let threshold = 4096;
    /// engine.set_auto_checkpoint(AutoCheckpoint::AtWalBytes(
    ///     NonZeroU64::new(threshold).unwrap(),
    /// ));
    /// let heading = TupleType::new().with_attribute("id", ScalarType::Int);
    /// engine.create_relation("R", RelationType::new(heading)).unwrap();
    /// for id in 0..500i64 {
    ///     engine.insert_tuple("R", tuple! { id: id }).unwrap();
    ///     assert!(engine.wal_bytes() < threshold);
    /// }
    /// ```
    pub fn set_auto_checkpoint(&mut self, policy: AutoCheckpoint) {
        self.auto_checkpoint = policy;
    }

    /// Takes the error of the last automatic checkpoint that failed, if
    /// any. The checkpoint that ends a long recovery counts as one.
    ///
    /// An automatic checkpoint runs after its transaction has ended, so
    /// its failure is not the transaction's: the commit or rollback still
    /// returns its own outcome. A failed checkpoint leaves a database that
    /// reopens correctly (see [`checkpoint`](Self::checkpoint)) and the
    /// next quiescent transaction end tries again; this reports why the
    /// log has not shrunk. If the checkpoint failed while switching to the
    /// truncated log, the engine instead [`needs_reopen`](Self::needs_reopen).
    pub fn take_auto_checkpoint_error(&mut self) -> Option<StorageError> {
        self.auto_checkpoint_error.take()
    }

    /// Whether the engine refuses every operation until the database is
    /// reopened.
    ///
    /// A checkpoint that fails while writing or syncing the truncated log's
    /// header (its commit point, ADR 0003) cannot tell whether the old or
    /// the new log is durable. From then on every operation fails, and
    /// reopening the database recovers whichever log is. This tells a
    /// caller, after a failed checkpoint (manual or automatic), that
    /// retrying is useless and only a reopen helps.
    ///
    /// The same holds when a heap flush fails after changed pages had
    /// already left memory: the operating system may have dropped them.
    /// Nothing committed is lost, because recovery redoes it from the log.
    ///
    /// # Examples
    /// ```
    /// use relvar_storage::PersistentEngine;
    /// use tempfile::tempdir;
    /// let dir = tempdir().unwrap();
    /// let mut engine = PersistentEngine::open(dir.path()).unwrap();
    /// engine.checkpoint().unwrap();
    /// assert!(!engine.needs_reopen());
    /// ```
    #[must_use]
    pub fn needs_reopen(&self) -> bool {
        self.wal.is_indeterminate()
            || self
                .storage_manager
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .has_lost_writes()
    }

    /// Lowers the number of changed pages each heap keeps in memory before
    /// they go to the device. Simulation and tests use it to put pages of
    /// live transactions on the device all the time.
    #[cfg(any(test, feature = "sim"))]
    pub fn set_heap_write_back_threshold(&mut self, pages: usize) {
        self.storage_manager
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .set_write_back_threshold(pages);
    }

    /// The most tuples the engine keeps in memory as current relvar values,
    /// over all relvars (see
    /// [`set_value_cache_capacity`](Self::set_value_cache_capacity)).
    #[must_use]
    pub fn value_cache_capacity(&self) -> usize {
        self.value_cache
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .capacity()
    }

    /// Sets how many tuples the engine may keep in memory as current relvar
    /// values, over all relvars (ADR 0013).
    ///
    /// The value a read finds is kept and carried through later writes, so
    /// reading a relvar again does not read its heap. When a new value does
    /// not fit, those read least recently are dropped. `0` keeps none:
    /// every read then scans the heap. The default is
    /// [`DEFAULT_VALUE_CACHE_TUPLES`].
    ///
    /// # Examples
    ///
    /// ```
    /// use relvar_core::storage_engine::StorageEngine;
    /// use relvar_core::tuple;
    /// use relvar_core::types::{RelationType, ScalarType, TupleType};
    /// use relvar_storage::PersistentEngine;
    /// use relvar_storage::provider::MemProvider;
    ///
    /// let mut engine = PersistentEngine::open_on(MemProvider::new()).unwrap();
    /// engine.set_value_cache_capacity(1_000);
    /// let heading = TupleType::new().with_attribute("id", ScalarType::Int);
    /// engine.create_relation("R", RelationType::new(heading)).unwrap();
    /// engine.insert_tuple("R", tuple! { id: 1i64 }).unwrap();
    /// assert_eq!(engine.load_relation("R").unwrap().cardinality(), 1);
    /// ```
    pub fn set_value_cache_capacity(&mut self, tuples: usize) {
        self.value_cache
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .set_capacity(tuples);
    }

    /// Makes every read that the value cache answers also scan the heap,
    /// and fail if the two differ. Simulation and tests use it to check
    /// both at once.
    #[cfg(any(test, feature = "sim"))]
    pub fn set_value_cache_check(&mut self, check: bool) {
        self.check_value_cache = check;
    }

    /// Runs the automatic checkpoint when the policy says it is due.
    ///
    /// Called at the end of every transaction, whatever its outcome. Due
    /// only with no transaction live, so the checkpoint always truncates.
    fn auto_checkpoint_if_due(&mut self) {
        if !self
            .auto_checkpoint
            .is_due(self.wal_bytes(), self.txn_pool.active_count())
        {
            return;
        }
        if let Err(error) = self.checkpoint() {
            self.auto_checkpoint_error = Some(error);
        }
    }

    /// Flush WAL to disk.
    fn flush_wal(&mut self) -> Result<(), StorageError> {
        self.wal
            .flush()
            .map_err(|e| StorageError::Other(format!("WAL flush error: {}", e)))
    }

    /// Get the LSN to checkpoint from (oldest active or current).
    fn get_checkpoint_lsn(&self) -> crate::wal::Lsn {
        self.txn_pool
            .oldest_active_lsn()
            .unwrap_or_else(|| self.wal.current_lsn())
    }

    /// Logs a checkpoint record that keeps the log (some transaction is
    /// live). It still carries the committed watermark, which holds at any
    /// time once a quiescent checkpoint established it.
    fn log_checkpoint_record(
        &mut self,
        min_active_lsn: crate::wal::Lsn,
    ) -> Result<(), StorageError> {
        // Dirty-page tracking is not implemented: the heaps are synced
        // before the record is logged, so none are dirty. (The map is a
        // no_std hashbrown map, so it is inferred from the expected type.)
        self.wal
            .log(WalRecord::Checkpoint {
                min_active_lsn,
                dirty_pages: Default::default(),
                committed_below: self.committed_txns.below(),
            })
            .map_err(|e| StorageError::Other(format!("WAL checkpoint error: {}", e)))?;
        Ok(())
    }

    /// Get snapshot for the current transaction context.
    ///
    /// The snapshot honors the ambient transaction's isolation level:
    /// [`IsolationLevel::ReadCommitted`] builds a fresh snapshot on every
    /// call (latest committed state), while the stronger levels reuse the
    /// snapshot captured when the transaction began.
    fn get_snapshot_for_current_context(
        &self,
    ) -> Result<crate::mvcc::TransactionSnapshot, StorageError> {
        if let Some(txn_id) = self.current_txn {
            self.snapshot_for_txn(txn_id)
        } else {
            // Outside transaction - see all committed data
            Ok(
                crate::mvcc::TransactionSnapshot::new(
                    TransactionId::new(0),
                    self.wal.current_lsn(),
                )
                .with_horizon(self.next_txn_id),
            )
        }
    }

    /// Get the read snapshot for an explicit transaction id.
    ///
    /// This is the level-aware core shared by the ambient read path and
    /// [`load_relation_for_txn`](Self::load_relation_for_txn).
    fn snapshot_for_txn(
        &self,
        txn_id: TransactionId,
    ) -> Result<crate::mvcc::TransactionSnapshot, StorageError> {
        let level = self
            .txn_tracker
            .read()
            .map_err(|_| StorageError::Other("txn tracker lock poisoned".to_string()))?
            .states
            .get(&txn_id)
            .map(|state| state.level)
            .unwrap_or(IsolationLevel::RepeatableRead);

        match level {
            IsolationLevel::ReadCommitted => {
                // Fresh snapshot on every read: observe the latest committed
                // state. The snapshot is a Copy value — no active-set copy.
                // Liveness is resolved against the pool at visibility time:
                // other live transactions' uncommitted changes stay invisible
                // (the transaction itself is excluded so its own writes stay
                // visible). The horizon is the current generator value:
                // transactions that begin after this read are invisible to it.
                Ok(
                    crate::mvcc::TransactionSnapshot::new(txn_id, self.wal.current_lsn())
                        .with_horizon(self.next_txn_id),
                )
            }
            IsolationLevel::RepeatableRead | IsolationLevel::Serializable => {
                // Fixed begin snapshot: repeatable reads for the whole transaction.
                self.txn_pool.get_snapshot(txn_id).ok_or_else(|| {
                    StorageError::Other(format!("Transaction {} not found", txn_id.value()))
                })
            }
        }
    }

    /// Records that `txn_id` read `relation_name` (serializable read set).
    fn note_read(&self, txn_id: TransactionId, relation_name: &str) -> Result<(), StorageError> {
        let mut tracker = self
            .txn_tracker
            .write()
            .map_err(|_| StorageError::Other("txn tracker lock poisoned".to_string()))?;
        if let Some(state) = tracker.states.get_mut(&txn_id) {
            state.read_relations.insert(relation_name.to_string());
        }
        Ok(())
    }

    /// Records that `txn_id` wrote `relation_name` (serializable write set).
    fn note_write(&self, txn_id: TransactionId, relation_name: &str) -> Result<(), StorageError> {
        let mut tracker = self
            .txn_tracker
            .write()
            .map_err(|_| StorageError::Other("txn tracker lock poisoned".to_string()))?;
        if let Some(state) = tracker.states.get_mut(&txn_id) {
            state.written_relations.insert(relation_name.to_string());
        }
        Ok(())
    }
}

impl<P: DeviceProvider> StorageEngine for PersistentEngine<P> {
    type Snapshot = PersistentSnapshot;

    fn create_relation(
        &mut self,
        name: &str,
        relation_type: RelationType,
    ) -> Result<(), StorageError> {
        // The catalog records the log position, which must mean the same
        // after a crash: make every position before it durable.
        self.flush_wal()?;
        let created_lsn = self.wal.current_lsn();
        self.storage_manager
            .write()
            .map_err(|_| StorageError::Other("StorageManager lock poisoned".to_string()))?
            .create_relation_at(name, relation_type, created_lsn)?;
        self.with_cache(|cache| cache.forget(name))?;
        Ok(())
    }

    fn drop_relation(&mut self, name: &str) -> Result<(), StorageError> {
        self.with_cache(|cache| cache.forget(name))?;
        self.storage_manager
            .write()
            .map_err(|_| StorageError::Other("StorageManager lock poisoned".to_string()))?
            .drop_relation(name)
    }

    /// Stores the constraint catalog in the catalog (`catalog.db`), next to
    /// the relation metadata, with the catalog's atomic save.
    fn store_constraints(&mut self, catalog: &ConstraintCatalog) -> Result<(), StorageError> {
        self.storage_manager
            .write()
            .map_err(|_| StorageError::Other("StorageManager lock poisoned".to_string()))?
            .store_constraints(catalog.clone())
    }

    /// Returns the constraints read from the catalog when the engine was
    /// opened (or stored since); `None` if there are none.
    fn load_constraints(&self) -> Option<ConstraintCatalog> {
        let manager = self
            .storage_manager
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let constraints = manager.constraints();
        (!constraints.is_empty()).then(|| constraints.clone())
    }

    fn relation_exists(&self, name: &str) -> bool {
        self.storage_manager
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .relation_exists(name)
    }

    fn get_relation_metadata(&self, name: &str) -> Result<RelationMetadata, StorageError> {
        self.storage_manager
            .read()
            .map_err(|_| StorageError::Other("StorageManager lock poisoned".to_string()))?
            .get_relation_metadata(name)
    }

    fn list_relations(&self) -> Vec<String> {
        self.storage_manager
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .list_relations()
    }

    fn load_relation(&self, name: &str) -> Result<Relation, StorageError> {
        // Use MVCC visibility if in a transaction, otherwise see all committed data.
        // The explicit-txn path applies the transaction's isolation level and
        // records the read for serializable validation.
        if let Some(txn_id) = self.current_txn {
            self.load_relation_for_txn(name, txn_id)
        } else {
            let snapshot = self.get_snapshot_for_current_context()?;
            self.read_value(name, &snapshot)
        }
    }

    fn store_relation(&mut self, name: &str, relation: &Relation) -> Result<(), StorageError> {
        // Fail before beginning an autocommit transaction (no WAL traffic).
        if !self.relation_exists(name) {
            return Err(StorageError::RelationNotFound(name.to_string()));
        }
        let (txn_id, auto_commit) = self.ensure_transaction()?;
        let result = self.store_relation_in_txn(name, relation, txn_id);
        self.finish_auto_commit(txn_id, auto_commit, result)
    }

    fn apply_changes(
        &mut self,
        name: &str,
        removed: &Relation,
        added: &Relation,
    ) -> Result<(), StorageError> {
        // Fail before beginning an autocommit transaction (no WAL traffic).
        let heading = self.get_relation_metadata(name)?.relation_type;
        if removed.relation_type() != &heading || added.relation_type() != &heading {
            return Err(StorageError::Other(format!(
                "Relation type mismatch for {name}"
            )));
        }
        let (txn_id, auto_commit) = self.ensure_transaction()?;
        let result = self.apply_changes_in_txn(name, removed, added, txn_id);
        self.finish_auto_commit(txn_id, auto_commit, result)
    }

    fn insert_tuple(&mut self, name: &str, tuple: Tuple) -> Result<(), StorageError> {
        let (txn_id, auto_commit) = self.ensure_transaction()?;
        let result = self.insert_tuple_in_txn(name, tuple, txn_id);
        self.finish_auto_commit(txn_id, auto_commit, result)
    }

    fn begin_transaction(&mut self) -> Result<Self::Snapshot, StorageError> {
        self.begin_transaction_with_isolation(IsolationLevel::default())
    }

    fn begin_transaction_with_isolation(
        &mut self,
        level: IsolationLevel,
    ) -> Result<Self::Snapshot, StorageError> {
        // Beginning a transaction makes it the ambient context. A previously
        // ambient transaction stays live — it is only displaced, not ended —
        // and remains committable through its own snapshot handle. Use
        // `suspend_transaction` when the displacement must be explicit.
        let txn_id = self.next_txn_id;
        self.next_txn_id = TransactionId::new(
            txn_id
                .value()
                .checked_add(1)
                .ok_or_else(|| StorageError::Other("transaction id overflow".to_string()))?,
        );
        let current_lsn = self.wal.current_lsn();
        // Visibility horizon: every transaction that has begun so far holds
        // an ID below this value, so versions created by transactions that
        // begin after this snapshot are invisible to it.
        let horizon = self.next_txn_id;

        // Nothing is logged yet: the Begin record goes in front of the
        // transaction's first change (see `log_change`), and no heap page
        // with that change reaches a device before the record is durable. So
        // if a crash loses the Begin, nothing on disk carries this id and a
        // later engine may hand it out again.
        self.txn_pool
            .begin(txn_id, current_lsn, horizon)
            .map_err(StorageError::from)?;

        let mut tracker = self
            .txn_tracker
            .write()
            .map_err(|_| StorageError::Other("txn tracker lock poisoned".to_string()))?;
        let begin_commit_index = tracker.commit_order.len();
        tracker.states.insert(
            txn_id,
            TxnState {
                level,
                begin_commit_index,
                read_relations: HashSet::new(),
                written_relations: HashSet::new(),
            },
        );

        self.current_txn = Some(txn_id);

        Ok(PersistentSnapshot { txn_id })
    }

    fn commit_transaction(&mut self, snapshot: Self::Snapshot) -> Result<(), StorageError> {
        let txn_id = snapshot.txn_id;
        // Only a live transaction can commit. A stale handle (cloned
        // before a rollback or a previous commit) is refused with nothing
        // logged: logging a Commit for an aborted transaction would make
        // its never-committed versions visible.
        self.ensure_live(txn_id)?;

        // Serializable validation runs before anything is made durable: a
        // conflict aborts the transaction instead of committing it.
        match self.serializable_conflict(txn_id) {
            Ok(Some(reason)) => {
                self.abort_txn(txn_id)?;
                return Err(StorageError::SerializationFailure(reason));
            }
            Ok(None) => {}
            Err(error) => {
                // Validation itself failed (e.g. a poisoned lock): end the
                // transaction best-effort rather than strand it, then report
                // the original failure.
                let _ = self.abort_txn(txn_id);
                return Err(error);
            }
        }

        // `commit_txn_durable` ends the transaction itself on every failure
        // path — aborted before the commit point, or committed when the
        // commit-point flush left the outcome uncertain — so the trait
        // contract ("on Err the transaction is no longer active") holds
        // without a second abort here (which would only append a duplicate
        // Abort record).
        let result = self.commit_txn_durable(snapshot);
        self.auto_checkpoint_if_due();
        result
    }

    fn rollback_transaction(&mut self, snapshot: Self::Snapshot) -> Result<(), StorageError> {
        // Only a live transaction can roll back; an Abort record after a
        // Commit (or a second Abort) is refused with nothing logged.
        self.ensure_live(snapshot.txn_id)?;
        let result = self.abort_txn(snapshot.txn_id);
        self.auto_checkpoint_if_due();
        result
    }
}

/// Serializable (first-committer-wins) validation and abort plumbing.
impl<P: DeviceProvider> PersistentEngine<P> {
    /// Checks whether committing `txn_id` would violate serializability.
    ///
    /// Returns `Some(reason)` when a transaction that committed after this
    /// one began wrote to a relation this transaction read or wrote.
    /// Conflict detection is at relation granularity: any overlap aborts,
    /// which is conservative (it may abort transactions that would not
    /// actually conflict at tuple granularity) but always safe.
    ///
    /// Schema (DDL) operations are intentionally outside this validation:
    /// the engine versions tuples, not the catalog, so creating or dropping
    /// a relation does not join any transaction's read/write set.
    ///
    /// Returns `Ok(None)` for non-serializable levels, for unknown
    /// transactions, and when no concurrent committed writer overlaps.
    fn serializable_conflict(&self, txn_id: TransactionId) -> Result<Option<String>, StorageError> {
        let tracker = self
            .txn_tracker
            .read()
            .map_err(|_| StorageError::Other("txn tracker lock poisoned".to_string()))?;
        let Some(state) = tracker.states.get(&txn_id) else {
            return Ok(None);
        };
        if state.level != IsolationLevel::Serializable {
            return Ok(None);
        }
        // Transactions that committed while this one was running.
        let concurrent: HashSet<TransactionId> = tracker.commit_order[state.begin_commit_index..]
            .iter()
            .copied()
            .collect();
        if concurrent.is_empty() {
            return Ok(None);
        }
        for relation in state
            .read_relations
            .iter()
            .chain(state.written_relations.iter())
        {
            if let Some(writers) = tracker.relation_writers.get(relation) {
                for writer in writers {
                    if *writer != txn_id && concurrent.contains(writer) {
                        return Ok(Some(format!(
                            "concurrent transaction {} committed changes to relation {relation} \
                             after this transaction began",
                            writer.value(),
                        )));
                    }
                }
            }
        }
        Ok(None)
    }

    /// Aborts `txn_id`: logs the abort, drops its MVCC snapshot and isolation
    /// bookkeeping, and clears the ambient context when it was this
    /// transaction.
    ///
    /// The Abort record is not flushed. If a crash loses it, recovery finds a
    /// Begin with no Commit, which it treats as aborted too, so a lost record
    /// resolves in the safe direction. A transaction that changed nothing
    /// logs nothing.
    ///
    /// A failure to log leaves the transaction live, so the caller can retry.
    ///
    /// Aborted changes need no physical undo: the aborted transaction
    /// never joins `committed_txns`, so MVCC visibility hides the versions
    /// it inserted and ignores the deletion marks (`xmax`) it set — every
    /// version it deleted is visible again. GC later reclaims the inserted
    /// versions and clears the void marks; a later deleter may overwrite
    /// a void mark directly.
    fn abort_txn(&mut self, txn_id: TransactionId) -> Result<(), StorageError> {
        if self.logged_txns.contains(&txn_id) {
            self.wal
                .log(WalRecord::Abort { txn_id })
                .map_err(|e| StorageError::Other(format!("WAL error: {e}")))?;
        }

        // Recycle the transaction's pool slot. A history-ring exhaustion
        // fails typed while the transaction is still live and retryable.
        self.txn_pool.abort(txn_id).map_err(StorageError::from)?;
        self.logged_txns.remove(&txn_id);
        self.with_cache(|cache| cache.abort(txn_id))?;

        // Recycle the transaction's version records (infallible): its
        // versions stay on disk but invisible, for GC to reclaim.
        self.storage_manager
            .write()
            .map_err(|_| StorageError::Other("StorageManager lock poisoned".to_string()))?
            .release_versions_for_txn(txn_id);

        self.txn_tracker
            .write()
            .map_err(|_| StorageError::Other("txn tracker lock poisoned".to_string()))?
            .states
            .remove(&txn_id);

        if self.current_txn == Some(txn_id) {
            self.current_txn = None;
        }

        Ok(())
    }

    /// Makes `snapshot`'s transaction durable with one flush of the log, then
    /// does the MVCC bookkeeping.
    ///
    /// Heaps are not flushed: until a checkpoint does that, the log is the
    /// durable copy of the transaction's changes, and recovery redoes them
    /// (ADR 0011). A transaction that changed nothing touches no device.
    ///
    /// Ordering contract: the WAL commit record is the single commit
    /// point. No in-memory state claims the transaction is committed
    /// before that record is durable, so a failed commit can never leave
    /// the pool disagreeing with the WAL about whether the transaction
    /// committed (the old order mutated the pool first, and a WAL failure
    /// then stranded a "committed" history record behind a fallback abort
    /// that could not retract it).
    ///
    /// On every failure path the transaction is already ended when this
    /// returns `Err` — aborted before the commit point, or ended as
    /// committed when the commit-point flush left the outcome uncertain —
    /// satisfying the [`StorageEngine::commit_transaction`] contract
    /// without the caller needing a second abort.
    fn commit_txn_durable(&mut self, snapshot: PersistentSnapshot) -> Result<(), StorageError> {
        // 1. Pre-flight the history ring: `can_finish` dry-runs the
        //    post-commit pool finish. If the ring is exhausted the commit
        //    fails here — typed, transaction still live, nothing durable —
        //    instead of stranding a durable commit the pool cannot record.
        //    (Sound: the engine drives the pool single-threaded, so no
        //    finish can intervene before the real one in `complete_commit`.)
        if let Err(error) = self.txn_pool.can_finish(snapshot.txn_id) {
            let _ = self.abort_txn(snapshot.txn_id);
            return Err(StorageError::from(error));
        }

        // 2. Nothing logged means nothing changed: there is nothing to make
        //    durable, and forgetting this commit in a crash loses nothing.
        if !self.logged_txns.contains(&snapshot.txn_id) {
            let commit_lsn = self.wal.current_lsn();
            return self.complete_commit(snapshot, commit_lsn);
        }

        // 3. Log the commit record. A failure here aborts with no commit
        //    record in the WAL.
        if let Err(error) = self.wal.log(WalRecord::Commit {
            txn_id: snapshot.txn_id,
        }) {
            let _ = self.abort_txn(snapshot.txn_id);
            return Err(StorageError::Other(format!("WAL error: {error}")));
        }

        // The commit LSN is the position after the Commit record. A snapshot
        // taken before now has a lower LSN, even one taken since the
        // transaction's last change (a begin logs nothing); a snapshot taken
        // from now on has this one or a higher one.
        let commit_lsn = self.wal.current_lsn();

        // 4. THE COMMIT POINT: the changes and the commit record become
        //    durable together (a log flush is atomic). Past this
        //    line the transaction is committed — there is no path back to
        //    "live" or "aborted".
        if let Err(error) = self.wal.flush() {
            // The record may or may not have reached stable storage: the
            // outcome is unknowable, and the WAL is the source of truth.
            // The engine ends the transaction as COMMITTED — ending it as
            // aborted here could resurrect it as committed on recovery
            // (a Commit record replays as committed) while memory says
            // aborted. The error names the uncertainty: the caller must
            // reconcile, not blindly retry.
            self.complete_commit(snapshot, commit_lsn)?;
            return Err(StorageError::Other(format!(
                "WAL commit flush failed ({error}); commit outcome uncertain — \
                 transaction ended as committed, do not blindly retry"
            )));
        }

        // 5. Post-commit bookkeeping. Infallible by construction: the
        //    history ring was pre-flighted, the version release cannot
        //    fail, and the rest is in-memory (lock poisoning is a
        //    bug-state, reported as `Other` like everywhere else).
        self.complete_commit(snapshot, commit_lsn)
    }

    /// Ends `snapshot`'s transaction as committed in memory: pool history,
    /// committed set, isolation bookkeeping, ambient context, and version
    /// claim recycling.
    ///
    /// May only be called at or after the WAL commit point — the commit
    /// record is durable, or its durability is uncertain and the engine
    /// has chosen presumed-commit. There is no abort path back from here.
    /// The history-ring push cannot fail: the caller pre-flighted it with
    /// [`TxnPool::can_finish`].
    fn complete_commit(
        &mut self,
        snapshot: PersistentSnapshot,
        commit_lsn: crate::wal::Lsn,
    ) -> Result<(), StorageError> {
        self.txn_pool
            .commit(snapshot.txn_id, commit_lsn)
            .map_err(|e| {
                StorageError::Other(format!(
                    "internal error: pre-flighted transaction-pool commit failed: {e}"
                ))
            })?;

        self.committed_txns.insert(snapshot.txn_id);
        let others_live = self.txn_pool.active_count() > 0;
        self.with_cache(|cache| cache.commit(snapshot.txn_id, commit_lsn, others_live))?;
        self.logged_txns.remove(&snapshot.txn_id);

        // Bookkeeping: the committed transaction becomes a committed writer
        // of everything it wrote, and joins the commit order used to detect
        // transactions concurrent with still-running ones.
        {
            let mut tracker = self
                .txn_tracker
                .write()
                .map_err(|_| StorageError::Other("txn tracker lock poisoned".to_string()))?;
            let ended = tracker.states.remove(&snapshot.txn_id);
            if tracker.states.is_empty() {
                // No live transaction overlaps this one or any earlier one,
                // so no commit validation will ask about them again.
                tracker.relation_writers.clear();
                tracker.commit_order.clear();
            } else {
                for relation in ended.into_iter().flat_map(|s| s.written_relations) {
                    tracker
                        .relation_writers
                        .entry(relation)
                        .or_default()
                        .push(snapshot.txn_id);
                }
                tracker.commit_order.push(snapshot.txn_id);
            }
        }

        if self.current_txn == Some(snapshot.txn_id) {
            self.current_txn = None;
        }

        // The transaction's versions are now committed: recycle its version
        // records. Infallible, so it cannot fail a durable commit.
        self.storage_manager
            .write()
            .map_err(|_| StorageError::Other("StorageManager lock poisoned".to_string()))?
            .release_versions_for_txn(snapshot.txn_id);

        Ok(())
    }

    /// Resumes a previously suspended transaction as the ambient context.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Other`] when another transaction is already
    /// ambient, or when the suspended transaction is no longer live (it
    /// committed or aborted while suspended).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use relvar_storage::PersistentEngine;
    /// use relvar_core::storage_engine::{IsolationLevel, StorageEngine};
    /// use tempfile::tempdir;
    ///
    /// let dir = tempdir().unwrap();
    /// let mut engine = PersistentEngine::open(dir.path()).unwrap();
    /// let t1 = engine
    ///     .begin_transaction_with_isolation(IsolationLevel::RepeatableRead)
    ///     .unwrap();
    /// let suspended = engine.suspend_transaction().unwrap();
    /// // ... run another transaction here ...
    /// engine.resume_transaction(&suspended).unwrap();
    /// engine.commit_transaction(t1).unwrap();
    /// ```
    pub fn resume_transaction(
        &mut self,
        snapshot: &PersistentSnapshot,
    ) -> Result<(), StorageError> {
        if self.current_txn.is_some() {
            return Err(StorageError::Other(
                "a transaction is already active in this context".to_string(),
            ));
        }
        if self.txn_pool.get_snapshot(snapshot.txn_id).is_none() {
            return Err(StorageError::Other(format!(
                "transaction {} is no longer active",
                snapshot.txn_id.value()
            )));
        }
        self.current_txn = Some(snapshot.txn_id);
        Ok(())
    }

    /// Suspends the ambient transaction without committing or aborting it.
    ///
    /// The transaction stays live — its snapshot, isolation level, and
    /// read/write bookkeeping are kept — but it stops being the ambient
    /// context, so a different transaction can be begun in the meantime.
    /// Returns the suspended transaction's snapshot, or `None` when no
    /// transaction is ambient.
    ///
    /// This is how logically concurrent transactions interleave on this
    /// single-threaded engine: suspend T1, begin and commit T2, then
    /// [`resume_transaction`](Self::resume_transaction) T1.
    pub fn suspend_transaction(&mut self) -> Option<PersistentSnapshot> {
        self.current_txn
            .take()
            .map(|txn_id| PersistentSnapshot { txn_id })
    }
}

// MVCC methods (internal)
impl<P: DeviceProvider> PersistentEngine<P> {
    /// Fails unless `txn_id` is a live transaction.
    ///
    /// Commit and rollback call this first: ending a transaction that
    /// already ended (a stale or cloned [`PersistentSnapshot`]) is an
    /// error and logs nothing.
    fn ensure_live(&self, txn_id: TransactionId) -> Result<(), StorageError> {
        if self.txn_pool.is_live(txn_id) {
            Ok(())
        } else {
            Err(StorageError::Other(format!(
                "transaction {} is not active (already committed or rolled back)",
                txn_id.value()
            )))
        }
    }

    /// Ends an autocommit transaction begun by [`ensure_transaction`](Self::ensure_transaction):
    /// commits it when the operation succeeded, aborts it when it failed.
    ///
    /// Inside an explicit transaction (`auto_commit == false`) the result
    /// is returned unchanged and the transaction stays live.
    fn finish_auto_commit(
        &mut self,
        txn_id: TransactionId,
        auto_commit: bool,
        result: Result<(), StorageError>,
    ) -> Result<(), StorageError> {
        if !auto_commit {
            return result;
        }
        match result {
            Ok(()) => self.commit_transaction(PersistentSnapshot { txn_id }),
            Err(error) => {
                // Best effort: the operation's error is what the caller
                // sees. Without this abort the failed autocommit
                // transaction would stay ambient and swallow later
                // writes into a transaction that never commits.
                let _ = self.abort_txn(txn_id);
                self.auto_checkpoint_if_due();
                Err(error)
            }
        }
    }

    /// Replaces the value of relvar `name`, as seen by `txn_id`, with
    /// `relation`, by applying the difference as MVCC versions.
    ///
    /// TTM: RM Prescription 17 (transactions are atomic) — relational
    /// assignment inside a transaction must be undoable by rollback and by
    /// crash recovery, and must not disturb other transactions' snapshots.
    ///
    /// The transaction's visible state (its snapshot, honoring its
    /// isolation level) is diffed against `relation`:
    ///
    /// - every visible version whose tuple is not in `relation` is marked
    ///   deleted (`xmax = txn_id`) — the version stays on disk, so
    ///   concurrent snapshots keep seeing it and abort/recovery undo it;
    /// - every tuple of `relation` not visible yet is inserted as a new
    ///   version (`xmin = txn_id`), subject to the implicit-key check of
    ///   [`probe_implicit_key`](Self::probe_implicit_key);
    /// - versions this transaction cannot see (other transactions'
    ///   uncommitted inserts, commits after its snapshot) are untouched.
    ///
    /// Each change is WAL-logged (`Delete` / `Insert`) before the heap is
    /// written.
    ///
    /// # Errors
    ///
    /// - [`StorageError::SerializationFailure`] when a version to delete
    ///   was already deleted by another live transaction, or by one that
    ///   committed after this transaction's snapshot, or when a tuple to
    ///   insert was concurrently created by another transaction
    ///   (first-updater-wins write conflict). Nothing is changed.
    /// - Pool exhaustion, WAL or device errors. The statement is atomic:
    ///   changes it already applied are compensated before returning. If
    ///   the compensation itself fails the transaction is aborted (it can
    ///   no longer commit) and the error says so.
    pub(crate) fn store_relation_in_txn(
        &mut self,
        name: &str,
        relation: &Relation,
        txn_id: TransactionId,
    ) -> Result<(), StorageError> {
        let snapshot = self.snapshot_for_txn(txn_id)?;
        let visible = self
            .storage_manager
            .write()
            .map_err(|_| StorageError::Other("StorageManager lock poisoned".to_string()))?
            .visible_versions(name, &snapshot, &self.txn_pool, &self.committed_txns)?;

        // Diff: visible versions to delete, new tuples to insert.
        let mut kept: relvar_core::collections::HashSet<&Tuple> =
            relvar_core::collections::HashSet::with_capacity(visible.len());
        let mut to_delete = Vec::new();
        for version in &visible {
            if relation.contains(&version.tuple) {
                kept.insert(&version.tuple);
            } else {
                to_delete.push(version);
            }
        }
        let candidates: Vec<&Tuple> = relation.tuples().filter(|t| !kept.contains(t)).collect();
        self.write_diff(name, txn_id, &snapshot, &to_delete, &candidates)
    }

    /// Changes the value `txn_id` sees of relvar `name` by deleting the
    /// tuples of `removed` and inserting those of `added`.
    ///
    /// Same result, conflicts and log records as
    /// [`store_relation_in_txn`](Self::store_relation_in_txn) with the
    /// changed value, found through the implicit-key index instead of a
    /// scan when the change is small (ADR 0012).
    pub(crate) fn apply_changes_in_txn(
        &mut self,
        name: &str,
        removed: &Relation,
        added: &Relation,
        txn_id: TransactionId,
    ) -> Result<(), StorageError> {
        let snapshot = self.snapshot_for_txn(txn_id)?;
        // A tuple in both parts ends up present: it is not deleted.
        let to_find: Vec<&Tuple> = removed.tuples().filter(|t| !added.contains(t)).collect();
        let versions = self
            .storage_manager
            .write()
            .map_err(|_| StorageError::Other("StorageManager lock poisoned".to_string()))?
            .visible_versions_of(
                name,
                &to_find,
                &snapshot,
                &self.txn_pool,
                &self.committed_txns,
            )?;
        let to_delete: Vec<&VisibleVersion> = versions.iter().collect();
        let candidates: Vec<&Tuple> = added.tuples().collect();
        self.write_diff(name, txn_id, &snapshot, &to_delete, &candidates)
    }

    /// Deletes the versions `to_delete` and inserts the tuples of
    /// `candidates` that `txn_id` does not see yet, as one statement: every
    /// conflict is found before anything changes, and a failure half way is
    /// compensated.
    fn write_diff(
        &mut self,
        name: &str,
        txn_id: TransactionId,
        snapshot: &crate::mvcc::TransactionSnapshot,
        to_delete: &[&VisibleVersion],
        candidates: &[&Tuple],
    ) -> Result<(), StorageError> {
        // Write-conflict check before anything is mutated: one xmax slot
        // records one deleter, and a deleter that is live or committed
        // (necessarily after our snapshot, since we still see the
        // version) must not be overwritten. A deleter that is neither
        // live nor committed has aborted or crashed: its mark is void and may
        // be replaced.
        for version in to_delete {
            if let Some(deleter) = version.xmax
                && deleter != txn_id
                && (self.txn_pool.is_live(deleter) || self.committed_txns.contains(&deleter))
            {
                return Err(StorageError::SerializationFailure(format!(
                    "could not delete from relation {name}: a tuple was concurrently \
                     deleted or updated by another transaction"
                )));
            }
        }

        // Implicit-key check for every tuple to insert, also before
        // anything is mutated.
        let mut to_insert = Vec::with_capacity(candidates.len());
        for &tuple in candidates {
            match self.probe_implicit_key(name, tuple, snapshot)? {
                KeyProbe::Absent => to_insert.push(tuple),
                KeyProbe::Visible => {}
                KeyProbe::Conflict => return Err(Self::implicit_key_conflict(name)),
            }
        }

        if to_delete.is_empty() && to_insert.is_empty() {
            return self.note_write(txn_id, name);
        }
        self.with_cache(|cache| cache.begin_change(name, snapshot))?;
        let mut applied = AppliedChanges::default();
        let result = self.apply_relation_diff(name, txn_id, to_delete, &to_insert, &mut applied);
        if let Err(error) = result {
            self.with_cache(|cache| cache.forget(name))?;
            let undone = self.compensate(name, txn_id, to_delete, &to_insert, &applied);
            if let Err(undo_error) = undone {
                // The statement's partial effects could not be removed:
                // committing would publish them, so the transaction ends.
                let _ = self.abort_txn(txn_id);
                return Err(StorageError::Other(format!(
                    "writing the change failed ({error}) and undoing its partial changes \
                     failed ({undo_error}); the transaction was rolled back"
                )));
            }
            return Err(error);
        }

        let removed = to_delete.iter().map(|version| &version.tuple);
        self.with_cache(|cache| {
            cache.apply_change(name, txn_id, removed, to_insert.iter().copied())
        })?;
        self.note_write(txn_id, name)
    }

    /// Logs and applies a statement's diff, recording every applied
    /// heap change in `applied` so a failure can be compensated.
    fn apply_relation_diff(
        &mut self,
        name: &str,
        txn_id: TransactionId,
        to_delete: &[&VisibleVersion],
        to_insert: &[&Tuple],
        applied: &mut AppliedChanges,
    ) -> Result<(), StorageError> {
        let mut manager = self
            .storage_manager
            .write()
            .map_err(|_| StorageError::Other("StorageManager lock poisoned".to_string()))?;

        for version in to_delete {
            let record = delete_record(name, txn_id, &version.tuple)?;
            log_change(&mut self.wal, &mut self.logged_txns, txn_id, record)?;
            applied.logged_deletes += 1;
            make_room(&mut self.wal, &mut manager, name, 1)?;
            let previous = manager.mark_deleted(name, version.tuple_id, txn_id)?;
            applied.deleted.push((version.tuple_id, previous));
        }

        for tuples in to_insert.chunks(INSERT_BATCH) {
            for tuple in tuples {
                let record = insert_record(name, txn_id, tuple)?;
                log_change(&mut self.wal, &mut self.logged_txns, txn_id, record)?;
                applied.logged_inserts += 1;
            }
            make_room(&mut self.wal, &mut manager, name, tuples.len())?;
            manager.insert_versions(name, tuples, txn_id, &mut applied.inserted)?;
        }
        Ok(())
    }

    /// Undoes a failed statement's applied heap changes: restores each
    /// deleted version's previous `xmax` and hides each inserted version
    /// from its own transaction (`xmax = txn_id`; after commit such a
    /// version is visible to nobody and GC reclaims it, after abort its
    /// creator never committed). Claims no version records.
    ///
    /// The statement's log records are undone too, by logging the opposite
    /// changes: the transaction may still commit, and recovery would redo
    /// them.
    fn compensate(
        &mut self,
        name: &str,
        txn_id: TransactionId,
        to_delete: &[&VisibleVersion],
        to_insert: &[&Tuple],
        applied: &AppliedChanges,
    ) -> Result<(), StorageError> {
        let mut manager = self
            .storage_manager
            .write()
            .map_err(|_| StorageError::Other("StorageManager lock poisoned".to_string()))?;
        for &(tuple_id, previous) in applied.deleted.iter().rev() {
            manager.restore_xmax(name, tuple_id, previous)?;
        }
        for &tuple_id in applied.inserted.iter().rev() {
            manager.restore_xmax(name, tuple_id, Some(txn_id))?;
        }
        for tuple in &to_insert[..applied.logged_inserts] {
            let record = delete_record(name, txn_id, tuple)?;
            log_change(&mut self.wal, &mut self.logged_txns, txn_id, record)?;
        }
        for version in &to_delete[..applied.logged_deletes] {
            let record = insert_record(name, txn_id, &version.tuple)?;
            log_change(&mut self.wal, &mut self.logged_txns, txn_id, record)?;
        }
        Ok(())
    }

    /// Ensures a transaction is active.
    ///
    /// Provides the current transaction ID along with an auto-commit status flag.
    fn ensure_transaction(&mut self) -> Result<(TransactionId, bool), StorageError> {
        if let Some(txn_id) = self.current_txn {
            Ok((txn_id, false))
        } else {
            let snapshot = self.begin_transaction()?;
            Ok((snapshot.txn_id, true))
        }
    }

    #[allow(dead_code)]
    pub(crate) fn load_relation_for_txn(
        &self,
        name: &str,
        txn_id: TransactionId,
    ) -> Result<Relation, StorageError> {
        let snapshot = self.snapshot_for_txn(txn_id)?;
        self.note_read(txn_id, name)?;
        self.read_value(name, &snapshot)
    }

    /// Runs `step` on the value cache.
    fn with_cache<T>(&self, step: impl FnOnce(&mut ValueCache) -> T) -> Result<T, StorageError> {
        let mut cache = self
            .value_cache
            .write()
            .map_err(|_| StorageError::Other("value cache lock poisoned".to_string()))?;
        Ok(step(&mut cache))
    }

    /// The value of relvar `name` that `snapshot` sees: from the value
    /// cache if it knows, else from the heap (ADR 0013).
    fn read_value(
        &self,
        name: &str,
        snapshot: &crate::mvcc::TransactionSnapshot,
    ) -> Result<Relation, StorageError> {
        // A heap that needs a reopen refuses reads: let the scan say so.
        let refuses_reads = self
            .storage_manager
            .read()
            .map_err(|_| StorageError::Other("StorageManager lock poisoned".to_string()))?
            .heap_has_lost_writes(name);
        if refuses_reads {
            return self.scan_value(name, snapshot);
        }
        let cached = self.with_cache(|cache| cache.read(name, snapshot))?;
        #[cfg(any(test, feature = "sim"))]
        if let Some(value) = &cached
            && self.check_value_cache
            && *value != self.scan_value(name, snapshot)?
        {
            return Err(StorageError::Other(format!(
                "the cached value of relation {name} is not the one on the heap"
            )));
        }
        if let Some(value) = cached {
            return Ok(value);
        }
        let value = self.scan_value(name, snapshot)?;
        self.with_cache(|cache| cache.fill(name, snapshot, &value))?;
        Ok(value)
    }

    /// The value of relvar `name` that `snapshot` sees, from the heap.
    fn scan_value(
        &self,
        name: &str,
        snapshot: &crate::mvcc::TransactionSnapshot,
    ) -> Result<Relation, StorageError> {
        self.storage_manager
            .write()
            .map_err(|_| StorageError::Other("StorageManager lock poisoned".to_string()))?
            .scan_relation(name, snapshot, &self.txn_pool, &self.committed_txns)
    }

    /// Inserts `tuple` into relvar `name` as seen by `txn_id`.
    ///
    /// TTM: RM Proscription 3 — the whole heading is a key, so the insert
    /// follows [`probe_implicit_key`](Self::probe_implicit_key): a tuple
    /// the transaction already sees is a no-op (nothing written, nothing
    /// WAL-logged), a tuple concurrently created by another transaction is
    /// a write conflict, and only a fresh tuple gets a new version.
    ///
    /// # Errors
    ///
    /// - [`StorageError::SerializationFailure`] on a concurrent creation
    ///   (first-updater-wins). Nothing is changed.
    /// - [`StorageError::RelationNotFound`], pool exhaustion, WAL or
    ///   device errors.
    pub(crate) fn insert_tuple_in_txn(
        &mut self,
        name: &str,
        tuple: Tuple,
        txn_id: TransactionId,
    ) -> Result<(), StorageError> {
        let snapshot = self.snapshot_for_txn(txn_id)?;
        match self.probe_implicit_key(name, &tuple, &snapshot)? {
            KeyProbe::Visible => return Ok(()),
            KeyProbe::Conflict => return Err(Self::implicit_key_conflict(name)),
            KeyProbe::Absent => {}
        }

        let record = insert_record(name, txn_id, &tuple)?;
        log_change(&mut self.wal, &mut self.logged_txns, txn_id, record)?;
        self.with_cache(|cache| cache.begin_change(name, &snapshot))?;

        let mut manager = self
            .storage_manager
            .write()
            .map_err(|_| StorageError::Other("StorageManager lock poisoned".to_string()))?;
        let inserted = make_room(&mut self.wal, &mut manager, name, 1)
            .and_then(|()| manager.insert_versions(name, &[&tuple], txn_id, &mut Vec::new()));
        drop(manager);
        if let Err(error) = inserted {
            self.with_cache(|cache| cache.forget(name))?;
            // The log says the tuple was inserted, and the transaction may
            // still commit: log the opposite, or end the transaction.
            let undone = delete_record(name, txn_id, &tuple).and_then(|record| {
                log_change(&mut self.wal, &mut self.logged_txns, txn_id, record)
            });
            if let Err(undo_error) = undone {
                let _ = self.abort_txn(txn_id);
                return Err(StorageError::Other(format!(
                    "insert failed ({error}) and taking its log record back failed \
                     ({undo_error}); the transaction was rolled back"
                )));
            }
            return Err(error);
        }

        self.with_cache(|cache| cache.apply_change(name, txn_id, [], [&tuple]))?;
        self.note_write(txn_id, name)
    }
}

/// Implicit-key enforcement (TTM RM Proscription 3).
impl<P: DeviceProvider> PersistentEngine<P> {
    /// Classifies an insert of `tuple` into relvar `name` by a transaction
    /// with `snapshot`, from the versions of equal tuples on the heap.
    ///
    /// Every relation's whole heading is a candidate key, so each logical
    /// tuple has a single version chain (the invariant
    /// `theorem_at_most_one_visible_version` in `verify/verus/mvcc.rs`
    /// assumes). For an equal tuple's version `v`:
    ///
    /// 1. `v` visible to the snapshot → [`KeyProbe::Visible`]: the tuple is
    ///    already in the relation the transaction sees; inserting it is a
    ///    no-op (set semantics). This wins over any conflict.
    /// 2. `v` created by another transaction that is still live, or that
    ///    committed after the snapshot was taken (its creation is not
    ///    visible), and not deleted by its own creator → a concurrent
    ///    creation of the same tuple: [`KeyProbe::Conflict`]
    ///    (first-updater-wins, like two concurrent deletes in
    ///    [`store_relation_in_txn`](Self::store_relation_in_txn)). This is
    ///    conservative: such a version later deleted by a third
    ///    transaction still conflicts.
    /// 3. Otherwise (versions of aborted or crashed creators, of creators
    ///    that deleted them again, or committed versions whose deletion the
    ///    snapshot sees) → [`KeyProbe::Absent`]: a new version may be
    ///    created.
    ///
    /// The versions come from the heap file's implicit-key index, so the
    /// probe costs one hash lookup (plus a page read per equal version).
    fn probe_implicit_key(
        &self,
        name: &str,
        tuple: &Tuple,
        snapshot: &crate::mvcc::TransactionSnapshot,
    ) -> Result<KeyProbe, StorageError> {
        let versions = self
            .storage_manager
            .write()
            .map_err(|_| StorageError::Other("StorageManager lock poisoned".to_string()))?
            .versions_of(name, tuple)?;
        let mut probe = KeyProbe::Absent;
        for version in &versions {
            if crate::mvcc::visibility::is_visible(
                version,
                snapshot,
                &self.txn_pool,
                &self.committed_txns,
            ) {
                return Ok(KeyProbe::Visible);
            }
            if self.is_concurrent_creation(version, snapshot) {
                probe = KeyProbe::Conflict;
            }
        }
        Ok(probe)
    }

    /// Whether `version` (invisible to `snapshot`) was created by a
    /// transaction concurrent with the snapshot's — live, or committed
    /// after the snapshot — and not deleted again by that creator.
    fn is_concurrent_creation(
        &self,
        version: &crate::mvcc::VersionMetadata,
        snapshot: &crate::mvcc::TransactionSnapshot,
    ) -> bool {
        let creator = version.xmin;
        if creator == snapshot.txn_id || version.xmax == Some(creator) {
            return false;
        }
        self.txn_pool.is_live(creator)
            || (self.committed_txns.contains(&creator)
                && !crate::mvcc::visibility::is_created_visible(
                    version,
                    snapshot,
                    &self.txn_pool,
                    &self.committed_txns,
                ))
    }

    /// The write-conflict error for a concurrently created tuple.
    fn implicit_key_conflict(name: &str) -> StorageError {
        StorageError::SerializationFailure(format!(
            "could not insert into relation {name}: an equal tuple was concurrently \
             inserted by another transaction"
        ))
    }
}

/// Outcome of [`PersistentEngine::probe_implicit_key`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyProbe {
    /// A version of the tuple is visible: the insert is a no-op.
    Visible,
    /// A concurrent transaction created the tuple: write conflict.
    Conflict,
    /// No visible or concurrent version: create a new version.
    Absent,
}

/// Logs a change of `txn_id`, preceded by its Begin record if this is the
/// transaction's first.
fn log_change<D: BlockDevice>(
    wal: &mut WalManager<D>,
    logged_txns: &mut HashSet<TransactionId>,
    txn_id: TransactionId,
    record: WalRecord,
) -> Result<(), StorageError> {
    let wal_error = |e| StorageError::Other(format!("WAL error: {e}"));
    if !logged_txns.contains(&txn_id) {
        wal.log(WalRecord::Begin { txn_id }).map_err(wal_error)?;
        logged_txns.insert(txn_id);
    }
    wal.log(record).map_err(wal_error)?;
    Ok(())
}

/// Before a change to at most `pages` pages of relation `name`: if its heap
/// would then hold too many changed pages, makes the log durable and hands
/// the ones it holds now to the device.
///
/// This is where WAL-before-data is kept outside a checkpoint: with room
/// made here, the page journal never writes pages back on its own.
fn make_room<P: DeviceProvider>(
    wal: &mut WalManager<P::Device>,
    manager: &mut StorageManager<P>,
    name: &str,
    pages: usize,
) -> Result<(), StorageError> {
    if !manager.is_write_back_due(name, pages) {
        return Ok(());
    }
    wal.flush()
        .map_err(|e| StorageError::Other(format!("WAL flush error: {e}")))?;
    manager.write_back(name)
}

/// The log record of inserting `tuple` into relation `name`.
fn insert_record(
    name: &str,
    txn_id: TransactionId,
    tuple: &Tuple,
) -> Result<WalRecord, StorageError> {
    Ok(WalRecord::Insert {
        txn_id,
        relation_name: name.to_string(),
        tuple_data: tuple_bytes(tuple)?,
    })
}

/// The log record of deleting `tuple` from relation `name`.
fn delete_record(
    name: &str,
    txn_id: TransactionId,
    tuple: &Tuple,
) -> Result<WalRecord, StorageError> {
    Ok(WalRecord::Delete {
        txn_id,
        relation_name: name.to_string(),
        key_values: tuple_bytes(tuple)?,
    })
}

fn tuple_bytes(tuple: &Tuple) -> Result<Vec<u8>, StorageError> {
    postcard::to_allocvec(tuple)
        .map_err(|e| StorageError::Other(format!("Tuple serialization error: {e}")))
}

/// Heap changes a `store_relation` statement has applied so far, kept so
/// a failure part-way can be compensated (statement atomicity).
#[derive(Debug, Default)]
struct AppliedChanges {
    /// How many of the statement's deletions, then insertions, are in the
    /// log. The last one logged may be missing from the lists below.
    logged_deletes: usize,
    logged_inserts: usize,
    /// Versions marked deleted, with their previous `xmax`.
    deleted: Vec<(relvar_storage_core::slotted::TupleId, Option<TransactionId>)>,
    /// Versions inserted.
    inserted: Vec<relvar_storage_core::slotted::TupleId>,
}

#[cfg(test)]
mod tests;
