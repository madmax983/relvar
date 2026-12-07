//! The `LogDevice` hardware abstraction for append-only logs.
//!
//! The write-ahead log is a byte stream that only grows at its end, is read
//! back from the start during recovery, and is cut back to its last valid
//! frame after a torn write. That shape does not fit [`BlockDevice`]'s fixed
//! pages, so it gets its own seam (see `docs/adr/0002-wal-log-device.md`).
//!
//! * On a **host**, `relvar-storage` implements `LogDevice` over the WAL file,
//!   so the on-disk WAL format is unchanged.
//! * On an **embedded** target, the board support implements it over a
//!   dedicated flash partition (a log region with an erase-on-truncate
//!   policy).
//!
//! [`MemLogDevice`] keeps the log in RAM, for tests and bring-up.
//!
//! [`BlockDevice`]: crate::device::BlockDevice

use alloc::vec::Vec;

/// An append-only byte log.
///
/// Contract, which every implementation must keep:
///
/// - [`len`](Self::len) is the number of bytes in the log.
/// - [`append`](Self::append) adds bytes at the end. They are readable at
///   once, but may not survive a crash until [`sync`](Self::sync) returns.
/// - [`read_at`](Self::read_at) fills `buf` from `offset`. Reading past
///   [`len`](Self::len) is an error, never zero-fill.
/// - [`truncate`](Self::truncate) cuts the log to `len` bytes. It never
///   grows the log.
/// - After [`sync`](Self::sync) returns, everything appended and every
///   truncation before it is durable.
pub trait LogDevice {
    /// Error reported by the underlying storage.
    type Error: core::fmt::Debug;

    /// Returns the length of the log in bytes.
    ///
    /// # Errors
    /// Returns the device's error if the length cannot be read.
    fn len(&mut self) -> Result<u64, Self::Error>;

    /// Returns `true` when the log holds no bytes.
    ///
    /// # Errors
    /// Returns the device's error if the length cannot be read.
    fn is_empty(&mut self) -> Result<bool, Self::Error> {
        Ok(self.len()? == 0)
    }

    /// Fills `buf` with the bytes starting at `offset`.
    ///
    /// # Errors
    /// Returns the device's error if the range runs past the end of the log
    /// or the read fails.
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), Self::Error>;

    /// Appends `data` to the end of the log.
    ///
    /// # Errors
    /// Returns the device's error if the write fails.
    fn append(&mut self, data: &[u8]) -> Result<(), Self::Error>;

    /// Cuts the log to `len` bytes. A `len` at or past the end changes
    /// nothing.
    ///
    /// # Errors
    /// Returns the device's error if the truncation fails.
    fn truncate(&mut self, len: u64) -> Result<(), Self::Error>;

    /// Makes every earlier append and truncation durable.
    ///
    /// # Errors
    /// Returns the device's error if the data cannot be made durable.
    fn sync(&mut self) -> Result<(), Self::Error>;
}

/// Error from [`MemLogDevice`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemLogError {
    /// A read ran past the end of the log.
    OutOfBounds {
        /// First byte requested.
        offset: u64,
        /// Bytes requested.
        len: usize,
        /// Bytes in the log.
        log_len: u64,
    },
}

/// A [`LogDevice`] held in RAM.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MemLogDevice {
    bytes: Vec<u8>,
}

impl MemLogDevice {
    /// Creates an empty log.
    #[must_use]
    pub fn new() -> Self {
        Self { bytes: Vec::new() }
    }

    /// Returns the log's bytes, for tests that inspect the raw format.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Replaces the log's bytes, for tests that corrupt the raw format.
    pub fn set_bytes(&mut self, bytes: Vec<u8>) {
        self.bytes = bytes;
    }
}

impl LogDevice for MemLogDevice {
    type Error = MemLogError;

    fn len(&mut self) -> Result<u64, Self::Error> {
        Ok(self.bytes.len() as u64)
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), Self::Error> {
        let out_of_bounds = MemLogError::OutOfBounds {
            offset,
            len: buf.len(),
            log_len: self.bytes.len() as u64,
        };
        let start = usize::try_from(offset).map_err(|_| out_of_bounds)?;
        let end = start.checked_add(buf.len()).ok_or(out_of_bounds)?;
        let src = self.bytes.get(start..end).ok_or(out_of_bounds)?;
        buf.copy_from_slice(src);
        Ok(())
    }

    fn append(&mut self, data: &[u8]) -> Result<(), Self::Error> {
        self.bytes.extend_from_slice(data);
        Ok(())
    }

    fn truncate(&mut self, len: u64) -> Result<(), Self::Error> {
        if let Ok(len) = usize::try_from(len) {
            self.bytes.truncate(len);
        }
        Ok(())
    }

    fn sync(&mut self) -> Result<(), Self::Error> {
        // RAM is always as durable as it gets.
        Ok(())
    }
}

#[cfg(test)]
mod tests;
