//! Automatic checkpointing by WAL size (ADR 0004).
//!
//! A quiescent [`checkpoint`](super::PersistentEngine::checkpoint) cuts the
//! WAL back to one record (ADR 0003), but only when someone calls it. With
//! an [`AutoCheckpoint`] policy the engine calls it itself: at the end of
//! every transaction that leaves no transaction live, if the durable log has
//! reached the threshold.
//!
//! The decision is [`AutoCheckpoint::is_due`], modelled and proved in
//! `verify/verus/auto_checkpoint.rs`:
//!
//! - it is never due while a transaction is live, so an automatic
//!   checkpoint always truncates and never drops a record that recovery of
//!   a live transaction needs;
//! - with [`AutoCheckpoint::Disabled`] it is never due, so only a manual
//!   checkpoint shrinks the log;
//! - it is never due below the threshold;
//! - after every transaction end that leaves the engine quiescent, the log
//!   is below the threshold or is the single record a truncation leaves.

use core::num::NonZeroU64;

/// The WAL size, in bytes, at which [`AutoCheckpoint::default`] checkpoints:
/// 16 MiB.
///
/// Large enough that the cost of a quiescent checkpoint (sync and collect
/// every heap) is spread over many transactions, small enough that opening
/// a database never reads much log.
pub const DEFAULT_AUTO_CHECKPOINT_WAL_BYTES: NonZeroU64 = match NonZeroU64::new(16 * 1024 * 1024) {
    Some(bytes) => bytes,
    None => unreachable!(),
};

/// When the engine checkpoints on its own.
///
/// Set it with
/// [`PersistentEngine::set_auto_checkpoint`](super::PersistentEngine::set_auto_checkpoint).
/// Manual [`checkpoint`](super::PersistentEngine::checkpoint) works under
/// every policy.
///
/// # Examples
///
/// ```
/// use core::num::NonZeroU64;
/// use relvar_storage::persistent_engine::AutoCheckpoint;
///
/// let policy = AutoCheckpoint::AtWalBytes(NonZeroU64::new(1 << 20).unwrap());
/// assert!(policy.is_due(1 << 20, 0));
/// assert!(!policy.is_due(1 << 20, 1)); // a transaction is live
/// assert!(!AutoCheckpoint::Disabled.is_due(u64::MAX, 0));
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AutoCheckpoint {
    /// Never checkpoint automatically: the WAL grows until
    /// [`checkpoint`](super::PersistentEngine::checkpoint) is called.
    Disabled,
    /// Checkpoint when a transaction ends, none is left live, and the
    /// durable WAL holds at least this many bytes of records
    /// ([`wal_bytes`](super::PersistentEngine::wal_bytes)).
    ///
    /// While transactions stay live the log keeps growing: they still need
    /// their records, so a checkpoint could not truncate it. The first
    /// quiescent transaction end past the threshold checkpoints.
    AtWalBytes(NonZeroU64),
}

impl Default for AutoCheckpoint {
    /// [`AutoCheckpoint::AtWalBytes`] with
    /// [`DEFAULT_AUTO_CHECKPOINT_WAL_BYTES`].
    fn default() -> Self {
        Self::AtWalBytes(DEFAULT_AUTO_CHECKPOINT_WAL_BYTES)
    }
}

impl AutoCheckpoint {
    /// Whether a transaction end that leaves `live_txns` transactions live
    /// and `wal_bytes` bytes in the WAL should checkpoint.
    ///
    /// Only a quiescent checkpoint truncates the log, so it is never due
    /// while a transaction is live.
    #[must_use]
    pub const fn is_due(self, wal_bytes: u64, live_txns: usize) -> bool {
        match self {
            Self::Disabled => false,
            Self::AtWalBytes(threshold) => live_txns == 0 && wal_bytes >= threshold.get(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(bytes: u64) -> AutoCheckpoint {
        AutoCheckpoint::AtWalBytes(NonZeroU64::new(bytes).unwrap())
    }

    #[test]
    fn due_at_the_threshold_when_quiescent() {
        assert!(at(100).is_due(100, 0));
    }

    #[test]
    fn due_past_the_threshold_when_quiescent() {
        assert!(at(100).is_due(u64::MAX, 0));
    }

    #[test]
    fn not_due_below_the_threshold() {
        assert!(!at(100).is_due(99, 0));
    }

    #[test]
    fn never_due_with_a_live_transaction() {
        assert!(!at(1).is_due(u64::MAX, 1));
    }

    #[test]
    fn disabled_is_never_due() {
        assert!(!AutoCheckpoint::Disabled.is_due(u64::MAX, 0));
    }

    #[test]
    fn default_is_sixteen_mebibytes() {
        assert_eq!(
            AutoCheckpoint::default(),
            AutoCheckpoint::AtWalBytes(NonZeroU64::new(16 << 20).unwrap())
        );
    }
}
