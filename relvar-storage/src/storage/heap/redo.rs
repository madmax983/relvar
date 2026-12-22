//! Redo of committed changes at recovery (ADR 0011).
//!
//! A commit makes only the log durable, so after a crash a heap may lack
//! any of the changes made since the log was last truncated, or hold some
//! of them, page by page. The log names tuples by value, not by address
//! (TTM RM Proscription 6), and so does redo: for each tuple, the last
//! committed change in the log decides whether the relation contains it,
//! and [`HeapFile::redo`] makes the heap agree. Doing it again changes
//! nothing, so a crash during recovery needs no special care.
//!
//! The model and its proof are in `verify/verus/redo.rs`.

use super::{HeapError, HeapFile};
use crate::collections::HashMap;
use crate::mvcc::{CommittedTxns, VersionPool};
use crate::wal::TransactionId;
use alloc::vec::Vec;
use relvar_core::values::Tuple;
use relvar_storage_core::device::BlockDevice;
use relvar_storage_core::slotted::TupleId;

/// How many missing tuples redo inserts, and holds version records for, at a
/// time.
const REDO_BATCH: usize = 256;

/// Whether a relation contains a tuple, and who made it so last.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Outcome {
    present: bool,
    txn_id: TransactionId,
}

/// The net effect of a log's committed changes on one relation: for every
/// tuple they name, its last change.
///
/// Tuples keep the order they were first named in, so redo does the same
/// I/O every time it runs on the same log.
#[derive(Debug, Default)]
pub(crate) struct NetChanges {
    outcomes: Vec<(Tuple, Outcome)>,
    positions: HashMap<Tuple, usize>,
}

impl NetChanges {
    /// Records the next change in log order.
    pub(crate) fn push(&mut self, tuple: Tuple, present: bool, txn_id: TransactionId) {
        let outcome = Outcome { present, txn_id };
        if let Some(&position) = self.positions.get(&tuple) {
            self.outcomes[position].1 = outcome;
        } else {
            self.positions.insert(tuple.clone(), self.outcomes.len());
            self.outcomes.push((tuple, outcome));
        }
    }
}

impl<D: BlockDevice> HeapFile<D> {
    /// Makes the heap agree with `changes`: a tuple last inserted has exactly
    /// one live version, a tuple last deleted has none. Returns the number of
    /// versions written or marked.
    ///
    /// A version is live when its creator committed and no committed
    /// transaction deleted it. Recovery-only: no transaction may be live.
    /// Costs one heap scan, one page write per missing deletion and a few
    /// page writes per page of missing tuples; nothing is flushed, because the
    /// log still holds every change.
    ///
    /// # Errors
    ///
    /// Returns a device, page-decode or pool error. Redo can then run again
    /// from the start.
    pub(crate) fn redo(
        &mut self,
        changes: &NetChanges,
        committed: &CommittedTxns,
        version_pool: &mut VersionPool,
    ) -> Result<usize, HeapError> {
        let mut live: Vec<Vec<TupleId>> = Vec::new();
        live.resize_with(changes.outcomes.len(), Vec::new);
        self.for_each_live_version(version_pool, &mut |tuple_id, version, tuple| {
            if committed.contains(&version.xmin)
                && !version.xmax.is_some_and(|xmax| committed.contains(&xmax))
                && let Some(&position) = changes.positions.get(&tuple)
            {
                live[position].push(tuple_id);
            }
        })?;

        let mut changed = 0;
        let mut missing: Vec<(&Tuple, TransactionId)> = Vec::new();
        for ((tuple, outcome), versions) in changes.outcomes.iter().zip(live) {
            let keep = usize::from(outcome.present);
            // Two versions can look live when the page with the older one
            // never got its deletion mark.
            for tuple_id in versions.iter().skip(keep) {
                self.mark_version_deleted(*tuple_id, outcome.txn_id, version_pool)?;
                changed += 1;
            }
            // The change is committed: its version record is free again.
            version_pool.release_for_txn(outcome.txn_id);
            if outcome.present && versions.is_empty() {
                missing.push((tuple, outcome.txn_id));
            }
        }
        // As many at once as the pool has records for.
        let batch = REDO_BATCH
            .min(version_pool.version_capacity())
            .min(version_pool.max_claimant_txns())
            .max(1);
        for tuples in missing.chunks(batch) {
            self.insert_tuples_versioned(tuples, version_pool, &mut Vec::new())?;
            for (_, txn_id) in tuples {
                version_pool.release_for_txn(*txn_id);
            }
        }
        changed += missing.len();
        Ok(changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use relvar_core::tuple;
    use relvar_core::types::{RelationType, ScalarType, TupleType};
    use relvar_storage_core::device::MemBlockDevice;

    fn txn(id: u64) -> TransactionId {
        TransactionId::new(id)
    }

    fn committed(ids: &[u64]) -> CommittedTxns {
        let mut set = CommittedTxns::new();
        for id in ids {
            set.insert(txn(*id));
        }
        set
    }

    fn heap() -> (HeapFile<MemBlockDevice>, VersionPool) {
        let heading = TupleType::new().with_attribute("id", ScalarType::Int);
        (
            HeapFile::create_on_device(MemBlockDevice::new(), RelationType::new(heading)),
            VersionPool::new(64),
        )
    }

    /// Ids of the live versions, duplicates included.
    fn live_ids(
        heap: &mut HeapFile<MemBlockDevice>,
        pool: &mut VersionPool,
        committed: &CommittedTxns,
    ) -> Vec<i64> {
        let mut ids = Vec::new();
        heap.for_each_live_version(pool, &mut |_, version, tuple| {
            if committed.contains(&version.xmin)
                && !version.xmax.is_some_and(|xmax| committed.contains(&xmax))
            {
                ids.push(tuple.get_typed::<i64>("id").unwrap());
            }
        })
        .unwrap();
        ids.sort_unstable();
        ids
    }

    #[test]
    fn missing_changes_are_applied_once() {
        let (mut heap, mut pool) = heap();
        let done = committed(&[1, 2]);
        heap.insert_tuple_versioned(&tuple! { id: 1i64 }, txn(1), &mut pool)
            .unwrap();
        let mut changes = NetChanges::default();
        changes.push(tuple! { id: 1i64 }, true, txn(1));
        changes.push(tuple! { id: 2i64 }, true, txn(1));
        changes.push(tuple! { id: 3i64 }, true, txn(1));
        changes.push(tuple! { id: 1i64 }, false, txn(2));
        changes.push(tuple! { id: 3i64 }, false, txn(2));

        // 1 is marked deleted, 2 inserted; 3 came and went.
        assert_eq!(heap.redo(&changes, &done, &mut pool).unwrap(), 2);
        assert_eq!(live_ids(&mut heap, &mut pool, &done), [2]);
        assert_eq!(heap.redo(&changes, &done, &mut pool).unwrap(), 0);
        assert_eq!(live_ids(&mut heap, &mut pool, &done), [2]);
    }

    #[test]
    fn two_live_looking_versions_become_one() {
        // Deleted by 2 and inserted again by 3; the page with the deletion
        // mark never reached the disk, the one with the new version did.
        let (mut heap, mut pool) = heap();
        let done = committed(&[1, 2, 3]);
        for creator in [1, 3] {
            heap.insert_tuple_versioned(&tuple! { id: 7i64 }, txn(creator), &mut pool)
                .unwrap();
        }
        let mut changes = NetChanges::default();
        changes.push(tuple! { id: 7i64 }, false, txn(2));
        changes.push(tuple! { id: 7i64 }, true, txn(3));
        assert_eq!(heap.redo(&changes, &done, &mut pool).unwrap(), 1);
        assert_eq!(live_ids(&mut heap, &mut pool, &done), [7]);
    }

    #[test]
    fn versions_of_uncommitted_transactions_do_not_count() {
        let (mut heap, mut pool) = heap();
        let done = committed(&[2]);
        // 1 aborted; 2 inserted the same tuple afterwards.
        heap.insert_tuple_versioned(&tuple! { id: 7i64 }, txn(1), &mut pool)
            .unwrap();
        let mut changes = NetChanges::default();
        changes.push(tuple! { id: 7i64 }, true, txn(2));
        assert_eq!(heap.redo(&changes, &done, &mut pool).unwrap(), 1);
        assert_eq!(live_ids(&mut heap, &mut pool, &done), [7]);
    }

    #[test]
    fn redo_needs_one_version_record_at_a_time() {
        let (mut heap, _) = heap();
        let mut pool = VersionPool::new(1);
        let done = committed(&[1]);
        let mut changes = NetChanges::default();
        for id in 0..20i64 {
            changes.push(tuple! { id: id }, true, txn(1));
        }
        assert_eq!(heap.redo(&changes, &done, &mut pool).unwrap(), 20);
        assert_eq!(pool.used_versions(), 0);
    }
}
