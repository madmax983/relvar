//! The set of committed transactions, with a watermark.
//!
//! MVCC visibility asks one question of it: did transaction `t` commit?
//! Recovery used to answer by collecting every Commit record in the WAL,
//! so the log could never be cut short and the set grew by one id per
//! transaction forever.
//!
//! [`CommittedTxns`] is "every id below `below`, plus the ids in `above`".
//! A quiescent checkpoint (no live transaction) first garbage-collects
//! every version created by a transaction that never committed and clears
//! every deletion mark such a transaction left. After that no version on
//! disk names a non-committed id, so the checkpoint raises `below` to the
//! next transaction id ([`compact`](CommittedTxns::compact)) and `above`
//! becomes empty. The truncated WAL starts with a checkpoint record that
//! carries `below` (ADR 0003).
//!
//! The Verus model is `verify/verus/wal.rs`: `lemma_compact_keeps_commits`,
//! `theorem_compaction_preserves_visibility` and
//! `theorem_restart_recovers_engine_state`.

use crate::collections::HashSet;
use crate::wal::TransactionId;

/// The transactions that committed: every id below a watermark, plus the
/// ids listed above it.
///
/// Storage-internal (TTM RM Proscription 6): transaction ids never reach
/// the logical layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommittedTxns {
    /// Every id below this one committed (or left no version behind; see
    /// the module docs).
    below: TransactionId,
    /// Committed ids at or above `below`.
    above: HashSet<TransactionId>,
}

impl Default for CommittedTxns {
    fn default() -> Self {
        Self::new()
    }
}

impl CommittedTxns {
    /// No transaction has committed.
    #[must_use]
    pub fn new() -> Self {
        Self {
            below: TransactionId::new(0),
            above: HashSet::new(),
        }
    }

    /// Whether `txn_id` committed.
    #[must_use]
    pub fn contains(&self, txn_id: &TransactionId) -> bool {
        *txn_id < self.below || self.above.contains(txn_id)
    }

    /// Records that `txn_id` committed.
    ///
    /// Returns whether it was newly recorded.
    pub fn insert(&mut self, txn_id: TransactionId) -> bool {
        if txn_id < self.below {
            return false;
        }
        self.above.insert(txn_id)
    }

    /// The watermark: every id below it counts as committed.
    #[must_use]
    pub fn below(&self) -> TransactionId {
        self.below
    }

    /// Raises the watermark to `below` (it never goes down) and forgets the
    /// listed ids it now covers.
    ///
    /// Only sound when no version on disk names a transaction below
    /// `below` that did not commit and none of them can still commit: the
    /// engine calls it at a quiescent checkpoint, after garbage collection,
    /// with the next transaction id.
    pub fn compact(&mut self, below: TransactionId) {
        if below > self.below {
            self.below = below;
            self.above.retain(|txn_id| *txn_id >= below);
        }
    }

    /// Whether no transaction counts as committed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.below == TransactionId::new(0) && self.above.is_empty()
    }

    /// How many ids are listed above the watermark (the memory the set
    /// holds).
    #[must_use]
    pub fn listed(&self) -> usize {
        self.above.len()
    }
}

impl FromIterator<TransactionId> for CommittedTxns {
    fn from_iter<I: IntoIterator<Item = TransactionId>>(iter: I) -> Self {
        Self {
            below: TransactionId::new(0),
            above: iter.into_iter().collect(),
        }
    }
}

impl From<HashSet<TransactionId>> for CommittedTxns {
    fn from(above: HashSet<TransactionId>) -> Self {
        Self {
            below: TransactionId::new(0),
            above,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn t(id: u64) -> TransactionId {
        TransactionId::new(id)
    }

    #[test]
    fn new_set_holds_nothing() {
        let set = CommittedTxns::new();
        assert!(!set.contains(&t(0)));
        assert!(!set.contains(&t(1)));
        assert_eq!(set.below(), t(0));
        assert!(set.is_empty());
    }

    #[test]
    fn insert_records_a_commit() {
        let mut set = CommittedTxns::new();
        assert!(set.insert(t(3)));
        assert!(!set.insert(t(3)));
        assert!(set.contains(&t(3)));
        assert!(!set.contains(&t(2)));
    }

    #[test]
    fn compact_covers_everything_below_and_empties_the_list() {
        let mut set: CommittedTxns = [t(1), t(2), t(4)].into_iter().collect();
        set.compact(t(5));
        assert_eq!(set.listed(), 0);
        for id in 0..5 {
            assert!(set.contains(&t(id)), "{id} below the watermark");
        }
        assert!(!set.contains(&t(5)));
    }

    #[test]
    fn compact_keeps_commits_above_the_watermark() {
        let mut set: CommittedTxns = [t(2), t(9)].into_iter().collect();
        set.compact(t(5));
        assert!(set.contains(&t(9)));
        assert_eq!(set.listed(), 1);
    }

    #[test]
    fn watermark_never_goes_down() {
        let mut set = CommittedTxns::new();
        set.compact(t(10));
        set.compact(t(4));
        assert_eq!(set.below(), t(10));
        assert!(!set.is_empty());
        assert!(set.contains(&t(7)));
    }

    #[test]
    fn insert_below_the_watermark_is_a_no_op() {
        let mut set = CommittedTxns::new();
        set.compact(t(10));
        assert!(!set.insert(t(3)));
        assert_eq!(set.listed(), 0);
    }

    proptest! {
        /// `lemma_compact_keeps_commits` and `lemma_compact_adds_only_below`
        /// against the runtime: compaction never forgets a commit and only
        /// adds ids below the watermark.
        #[test]
        fn compaction_only_adds_ids_below_the_watermark(
            commits in proptest::collection::vec(0u64..64, 0..32),
            first in 0u64..64,
            second in 0u64..64,
            probe in 0u64..80,
        ) {
            let mut set: CommittedTxns = commits.iter().map(|&id| t(id)).collect();
            set.compact(t(first));
            let before = set.clone();
            set.compact(t(second));
            if before.contains(&t(probe)) {
                prop_assert!(set.contains(&t(probe)));
            } else if set.contains(&t(probe)) {
                prop_assert!(probe < second);
            }
        }
    }
}
