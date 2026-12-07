//! WAL error types.

use alloc::string::String;
use thiserror::Error;

/// Errors that can occur during WAL operations.
#[derive(Debug, Error)]
pub enum WalError {
    /// I/O error during WAL operations.
    #[cfg(feature = "std")]
    #[error("WAL I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// Error from a non-file log device.
    #[error("WAL device error: {0}")]
    Device(String),

    /// The log is larger than the manager will read into memory.
    #[error("WAL file too large: {0} bytes (max {1})")]
    TooLarge(u64, u64),

    /// Record serialization error.
    #[error("WAL record error: {0}")]
    Record(#[from] super::WalRecordError),

    /// WAL is corrupted and cannot be read.
    #[error("WAL corrupted at LSN {0}: {1}")]
    Corrupted(super::Lsn, String),

    /// Attempted to read beyond end of WAL.
    #[error("End of WAL reached")]
    EndOfLog,

    /// Buffer is full and needs to be flushed.
    #[error("WAL buffer full ({0} bytes)")]
    BufferFull(usize),

    /// General WAL error.
    #[error("WAL error: {0}")]
    Other(String),
}

impl From<relvar_storage_core::log_device::MemLogError> for WalError {
    fn from(error: relvar_storage_core::log_device::MemLogError) -> Self {
        Self::Device(alloc::format!("{error:?}"))
    }
}
