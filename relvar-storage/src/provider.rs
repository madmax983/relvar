//! Where the engine's block devices come from.
//!
//! A database is a set of named block devices: the write-ahead log
//! (`wal.log`), the catalog (`catalog.db`) and, per relvar, a heap
//! (`<name>.heap`) and its page journal (`<name>.heap.journal`, ADR 0008). A [`DeviceProvider`] opens, creates and removes them by
//! name, so the engine runs on anything that can store pages:
//!
//! - [`DirectoryProvider`] (std): one file per device in a directory, which
//!   it locks for the engine's lifetime.
//! - [`MemProvider`]: devices in memory. Clones share the same devices, so
//!   dropping an engine and opening another on a clone is a reopen.
//! - A board's own provider: partitions or ranges of a flash part.
//!
//! See `docs/adr/0002-wal-on-block-device.md`.

use alloc::collections::BTreeMap;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use relvar_core::storage_engine::StorageError;
use relvar_storage_core::device::{BlockDevice, MemBlockDevice};
use relvar_storage_core::page::{PAGE_SIZE, PageId};
use spin::Mutex;

/// Device name of the write-ahead log.
pub const WAL_DEVICE: &str = "wal.log";

/// Device name of the catalog.
pub const CATALOG_DEVICE: &str = "catalog.db";

/// Device name of a relvar's heap.
#[must_use]
pub fn heap_device(relvar: &str) -> String {
    alloc::format!("{relvar}.heap")
}

/// Device name of the page journal of the heap device `heap` (ADR 0008):
/// before-images that repair the heap's pages if a crash tears them.
#[must_use]
pub fn heap_journal_device(heap: &str) -> String {
    alloc::format!("{heap}.journal")
}

/// Opens, creates and removes a database's block devices by name.
///
/// `Send + Sync` because the engine is: a `StorageEngine` may be shared
/// across threads.
pub trait DeviceProvider: Send + Sync {
    /// The block devices this provider hands out.
    type Device: BlockDevice + Send + Sync;

    /// Opens the device `name`, creating an empty one if it does not exist.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Other`] if the device cannot be opened.
    fn open_device(&mut self, name: &str) -> Result<Self::Device, StorageError>;

    /// Creates the device `name` empty, replacing any device of that name.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Other`] if the device cannot be created.
    fn create_device(&mut self, name: &str) -> Result<Self::Device, StorageError>;

    /// Whether a device called `name` exists.
    fn device_exists(&self, name: &str) -> bool;

    /// Removes the device `name`. Removing a device that does not exist
    /// succeeds.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Other`] if the device cannot be removed.
    fn remove_device(&mut self, name: &str) -> Result<(), StorageError>;
}

/// A memory device that clones share (see [`MemProvider`]).
#[derive(Clone, Default)]
pub struct SharedMemDevice(Arc<Mutex<MemBlockDevice>>);

impl BlockDevice for SharedMemDevice {
    type Error = core::convert::Infallible;

    fn read_page(&mut self, page_id: PageId, buf: &mut [u8; PAGE_SIZE]) -> Result<(), Self::Error> {
        self.0.lock().read_page(page_id, buf)
    }

    fn write_page(&mut self, page_id: PageId, buf: &[u8; PAGE_SIZE]) -> Result<(), Self::Error> {
        self.0.lock().write_page(page_id, buf)
    }

    fn flush(&mut self) -> Result<(), Self::Error> {
        self.0.lock().flush()
    }

    fn page_count(&self) -> PageId {
        self.0.lock().page_count()
    }

    fn truncate(&mut self, page_count: PageId) -> Result<(), Self::Error> {
        self.0.lock().truncate(page_count)
    }
}

/// Devices kept in memory: for tests, and for boards that run the engine
/// out of RAM.
///
/// Clones share the same devices, so a database outlives the engine that
/// wrote it: open a new engine on a clone to reopen it. There is no
/// directory lock: do not open two engines on one provider at once.
#[derive(Clone, Default)]
pub struct MemProvider {
    devices: Arc<Mutex<BTreeMap<String, SharedMemDevice>>>,
}

impl MemProvider {
    /// An empty provider: a new, empty database.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl DeviceProvider for MemProvider {
    type Device = SharedMemDevice;

    fn open_device(&mut self, name: &str) -> Result<Self::Device, StorageError> {
        Ok(self
            .devices
            .lock()
            .entry(name.to_string())
            .or_default()
            .clone())
    }

    fn create_device(&mut self, name: &str) -> Result<Self::Device, StorageError> {
        let device = SharedMemDevice::default();
        self.devices.lock().insert(name.to_string(), device.clone());
        Ok(device)
    }

    fn device_exists(&self, name: &str) -> bool {
        self.devices.lock().contains_key(name)
    }

    fn remove_device(&mut self, name: &str) -> Result<(), StorageError> {
        self.devices.lock().remove(name);
        Ok(())
    }
}

#[cfg(feature = "std")]
pub use directory::DirectoryProvider;

#[cfg(feature = "std")]
mod directory {
    use super::DeviceProvider;
    use crate::device::FileBlockDevice;
    use crate::persistent_engine::lock::DirectoryLock;
    use relvar_core::storage_engine::StorageError;
    use std::path::{Path, PathBuf};

    /// One file per device in a database directory (std).
    ///
    /// The provider owns the directory exclusively: it holds an OS file
    /// lock on `<dir>/LOCK` until it is dropped, so a second engine (in
    /// this or another process) cannot open the same directory.
    #[derive(Debug)]
    pub struct DirectoryProvider {
        path: PathBuf,
        _lock: DirectoryLock,
    }

    impl DirectoryProvider {
        /// Opens the database directory `path`, creating it if needed, and
        /// locks it.
        ///
        /// # Errors
        ///
        /// Returns [`StorageError::Other`] if the directory cannot be
        /// created, or another engine holds its lock.
        pub fn open<P: AsRef<Path>>(path: P) -> Result<Self, StorageError> {
            let path = path.as_ref().to_path_buf();
            std::fs::create_dir_all(&path)
                .map_err(|e| StorageError::Other(format!("Failed to create directory: {e}")))?;
            let lock = DirectoryLock::acquire(&path)?;
            Ok(Self { path, _lock: lock })
        }

        /// The database directory.
        #[must_use]
        pub fn path(&self) -> &Path {
            &self.path
        }

        fn device_error(&self, name: &str, error: &std::io::Error) -> StorageError {
            StorageError::Other(format!(
                "device {}: {error}",
                self.path.join(name).display()
            ))
        }
    }

    impl DeviceProvider for DirectoryProvider {
        type Device = FileBlockDevice;

        fn open_device(&mut self, name: &str) -> Result<Self::Device, StorageError> {
            FileBlockDevice::open(self.path.join(name)).map_err(|e| self.device_error(name, &e))
        }

        fn create_device(&mut self, name: &str) -> Result<Self::Device, StorageError> {
            FileBlockDevice::create(self.path.join(name)).map_err(|e| self.device_error(name, &e))
        }

        fn device_exists(&self, name: &str) -> bool {
            self.path.join(name).exists()
        }

        fn remove_device(&mut self, name: &str) -> Result<(), StorageError> {
            match std::fs::remove_file(self.path.join(name)) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(self.device_error(name, &e)),
            }
        }
    }
}

/// The provider [`PersistentEngine`](crate::PersistentEngine) uses by
/// default: a locked directory with `std`, memory without.
#[cfg(feature = "std")]
pub type DefaultProvider = DirectoryProvider;

/// The provider [`PersistentEngine`](crate::PersistentEngine) uses by
/// default: a locked directory with `std`, memory without.
#[cfg(not(feature = "std"))]
pub type DefaultProvider = MemProvider;

#[cfg(test)]
mod tests;
