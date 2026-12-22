//! System catalog for database metadata management.
//!
//! The catalog stores metadata about all relations in the database, including
//! their names, types (headings), and storage locations. It serves as the
//! single source of truth for database schema information.
//!
//! # Metadata Storage
//!
//! For each relation, the catalog stores:
//! - **Name** - The unique identifier for the relation
//! - **RelationType** - The heading (attribute names and types)
//! - **Heap file** - The name of the relation's heap file, relative to the
//!   database (the engine maps it to a block device: a file on a host)
//!
//! It also stores the database's constraints as a [`ConstraintCatalog`]: a
//! database contains its constraints (TTM RM Prescription 16). On disk the
//! per-relvar constraints (keys, foreign keys, CHECK and type constraints)
//! are the `constraints` field and the database-wide ones (declarative
//! assertions) the `database_constraints` field. Each field is optional:
//! catalogs written before constraints were persisted have neither, and
//! those written before database-wide constraints were persisted have no
//! `database_constraints`; both load, with the missing constraints empty.
//!
//! # Persistence
//!
//! The catalog is a JSON document ([`Catalog::to_json`]). It is saved as
//! one blob on its own [`BlockDevice`], replaced atomically
//! ([`relvar_storage_core::blob`]): a crash during a save leaves the old
//! catalog or the new one. On a host that device is the `catalog.db` file
//! ([`Catalog::load`] and [`Catalog::save`]).
//!
//! # Example
//!
//! ```no_run
//! use relvar_storage::storage::Catalog;
//! use relvar_core::types::{RelationType, TupleType, ScalarType};
//!
//! let mut catalog = Catalog::new();
//!
//! // Define relation type
//! let heading = TupleType::new()
//!     .with_attribute("id".to_string(), ScalarType::Int)
//!     .with_attribute("name".to_string(), ScalarType::String);
//! let rel_type = RelationType::new(heading);
//!
//! // Register relation in catalog
//! catalog.create_relation(
//!     "employees".to_string(),
//!     rel_type.clone(),
//!     "employees.heap".to_string(),
//! ).unwrap();
//!
//! // Look up relation metadata
//! let metadata = catalog.get_relation("employees").unwrap();
//! assert_eq!(metadata.relation_type, rel_type);
//! ```

use alloc::collections::BTreeMap;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use relvar_core::constraints::{ConstraintCatalog, DatabaseConstraints, RelvarConstraints};
use relvar_core::types::RelationType;
use relvar_storage_core::blob::{BlobError, read_blob, write_blob};
use relvar_storage_core::device::BlockDevice;
use serde::{Deserialize, Serialize};
#[cfg(feature = "std")]
use std::path::Path;
use thiserror::Error;

/// Errors that can occur during catalog operations.
#[derive(Debug, Error)]
pub enum CatalogError {
    /// An I/O error occurred while reading or writing the catalog file.
    #[cfg(feature = "std")]
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    /// The catalog's block device failed.
    #[error("Device error: {0}")]
    Device(String),

    /// The stored catalog is damaged: no valid superblock, or the JSON does
    /// not match its CRC.
    #[error("Catalog is corrupted: {0}")]
    Corrupted(String),

    /// Serialization or deserialization of the catalog failed.
    #[error("Serialization error: {0}")]
    Serialization(String),

    /// The requested relation was not found in the catalog.
    #[error("Relation '{0}' not found")]
    RelationNotFound(String),

    /// A relation with this name already exists.
    #[error("Relation '{0}' already exists")]
    RelationExists(String),

    /// The stored constraints name a relation the catalog does not contain.
    #[error("Stored constraints refer to unknown relation '{0}'")]
    ConstraintOnUnknownRelation(String),

    /// The relation cannot be dropped: a stored foreign key of another
    /// relation references it.
    #[error("Relation '{relation}' is referenced by a foreign key of '{referencing}'")]
    RelationReferenced {
        /// The relation being dropped.
        relation: String,
        /// The relation whose foreign key references it.
        referencing: String,
    },

    /// The relation cannot be dropped: a stored database assertion refers
    /// to it.
    #[error("Relation '{relation}' is referenced by database assertion '{assertion}'")]
    RelationReferencedByAssertion {
        /// The relation being dropped.
        relation: String,
        /// The assertion that refers to it.
        assertion: String,
    },
}

/// A device's error is kept as its `Debug` rendering (`BlockDevice::Error`
/// is only bounded by `Debug`), so any device works, including a board's
/// own driver.
impl<E: core::fmt::Debug> From<BlobError<E>> for CatalogError {
    fn from(error: BlobError<E>) -> Self {
        match error {
            BlobError::Device(error) => Self::Device(alloc::format!("{error:?}")),
            BlobError::Corrupted(why) => Self::Corrupted(why.to_string()),
            BlobError::TooLarge { .. } => Self::Serialization("Catalog file too large".to_string()),
        }
    }
}

/// Largest catalog a load accepts (10 MB).
const MAX_CATALOG_SIZE: u64 = 10 * 1024 * 1024;

/// Metadata for a stored relation (relvar).
///
/// Contains all the information needed to locate and interpret a relation's
/// data on disk.
///
/// # Fields
///
/// - `relation_type` - The type (heading) defining attribute names and types
/// - `heap_file` - Name of the heap file containing the relation's tuples
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelationMetadata {
    /// The relation's type (heading).
    pub relation_type: RelationType,
    /// Name of the heap file storing the relation's data, relative to the
    /// database. The engine maps it to a block device (a file in the
    /// database directory on a host), so the database can move.
    pub heap_file: String,
    /// The log position at which the relation was created. Log records for
    /// its name before this belong to a dropped relation of the same name,
    /// so recovery does not redo them (ADR 0011).
    #[serde(default)]
    pub(crate) created_lsn: u64,
}

/// The system catalog storing metadata for all relations in the database.
///
/// The catalog is the central registry for relation metadata. It maintains
/// a mapping from relation names to their metadata (type and storage location).
///
/// # Persistence
///
/// The catalog is saved as JSON on a block device and loaded from it across
/// database restarts (see the module docs).
///
/// # Examples
///
/// ```no_run
/// use relvar_storage::storage::Catalog;
/// use relvar_core::types::{RelationType, TupleType, ScalarType};
///
/// // Create and populate catalog
/// let mut catalog = Catalog::new();
///
/// let emp_type = RelationType::new(
///     TupleType::new()
///         .with_attribute("id".to_string(), ScalarType::Int)
///         .with_attribute("name".to_string(), ScalarType::String)
/// );
///
/// catalog.create_relation(
///     "employees".to_string(),
///     emp_type,
///     "employees.heap".to_string(),
/// ).unwrap();
///
/// // Save to disk
/// catalog.save("catalog.db").unwrap();
///
/// // Later: load from disk
/// let loaded = Catalog::load("catalog.db").unwrap();
/// assert!(loaded.relation_exists("employees"));
/// ```
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(from = "CatalogFile", into = "CatalogFile")]
pub struct Catalog {
    /// Map from relation name to metadata.
    relations: BTreeMap<String, RelationMetadata>,
    /// Constraints of the database.
    constraints: ConstraintCatalog,
}

/// The on-disk shape of a [`Catalog`].
///
/// The per-relvar constraints keep the field name and shape they have had
/// since constraints were first persisted, so older catalogs load and older
/// versions still read the per-relvar constraints of a newer catalog. The
/// database-wide constraints live in a field of their own.
#[derive(Serialize, Deserialize)]
struct CatalogFile {
    relations: BTreeMap<String, RelationMetadata>,
    /// Per-relvar constraints (absent in catalogs written before
    /// constraints were persisted).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    constraints: BTreeMap<String, RelvarConstraints>,
    /// Database-wide constraints (absent in catalogs written before they
    /// were persisted).
    #[serde(default, skip_serializing_if = "DatabaseConstraints::is_empty")]
    database_constraints: DatabaseConstraints,
}

impl From<CatalogFile> for Catalog {
    fn from(file: CatalogFile) -> Self {
        Self {
            relations: file.relations,
            constraints: ConstraintCatalog::from_parts(file.constraints, file.database_constraints),
        }
    }
}

impl From<Catalog> for CatalogFile {
    fn from(catalog: Catalog) -> Self {
        let relvars = catalog
            .constraints
            .iter()
            .filter(|(_, constraints)| !constraints.is_empty())
            .map(|(name, constraints)| (name.to_string(), constraints.clone()))
            .collect();
        Self {
            relations: catalog.relations,
            constraints: relvars,
            database_constraints: catalog.constraints.database().clone(),
        }
    }
}

impl Catalog {
    /// Creates a new empty catalog.
    ///
    /// # Examples
    ///
    /// ```
    /// use relvar_storage::storage::Catalog;
    ///
    /// let catalog = Catalog::new();
    /// assert_eq!(catalog.relation_count(), 0);
    /// ```
    pub fn new() -> Self {
        Self {
            relations: BTreeMap::new(),
            constraints: ConstraintCatalog::new(),
        }
    }

    /// Parses a catalog from its JSON form.
    ///
    /// Empty input is an empty catalog.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::Serialization`] if the JSON is invalid.
    /// Returns [`CatalogError::ConstraintOnUnknownRelation`] if a stored
    /// constraint names a relation the catalog does not contain.
    pub fn from_json(bytes: &[u8]) -> Result<Self, CatalogError> {
        if bytes.is_empty() {
            return Ok(Self::new());
        }
        let catalog: Self = serde_json::from_slice(bytes)
            .map_err(|e| CatalogError::Serialization(e.to_string()))?;

        // Constraints must not outlive (or predate) their relations.
        if let Some(unknown) = catalog
            .constraints
            .mentioned_relvars()
            .find(|name| !catalog.relations.contains_key(*name))
        {
            return Err(CatalogError::ConstraintOnUnknownRelation(
                unknown.to_string(),
            ));
        }

        Ok(catalog)
    }

    /// The catalog's JSON form (pretty-printed, so a dump of the device is
    /// readable).
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::Serialization`] if serialization fails.
    pub fn to_json(&self) -> Result<Vec<u8>, CatalogError> {
        serde_json::to_vec_pretty(self).map_err(|e| CatalogError::Serialization(e.to_string()))
    }

    /// Loads the catalog saved on `device`.
    ///
    /// A device that never held a catalog (blank, or a first save that tore
    /// before it was durable) gives an empty catalog.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::Device`] if the device fails, [`CatalogError::Corrupted`]
    /// if the stored catalog is damaged, and otherwise what
    /// [`from_json`](Self::from_json) returns.
    pub fn load_from<D: BlockDevice>(device: &mut D) -> Result<Self, CatalogError> {
        Self::load_from_with_limit(device, MAX_CATALOG_SIZE)
    }

    fn load_from_with_limit<D: BlockDevice>(
        device: &mut D,
        limit: u64,
    ) -> Result<Self, CatalogError> {
        match read_blob(device, limit)? {
            Some(bytes) => Self::from_json(&bytes),
            None => Ok(Self::new()),
        }
    }

    /// Saves the catalog to `device`, durably and atomically.
    ///
    /// # Durability
    ///
    /// The JSON is written to pages the current catalog does not use and
    /// synced, then a new superblock pointing at it is written and synced
    /// ([`relvar_storage_core::blob`]). A crash at any point leaves either
    /// the previous catalog or the new one.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::Device`] if a write or sync fails (the previous
    /// catalog is then kept), and [`CatalogError::Serialization`] if
    /// serialization fails.
    pub fn save_to<D: BlockDevice>(&self, device: &mut D) -> Result<(), CatalogError> {
        let json = self.to_json()?;
        write_blob(device, &json)?;
        Ok(())
    }

    /// Loads the catalog from the file at `path` (a block device file, see
    /// [`save`](Self::save)).
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::Io`] if the file does not exist or cannot be
    /// read, and otherwise what [`load_from`](Self::load_from) returns.
    ///
    /// # Examples
    /// ```
    /// use relvar_storage::storage::Catalog;
    /// use tempfile::tempdir;
    /// let dir = tempdir().unwrap();
    /// let path = dir.path().join("catalog.db");
    /// let catalog = Catalog::new();
    /// catalog.save(&path).unwrap();
    /// let loaded = Catalog::load(&path).unwrap();
    /// assert_eq!(loaded.relation_count(), 0);
    /// ```
    #[cfg(feature = "std")]
    pub fn load<P: AsRef<Path>>(path: P) -> Result<Self, CatalogError> {
        // `FileBlockDevice::open` creates a missing file; a catalog that is
        // not there must not silently become an empty one.
        std::fs::metadata(path.as_ref())?;
        Self::load_from(&mut crate::device::FileBlockDevice::open(path)?)
    }

    /// Saves the catalog to the file at `path`, creating it if needed (see
    /// [`save_to`](Self::save_to)).
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::Io`] if the file cannot be written.
    /// Returns [`CatalogError::Serialization`] if serialization fails.
    ///
    /// # Examples
    /// ```
    /// use relvar_storage::storage::Catalog;
    /// use tempfile::tempdir;
    /// let dir = tempdir().unwrap();
    /// let path = dir.path().join("catalog.db");
    /// let catalog = Catalog::new();
    /// catalog.save(&path).unwrap();
    /// assert!(path.exists());
    /// ```
    #[cfg(feature = "std")]
    pub fn save<P: AsRef<Path>>(&self, path: P) -> Result<(), CatalogError> {
        self.save_to(&mut crate::device::FileBlockDevice::open(path)?)
    }

    /// The database's stored declarative constraints.
    ///
    /// # Examples
    /// ```
    /// use relvar_storage::storage::Catalog;
    /// let catalog = Catalog::new();
    /// assert!(catalog.constraints().is_empty());
    /// ```
    pub fn constraints(&self) -> &ConstraintCatalog {
        &self.constraints
    }

    /// Replaces the database's stored declarative constraints.
    ///
    /// This only changes the in-memory catalog; call [`save`](Self::save)
    /// to persist it.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::ConstraintOnUnknownRelation`] (and leaves the
    /// catalog unchanged) if a constraint names a relation the catalog does
    /// not contain.
    pub fn set_constraints(&mut self, constraints: ConstraintCatalog) -> Result<(), CatalogError> {
        if let Some(unknown) = constraints
            .mentioned_relvars()
            .find(|name| !self.relations.contains_key(*name))
        {
            return Err(CatalogError::ConstraintOnUnknownRelation(
                unknown.to_string(),
            ));
        }
        self.constraints = constraints;
        Ok(())
    }

    /// Registers a new relation in the catalog.
    ///
    /// # Arguments
    ///
    /// * `name` - Unique name for the relation
    /// * `relation_type` - The relation's type (heading)
    /// * `heap_file` - Name of the heap file that will hold the relation's
    ///   data, relative to the database
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::RelationExists`] if a relation with this
    /// name already exists.
    pub fn create_relation(
        &mut self,
        name: String,
        relation_type: RelationType,
        heap_file: String,
    ) -> Result<(), CatalogError> {
        self.create_relation_at(name, relation_type, heap_file, 0)
    }

    /// [`create_relation`](Self::create_relation), recording the log
    /// position the relation is created at.
    pub(crate) fn create_relation_at(
        &mut self,
        name: String,
        relation_type: RelationType,
        heap_file: String,
        created_lsn: u64,
    ) -> Result<(), CatalogError> {
        if self.relations.contains_key(&name) {
            return Err(CatalogError::RelationExists(name));
        }

        let metadata = RelationMetadata {
            relation_type,
            heap_file,
            created_lsn,
        };

        self.relations.insert(name, metadata);
        Ok(())
    }

    /// Retrieves metadata for a relation by name.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::RelationNotFound`] if no relation with
    /// this name exists.
    ///
    /// # Examples
    /// ```
    /// use relvar_storage::storage::Catalog;
    /// use relvar_core::types::{RelationType, TupleType};
    /// let mut catalog = Catalog::new();
    /// let rel_type = RelationType::new(TupleType::new());
    /// catalog.create_relation("my_table".to_string(), rel_type, "my_table.heap".to_string()).unwrap();
    /// let meta = catalog.get_relation("my_table").unwrap();
    /// assert_eq!(meta.heap_file, "my_table.heap");
    /// ```
    pub fn get_relation(&self, name: &str) -> Result<&RelationMetadata, CatalogError> {
        self.relations
            .get(name)
            .ok_or_else(|| CatalogError::RelationNotFound(name.to_string()))
    }

    /// Checks if a relation with the given name exists.
    ///
    /// # Examples
    /// ```
    /// use relvar_storage::storage::Catalog;
    /// let catalog = Catalog::new();
    /// assert!(!catalog.relation_exists("my_table"));
    /// ```
    pub fn relation_exists(&self, name: &str) -> bool {
        self.relations.contains_key(name)
    }

    /// Removes a relation from the catalog.
    ///
    /// This only removes the catalog entry; it does not delete the data file.
    /// The constraints declared on the relation are removed with it, so the
    /// next [`save_to`](Self::save_to) cannot record constraints for a relation
    /// that no longer exists.
    ///
    /// # Returns
    ///
    /// The removed relation's metadata, so the caller can clean up the
    /// data file if desired.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::RelationNotFound`] if no relation with
    /// this name exists, [`CatalogError::RelationReferenced`] if a
    /// stored foreign key of another relation references it, or
    /// [`CatalogError::RelationReferencedByAssertion`] if a stored database
    /// assertion refers to it.
    pub fn drop_relation(&mut self, name: &str) -> Result<RelationMetadata, CatalogError> {
        if let Some((_, assertion)) = self
            .constraints
            .database()
            .referenced_relvars()
            .find(|(relvar, _)| *relvar == name)
        {
            return Err(CatalogError::RelationReferencedByAssertion {
                relation: name.to_string(),
                assertion: assertion.to_string(),
            });
        }
        if let Some((referencing, _)) = self.constraints.iter().find(|(referencing, c)| {
            *referencing != name
                && c.foreign_keys.as_ref().is_some_and(|fks| {
                    fks.foreign_keys()
                        .iter()
                        .any(|fk| fk.referenced_relation_name() == name)
                })
        }) {
            return Err(CatalogError::RelationReferenced {
                relation: name.to_string(),
                referencing: referencing.to_string(),
            });
        }
        let metadata = self
            .relations
            .remove(name)
            .ok_or_else(|| CatalogError::RelationNotFound(name.to_string()))?;
        self.constraints.remove_relvar(name);
        Ok(metadata)
    }

    /// Retrieves a list of all relation names currently tracked by the catalog.
    ///
    /// The order of names is not guaranteed (hash map iteration order).
    pub fn list_relations(&self) -> Vec<String> {
        self.relations.keys().cloned().collect()
    }

    /// Counts the total number of relations currently registered in the database catalog.
    ///
    /// Useful for database statistics and ensuring schemas have been initialized
    /// correctly during startup or migration scripts.
    ///
    /// # Examples
    ///
    /// ```
    /// use relvar_storage::storage::Catalog;
    ///
    /// let catalog = Catalog::new();
    /// assert_eq!(catalog.relation_count(), 0);
    /// ```
    pub fn relation_count(&self) -> usize {
        self.relations.len()
    }
}

impl Default for Catalog {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests;
