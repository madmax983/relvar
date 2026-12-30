//! Storage Manager for physical data management.
//!
//! This module handles the physical storage layer operations, including:
//! - Catalog management (metadata)
//! - Heap file management (tuple storage)
//! - Garbage collection
//!
//! It abstracts the physical storage details from the transaction management layer.

use crate::mvcc::visibility::is_visible;
use crate::mvcc::{DEFAULT_VERSION_POOL_CAPACITY, TransactionSnapshot, TxnPool, VersionPool};
use crate::provider::{CATALOG_DEVICE, DefaultProvider, DeviceProvider, heap_journal_device};
use crate::storage::heap::HeadingCache;
use crate::storage::heap::redo::NetChanges;
use crate::storage::{Catalog, CatalogError, HeapError, HeapFile};
use crate::wal::TransactionId;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use relvar_core::collections::HashSet;
use relvar_core::constraints::ConstraintCatalog;
use relvar_core::storage_engine::{RelationMetadata, StorageError};
use relvar_core::types::RelationType;
use relvar_core::values::{Relation, Tuple};
use relvar_storage_core::page_journal::{DEFAULT_SPILL_THRESHOLD, JournaledDevice};
use relvar_storage_core::slotted::TupleId;

/// The device a heap lives on: the provider's device for its pages, with a
/// page journal that repairs torn pages (ADR 0008).
pub(crate) type HeapDevice<P> =
    JournaledDevice<<P as DeviceProvider>::Device, <P as DeviceProvider>::Device>;

/// A tuple version visible to some snapshot, with its internal address.
///
/// Storage-internal (TTM Proscription 6): produced and consumed only by
/// the engine's transactional `store_relation` and `apply_changes`.
#[derive(Debug)]
pub(crate) struct VisibleVersion {
    /// Internal address of the version.
    pub(crate) tuple_id: TupleId,
    /// The version's current deleter, if any. A visible version's deleter
    /// is one the snapshot does not honor: aborted, crashed, still live,
    /// or committed after the snapshot was taken.
    pub(crate) xmax: Option<TransactionId>,
    /// The tuple value.
    pub(crate) tuple: Tuple,
}

/// Storage Manager handling physical storage operations.
///
/// Its catalog and heaps are block devices from a [`DeviceProvider`].
pub struct StorageManager<P: DeviceProvider = DefaultProvider> {
    /// The device holding the catalog.
    catalog_device: P::Device,
    /// System catalog containing relation metadata.
    catalog: Catalog,
    /// Open heap files, keyed by relation name.
    heap_files: BTreeMap<String, HeapFile<HeapDevice<P>>>,
    /// Caller-owned, fixed-capacity MVCC version pool.
    ///
    /// All versioned heap operations (`insert`/`scan`/`gc`) claim version
    /// records and check out page working buffers from this pool instead of
    /// allocating per version. Exhaustion fails with a typed
    /// [`StorageError`](relvar_core::storage_engine::StorageError) and never
    /// panics.
    version_pool: VersionPool,
    /// Changed pages one heap may hold in memory before the engine makes
    /// the log durable and writes them back.
    write_back_threshold: usize,
    /// Where the devices come from. Declared last: a directory provider
    /// holds the directory lock, released only after the devices close.
    provider: P,
}

impl<P: DeviceProvider> StorageManager<P> {
    /// Opens the storage of the database `provider` holds, with a default
    /// version pool.
    ///
    /// # Errors
    ///
    /// Returns an error if the catalog device cannot be opened or read.
    pub fn new(provider: P) -> Result<Self, StorageError> {
        Self::with_version_pool(provider, VersionPool::new(DEFAULT_VERSION_POOL_CAPACITY))
    }

    /// Opens the storage of the database `provider` holds, with an explicit
    /// version pool.
    ///
    /// The pool is caller-owned and fixed-capacity: pass a smaller pool to
    /// bound memory on constrained targets. Exhaustion of the pool during
    /// versioned operations fails with a typed error, never a panic.
    ///
    /// # Errors
    ///
    /// Returns an error if the catalog device cannot be opened or read.
    pub fn with_version_pool(
        mut provider: P,
        version_pool: VersionPool,
    ) -> Result<Self, StorageError> {
        let mut catalog_device = provider.open_device(CATALOG_DEVICE)?;
        let catalog =
            Catalog::load_from(&mut catalog_device).map_err(Self::convert_catalog_error)?;

        Ok(Self {
            catalog_device,
            catalog,
            heap_files: BTreeMap::new(),
            version_pool,
            write_back_threshold: DEFAULT_SPILL_THRESHOLD,
            provider,
        })
    }

    /// Save the catalog to its device.
    fn save_catalog(&mut self) -> Result<(), StorageError> {
        self.catalog
            .save_to(&mut self.catalog_device)
            .map_err(Self::convert_catalog_error)
    }

    /// Convert CatalogError to StorageError.
    fn convert_catalog_error(e: CatalogError) -> StorageError {
        match e {
            #[cfg(feature = "std")]
            CatalogError::Io(io_err) => {
                StorageError::Other(format!("Catalog I/O error: {}", io_err))
            }
            CatalogError::Device(e) => StorageError::Other(format!("Catalog device error: {e}")),
            CatalogError::Corrupted(e) => StorageError::Other(format!("Catalog is corrupted: {e}")),
            CatalogError::Serialization(s) => {
                StorageError::Other(format!("Catalog serialization error: {}", s))
            }
            CatalogError::RelationNotFound(r) => StorageError::RelationNotFound(r),
            CatalogError::RelationExists(r) => StorageError::RelationAlreadyExists(r),
            e @ (CatalogError::ConstraintOnUnknownRelation(_)
            | CatalogError::RelationReferenced { .. }
            | CatalogError::RelationReferencedByAssertion { .. }) => {
                StorageError::Other(format!("Catalog error: {}", e))
            }
        }
    }

    /// Convert HeapError to StorageError.
    ///
    /// MVCC pool exhaustion keeps its typed variant (never downgraded to
    /// `Other`): callers can match on it and retry after commit/abort.
    fn convert_heap_error(e: HeapError) -> StorageError {
        match e {
            HeapError::Mvcc(mvcc_err) => StorageError::from(mvcc_err),
            _ => StorageError::Other(format!("Heap error: {}", e)),
        }
    }

    /// Validate that a relvar name is safe for use in file paths.
    fn validate_relvar_name(name: &str) -> Result<(), StorageError> {
        if name.is_empty() {
            return Err(StorageError::Other(
                "Relvar name cannot be empty".to_string(),
            ));
        }

        if name.contains('/') || name.contains('\\') {
            return Err(StorageError::Other(format!(
                "Relvar name '{}' cannot contain path separators",
                name
            )));
        }

        if name == "." || name == ".." || name.contains("..") {
            return Err(StorageError::Other(format!(
                "Relvar name '{}' cannot contain parent directory references",
                name
            )));
        }

        Ok(())
    }

    /// Create a new relation.
    pub fn create_relation(
        &mut self,
        name: &str,
        relation_type: RelationType,
    ) -> Result<(), StorageError> {
        self.create_relation_at(name, relation_type, crate::wal::Lsn::new(0))
    }

    /// [`create_relation`](Self::create_relation) at log position
    /// `created_lsn`: recovery ignores older log records for `name`, which
    /// belong to a dropped relation. The log before it must be durable, so
    /// that the position is never handed out again after a crash.
    pub(crate) fn create_relation_at(
        &mut self,
        name: &str,
        relation_type: RelationType,
        created_lsn: crate::wal::Lsn,
    ) -> Result<(), StorageError> {
        Self::validate_relvar_name(name)?;

        if self.catalog.relation_exists(name) {
            return Err(StorageError::RelationAlreadyExists(name.to_string()));
        }

        // The heap's device name, relative to the database.
        let heap_file_name = crate::provider::heap_device(name);

        // Create the heap file, with an empty page journal
        let device = self.provider.create_device(&heap_file_name)?;
        let journal = self
            .provider
            .create_device(&heap_journal_device(&heap_file_name))?;
        let device = Self::journaled(device, journal, &heap_file_name)?;
        let heap_file = HeapFile::create_on_device(device, relation_type.clone());

        // Add to catalog
        self.catalog
            .create_relation_at(
                name.to_string(),
                relation_type,
                heap_file_name,
                created_lsn.value(),
            )
            .map_err(Self::convert_catalog_error)?;

        // Save catalog
        self.save_catalog()?;

        // Cache the heap file
        self.heap_files.insert(name.to_string(), heap_file);

        Ok(())
    }

    /// The database's stored declarative constraints.
    pub fn constraints(&self) -> &ConstraintCatalog {
        self.catalog.constraints()
    }

    /// Replaces the database's stored declarative constraints and saves the
    /// catalog (atomically and durably; see [`Catalog::save`]).
    ///
    /// On failure the previously stored constraints remain in effect, both
    /// in memory and on disk.
    pub fn store_constraints(
        &mut self,
        constraints: ConstraintCatalog,
    ) -> Result<(), StorageError> {
        let previous = self.catalog.constraints().clone();
        self.catalog
            .set_constraints(constraints)
            .map_err(Self::convert_catalog_error)?;
        if let Err(save_error) = self.save_catalog() {
            // Infallible: `previous` was valid against these relations.
            let _ = self.catalog.set_constraints(previous);
            return Err(save_error);
        }
        Ok(())
    }

    /// Drop a relation.
    pub fn drop_relation(&mut self, name: &str) -> Result<(), StorageError> {
        // Remove from catalog (with the constraints declared on it)
        let previous = self.catalog.clone();
        let metadata = self
            .catalog
            .drop_relation(name)
            .map_err(Self::convert_catalog_error)?;

        // Save catalog; if that fails the relation is still on disk, so
        // keep it in the in-memory catalog too.
        if let Err(save_error) = self.save_catalog() {
            self.catalog = previous;
            return Err(save_error);
        }

        // Remove heap file from cache
        self.heap_files.remove(name);

        // Delete the heap file, then its page journal (a journal left
        // behind is reset by the next create of the same relvar)
        self.provider.remove_device(&metadata.heap_file)?;
        self.provider
            .remove_device(&heap_journal_device(&metadata.heap_file))?;

        Ok(())
    }

    /// Check if a relation exists.
    pub fn relation_exists(&self, name: &str) -> bool {
        self.catalog.relation_exists(name)
    }

    /// Get relation metadata.
    pub fn get_relation_metadata(&self, name: &str) -> Result<RelationMetadata, StorageError> {
        let metadata = self
            .catalog
            .get_relation(name)
            .map_err(Self::convert_catalog_error)?;

        Ok(RelationMetadata {
            name: name.to_string(),
            relation_type: metadata.relation_type.clone(),
        })
    }

    /// List all relations.
    pub fn list_relations(&self) -> Vec<String> {
        self.catalog.list_relations()
    }

    /// Opens a heap device with its page journal, repairing torn pages.
    fn journaled(
        device: P::Device,
        journal: P::Device,
        heap_file: &str,
    ) -> Result<HeapDevice<P>, StorageError> {
        JournaledDevice::open(device, journal).map_err(|e| {
            StorageError::Other(format!(
                "Heap {heap_file}: page journal recovery failed: {e}"
            ))
        })
    }

    /// Get or open a heap file for a relation.
    ///
    /// Takes the catalog and heap-file cache as separate parameters (rather
    /// than `&mut self`) so callers can hold disjoint borrows of the version
    /// pool alongside the returned heap file.
    fn get_or_open_heap_file<'a>(
        provider: &mut P,
        catalog: &Catalog,
        heap_files: &'a mut BTreeMap<String, HeapFile<HeapDevice<P>>>,
        name: &str,
    ) -> Result<&'a mut HeapFile<HeapDevice<P>>, StorageError> {
        use alloc::collections::btree_map::Entry;
        // Fast path without allocating the key: every insert probes the
        // implicit key and then writes, so this runs twice per tuple.
        if heap_files.contains_key(name) {
            return heap_files.get_mut(name).ok_or_else(|| {
                StorageError::Other(format!("heap file for relation {name} vanished"))
            });
        }
        match heap_files.entry(name.to_string()) {
            Entry::Occupied(entry) => Ok(entry.into_mut()),
            Entry::Vacant(entry) => {
                let metadata = catalog
                    .get_relation(name)
                    .map_err(Self::convert_catalog_error)?;

                // Opening the journaled device repairs any page a crash
                // tore, before anything reads the heap.
                let device = provider.open_device(&metadata.heap_file)?;
                let journal = provider.open_device(&heap_journal_device(&metadata.heap_file))?;
                let device = Self::journaled(device, journal, &metadata.heap_file)?;
                let heap_file = HeapFile::open_on_device(device, metadata.relation_type.clone());

                Ok(entry.insert(heap_file))
            }
        }
    }

    /// Scan a relation with visibility filtering (MVCC).
    pub fn scan_relation(
        &mut self,
        name: &str,
        snapshot: &TransactionSnapshot,
        pool: &crate::mvcc::TxnPool,
        committed_txns: &crate::mvcc::CommittedTxns,
    ) -> Result<Relation, StorageError> {
        // Get metadata
        let metadata = self
            .catalog
            .get_relation(name)
            .map_err(Self::convert_catalog_error)?;

        // Need relation type for building result
        let rel_type = metadata.relation_type.clone();

        // Get or open heap file. The heap-file cache and the version pool are
        // disjoint fields, so both borrows can be live at once.
        let heap_file = Self::get_or_open_heap_file(
            &mut self.provider,
            &self.catalog,
            &mut self.heap_files,
            name,
        )?;
        let version_pool = &mut self.version_pool;

        // Scan with visibility filtering
        let tuples = heap_file
            .scan_visible(snapshot, pool, version_pool, committed_txns)
            .map_err(Self::convert_heap_error)?;

        // Build relation from visible tuples
        Relation::from_tuples(rel_type, tuples)
            .map_err(|e| StorageError::Other(format!("Failed to build relation: {}", e)))
    }

    /// Insert a tuple into a relation with versioning.
    pub fn insert_tuple(
        &mut self,
        name: &str,
        tuple: Tuple,
        txn_id: TransactionId,
    ) -> Result<(), StorageError> {
        let heap_file = Self::get_or_open_heap_file(
            &mut self.provider,
            &self.catalog,
            &mut self.heap_files,
            name,
        )?;
        let version_pool = &mut self.version_pool;
        heap_file
            .insert_tuple_versioned(&tuple, txn_id, version_pool)
            .map_err(Self::convert_heap_error)?;
        Ok(())
    }

    /// Inserts a version of each of `tuples` and appends their internal
    /// addresses to `inserted`, in order; on an error, those of the tuples
    /// inserted before it.
    ///
    /// The addresses are used by the engine to compensate a failed
    /// statement; they never leave the storage layer (TTM Proscription 6).
    pub(crate) fn insert_versions(
        &mut self,
        name: &str,
        tuples: &[&Tuple],
        txn_id: TransactionId,
        inserted: &mut Vec<TupleId>,
    ) -> Result<(), StorageError> {
        let heap_file = Self::get_or_open_heap_file(
            &mut self.provider,
            &self.catalog,
            &mut self.heap_files,
            name,
        )?;
        let tuples: Vec<(&Tuple, TransactionId)> = tuples.iter().map(|t| (*t, txn_id)).collect();
        heap_file
            .insert_tuples_versioned(&tuples, &mut self.version_pool, inserted)
            .map_err(Self::convert_heap_error)
    }

    /// Returns the version metadata (`xmin`, `xmax`) of every version of
    /// relation `name` whose tuple equals `tuple`, whoever created or
    /// deleted it.
    ///
    /// TTM: RM Proscription 3 — the engine enforces the implicit key (the
    /// whole heading) across versions with this lookup. It is served by
    /// the heap file's in-memory implicit-key index (built on first use
    /// with one scan, then O(1) per lookup; see
    /// [`key_index`](crate::storage::heap::key_index)).
    ///
    /// # Errors
    ///
    /// [`StorageError::RelationNotFound`] for an unknown relation, a typed
    /// pool-exhaustion error, or a device/decode error.
    pub(crate) fn versions_of(
        &mut self,
        name: &str,
        tuple: &Tuple,
    ) -> Result<Vec<crate::mvcc::VersionMetadata>, StorageError> {
        let heap_file = Self::get_or_open_heap_file(
            &mut self.provider,
            &self.catalog,
            &mut self.heap_files,
            name,
        )?;
        heap_file
            .versions_of(tuple, &mut self.version_pool)
            .map_err(Self::convert_heap_error)
    }

    /// Test-only: checks every open heap file's implicit-key index against
    /// a full scan of its heap.
    #[cfg(test)]
    pub(crate) fn check_key_indexes(&mut self) -> Result<(), String> {
        for (name, heap_file) in &mut self.heap_files {
            heap_file
                .check_key_index(&mut self.version_pool)
                .map_err(|e| format!("relation {name}: {e}"))?;
        }
        Ok(())
    }

    /// Test-only: the open heap file of relation `name`, for inspecting or
    /// tuning its implicit-key index.
    #[cfg(test)]
    pub(crate) fn heap_file_for_test(
        &mut self,
        name: &str,
    ) -> Result<&mut HeapFile<HeapDevice<P>>, StorageError> {
        Self::get_or_open_heap_file(
            &mut self.provider,
            &self.catalog,
            &mut self.heap_files,
            name,
        )
    }

    /// Lists the versions of `name` visible to `snapshot`, each with its
    /// internal address and current `xmax` (a deleter the snapshot does
    /// not honor).
    ///
    /// This is the transaction's visible state that the engine diffs a
    /// new relation value against in `store_relation`.
    pub(crate) fn visible_versions(
        &mut self,
        name: &str,
        snapshot: &TransactionSnapshot,
        pool: &TxnPool,
        committed_txns: &crate::mvcc::CommittedTxns,
    ) -> Result<Vec<VisibleVersion>, StorageError> {
        let heap_file = Self::get_or_open_heap_file(
            &mut self.provider,
            &self.catalog,
            &mut self.heap_files,
            name,
        )?;
        let mut versions = Vec::new();
        heap_file
            .for_each_visible_version(
                snapshot,
                pool,
                &mut self.version_pool,
                committed_txns,
                &mut |tuple_id, xmax, tuple| {
                    versions.push(VisibleVersion {
                        tuple_id,
                        xmax,
                        tuple,
                    })
                },
            )
            .map_err(Self::convert_heap_error)?;
        Ok(versions)
    }

    /// [`visible_versions`](Self::visible_versions), limited to the versions
    /// holding one of `tuples` (which must be distinct).
    ///
    /// Each tuple is found through the heap's implicit-key index. When that
    /// would cost more than one scan of the heap, the heap is scanned.
    pub(crate) fn visible_versions_of(
        &mut self,
        name: &str,
        tuples: &[&Tuple],
        snapshot: &TransactionSnapshot,
        pool: &TxnPool,
        committed_txns: &crate::mvcc::CommittedTxns,
    ) -> Result<Vec<VisibleVersion>, StorageError> {
        let heap_file = Self::get_or_open_heap_file(
            &mut self.provider,
            &self.catalog,
            &mut self.heap_files,
            name,
        )?;
        let mut versions = Vec::new();
        if heap_file.prefers_scan(tuples.len()) {
            let wanted: HashSet<&Tuple> = tuples.iter().copied().collect();
            heap_file
                .for_each_visible_version(
                    snapshot,
                    pool,
                    &mut self.version_pool,
                    committed_txns,
                    &mut |tuple_id, xmax, tuple| {
                        if wanted.contains(&tuple) {
                            versions.push(VisibleVersion {
                                tuple_id,
                                xmax,
                                tuple,
                            });
                        }
                    },
                )
                .map_err(Self::convert_heap_error)?;
            return Ok(versions);
        }
        for &tuple in tuples {
            let slots = heap_file
                .version_slots_of(tuple, &mut self.version_pool)
                .map_err(Self::convert_heap_error)?;
            for (tuple_id, version) in slots {
                if is_visible(&version, snapshot, pool, committed_txns) {
                    versions.push(VisibleVersion {
                        tuple_id,
                        xmax: version.xmax,
                        tuple: tuple.clone(),
                    });
                }
            }
        }
        Ok(versions)
    }

    /// Marks the version at `tuple_id` deleted by `txn_id` (sets `xmax`).
    ///
    /// Returns the previous `xmax` so a failed statement can restore it
    /// with [`restore_xmax`](Self::restore_xmax). One version record is
    /// claimed; exhaustion fails typed with nothing mutated.
    pub(crate) fn mark_deleted(
        &mut self,
        name: &str,
        tuple_id: TupleId,
        txn_id: TransactionId,
    ) -> Result<Option<TransactionId>, StorageError> {
        let heap_file = Self::get_or_open_heap_file(
            &mut self.provider,
            &self.catalog,
            &mut self.heap_files,
            name,
        )?;
        heap_file
            .mark_version_deleted(tuple_id, txn_id, &mut self.version_pool)
            .map_err(Self::convert_heap_error)
    }

    /// Sets the version's `xmax` back to `previous` (statement
    /// compensation). Claims no version record.
    pub(crate) fn restore_xmax(
        &mut self,
        name: &str,
        tuple_id: TupleId,
        previous: Option<TransactionId>,
    ) -> Result<(), StorageError> {
        let heap_file = Self::get_or_open_heap_file(
            &mut self.provider,
            &self.catalog,
            &mut self.heap_files,
            name,
        )?;
        heap_file
            .restore_version_xmax(tuple_id, previous, &mut self.version_pool)
            .map_err(Self::convert_heap_error)
    }

    /// Recovery redo pass (ADR 0011): makes every relation agree with the last
    /// committed change the log holds for each tuple. Changes of relations
    /// that no longer exist, or older than the relation, are skipped.
    ///
    /// Must only run while no transaction is live, and with every change in
    /// the log durable. Returns the number of versions written or marked.
    pub(crate) fn redo_committed_changes(
        &mut self,
        changes: Vec<crate::wal::CommittedChange>,
        committed: &crate::mvcc::CommittedTxns,
    ) -> Result<usize, StorageError> {
        let mut by_relation: BTreeMap<String, (HeadingCache, NetChanges)> = BTreeMap::new();
        for change in changes {
            let Ok(metadata) = self.catalog.get_relation(&change.relation_name) else {
                continue;
            };
            if change.lsn.value() < metadata.created_lsn {
                continue;
            }
            let (headings, net) = by_relation.entry(change.relation_name).or_default();
            let tuple = headings
                .decode(&change.tuple_data)
                .map_err(Self::convert_heap_error)?;
            net.push(tuple, change.present, change.txn_id);
        }
        let mut changed = 0;
        for (name, (_, net)) in &by_relation {
            let heap_file = Self::get_or_open_heap_file(
                &mut self.provider,
                &self.catalog,
                &mut self.heap_files,
                name,
            )?;
            changed += heap_file
                .redo(net, committed, &mut self.version_pool)
                .map_err(Self::convert_heap_error)?;
        }
        Ok(changed)
    }

    /// Whether relation `name` holds so many changed pages in memory that a
    /// change to `pages` more should be preceded by
    /// [`write_back`](Self::write_back).
    pub(crate) fn is_write_back_due(&self, name: &str, pages: usize) -> bool {
        self.heap_files.get(name).is_some_and(|heap| {
            let dirty = heap.dirty_pages();
            dirty > 0 && dirty + pages > self.write_back_threshold
        })
    }

    /// Hands relation `name`'s changed pages to its device. The caller must
    /// have made the log durable (WAL before data).
    pub(crate) fn write_back(&mut self, name: &str) -> Result<(), StorageError> {
        match self.heap_files.get_mut(name) {
            Some(heap) => heap.write_back().map_err(Self::convert_heap_error),
            None => Ok(()),
        }
    }

    /// Lowers the number of changed pages a heap keeps in memory (tests:
    /// makes pages of live transactions reach the device all the time).
    #[cfg(any(test, feature = "sim"))]
    pub(crate) fn set_write_back_threshold(&mut self, pages: usize) {
        self.write_back_threshold = pages.clamp(1, DEFAULT_SPILL_THRESHOLD);
    }

    /// Whether some heap may have lost pages to a failed flush.
    pub(crate) fn has_lost_writes(&self) -> bool {
        self.heap_files.values().any(HeapFile::has_lost_writes)
    }

    /// [`has_lost_writes`](Self::has_lost_writes) for the heap of relation
    /// `name` alone: every read of it fails then.
    pub(crate) fn heap_has_lost_writes(&self, name: &str) -> bool {
        self.heap_files
            .get(name)
            .is_some_and(HeapFile::has_lost_writes)
    }

    /// Recovery undo pass over every relation: physically removes versions
    /// created by non-committed transactions and clears deletion marks
    /// left by non-committed transactions. Modified heaps are synced.
    ///
    /// Must only run while no transaction is live (at engine open): every
    /// id outside `committed` is treated as aborted.
    ///
    /// Returns the number of version slots changed.
    pub(crate) fn undo_uncommitted_versions(
        &mut self,
        committed: &crate::mvcc::CommittedTxns,
    ) -> Result<usize, StorageError> {
        let mut changed = 0;
        for name in self.catalog.list_relations() {
            let heap_file = Self::get_or_open_heap_file(
                &mut self.provider,
                &self.catalog,
                &mut self.heap_files,
                &name,
            )?;
            changed += heap_file
                .undo_uncommitted_versions(committed, &mut self.version_pool)
                .map_err(Self::convert_heap_error)?;
        }
        Ok(changed)
    }

    /// Flush all heap files to disk.
    pub fn flush_heap_files(&mut self) -> Result<(), StorageError> {
        for heap_file in self.heap_files.values_mut() {
            heap_file
                .sync()
                .map_err(|e| StorageError::Other(format!("Heap sync error: {}", e)))?;
        }
        Ok(())
    }

    /// Garbage collect old versions.
    ///
    /// A version is reclaimed when no past, present, or future snapshot can
    /// observe it: either its deleter's commit settled before `gc_lsn`
    /// (resolved through `txn_pool`), or its creator can never commit
    /// (neither committed nor live — e.g. an aborted transaction's
    /// inserts). See [`TxnPool::committed_before`] and [`TxnPool::is_live`].
    pub fn garbage_collect_versions(
        &mut self,
        gc_lsn: crate::wal::Lsn,
        committed_txns: &crate::mvcc::CommittedTxns,
        txn_pool: &TxnPool,
    ) -> Result<(), StorageError> {
        let version_pool = &mut self.version_pool;
        for heap_file in self.heap_files.values_mut() {
            heap_file
                .gc_remove_dead_versions(gc_lsn, committed_txns, txn_pool, version_pool)
                // Keep MVCC exhaustion typed (never downgraded to `Other`):
                // callers can match on it and retry after commit/abort.
                .map_err(Self::convert_heap_error)?;
        }
        Ok(())
    }

    /// [`garbage_collect_versions`](Self::garbage_collect_versions) over
    /// every relation in the catalog, opening heaps that are not open yet.
    ///
    /// A quiescent checkpoint needs every heap collected before it raises
    /// the committed watermark (ADR 0003): a heap that was never opened in
    /// this session can still hold an aborted transaction's versions.
    pub(crate) fn garbage_collect_every_relation(
        &mut self,
        gc_lsn: crate::wal::Lsn,
        committed_txns: &crate::mvcc::CommittedTxns,
        txn_pool: &TxnPool,
    ) -> Result<(), StorageError> {
        for name in self.catalog.list_relations() {
            let heap_file = Self::get_or_open_heap_file(
                &mut self.provider,
                &self.catalog,
                &mut self.heap_files,
                &name,
            )?;
            heap_file
                .gc_remove_dead_versions(gc_lsn, committed_txns, txn_pool, &mut self.version_pool)
                .map_err(Self::convert_heap_error)?;
        }
        Ok(())
    }

    /// Recycles all version-pool records claimed by `txn_id`.
    ///
    /// Called when a transaction commits or aborts: its versions are then
    /// committed (visible per MVCC rules) or dead (reclaimed by GC), so the
    /// pool records can back new writes. Infallible.
    pub fn release_versions_for_txn(&mut self, txn_id: TransactionId) {
        self.version_pool.release_for_txn(txn_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use relvar_core::tuple;
    use relvar_core::types::{ScalarType, TupleType};
    use tempfile::TempDir;

    fn test_rel_type() -> RelationType {
        RelationType::new(
            TupleType::new()
                .with_attribute("id", ScalarType::Int)
                .with_attribute("name", ScalarType::String),
        )
    }

    fn dummy_snapshot() -> (crate::mvcc::TxnPool, TransactionSnapshot) {
        let mut pool = crate::mvcc::TxnPool::new(4);
        let snapshot = pool
            .begin(
                TransactionId::new(1),
                crate::wal::Lsn::new(0),
                TransactionId::new(u64::MAX),
            )
            .unwrap();
        (pool, snapshot)
    }

    fn committed_set() -> crate::mvcc::CommittedTxns {
        let mut s = crate::mvcc::CommittedTxns::new();
        s.insert(TransactionId::new(1));
        s
    }

    #[test]
    fn test_create_and_load() {
        let temp_dir = TempDir::new().unwrap();
        let mut manager =
            StorageManager::new(crate::provider::DirectoryProvider::open(temp_dir.path()).unwrap())
                .unwrap();

        manager.create_relation("TEST", test_rel_type()).unwrap();

        let txn_id = TransactionId::new(1);
        manager
            .insert_tuple("TEST", tuple! { id: 1i64, name: "Alice" }, txn_id)
            .unwrap();

        let (pool, snapshot) = dummy_snapshot();
        let relation = manager
            .scan_relation("TEST", &snapshot, &pool, &committed_set())
            .unwrap();
        assert_eq!(relation.cardinality(), 1);
    }

    #[test]
    fn test_drop_relation() {
        let temp_dir = TempDir::new().unwrap();
        let mut manager =
            StorageManager::new(crate::provider::DirectoryProvider::open(temp_dir.path()).unwrap())
                .unwrap();

        manager.create_relation("TEST", test_rel_type()).unwrap();
        assert!(manager.relation_exists("TEST"));

        manager.drop_relation("TEST").unwrap();
        assert!(!manager.relation_exists("TEST"));

        assert!(manager.drop_relation("TEST").is_err());
    }

    #[test]
    fn test_path_traversal_protection() {
        let temp_dir = TempDir::new().unwrap();
        let mut manager =
            StorageManager::new(crate::provider::DirectoryProvider::open(temp_dir.path()).unwrap())
                .unwrap();

        assert!(manager.create_relation("../evil", test_rel_type()).is_err());
        assert!(manager.create_relation("foo/bar", test_rel_type()).is_err());
        assert!(manager.create_relation("VALID", test_rel_type()).is_ok());
    }
}
