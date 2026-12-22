//! WAL analysis and recovery helpers.
//!
//! This module provides a simplified ARIES-style **analysis pass** over the
//! write-ahead log (WAL). It scans the WAL to determine which transactions
//! have committed or aborted and exposes information about uncommitted work
//! so that higher layers can perform any necessary redo/undo logic.
//!
//! # Current Implementation
//!
//! The module performs the **Analysis Pass** only:
//! - Scans the WAL from beginning to end
//! - Identifies committed and aborted transactions
//! - Tracks the maximum transaction ID seen
//! - Returns all log records in order
//! - Tracks the last checkpoint LSN (if any)
//! - Exposes information about uncommitted inserts for caller-side undo
//!
//! # Redo and Undo
//!
//! **Redo:** A commit makes only the log durable; heap pages reach the disk
//! at a checkpoint or when memory runs short (ADR 0011). [`recover`] returns
//! the changes of committed transactions in log order
//! ([`RecoveryResult::committed_changes`]), and the caller brings every tuple
//! they name to the state its last committed change left it in. That is a
//! statement about the tuple's value, not about a page, so redoing a change
//! the heap already holds does nothing.
//!
//! **Undo:** Performed by the caller (PersistentEngine), which receives the
//! set of crashed transactions (Begin without Commit/Abort) and physically
//! removes their versions and deletion marks from every heap, then logs an
//! Abort for each. MVCC visibility already hides non-committed changes; the
//! physical pass keeps heaps clean and conflict checks simple.

use super::WalRecord;
use super::error::WalError;
use super::manager::WalManager;
use super::{Lsn, TransactionId};
use crate::collections::{HashMap, HashSet};
use crate::mvcc::CommittedTxns;
use alloc::string::String;
use alloc::vec::Vec;
use relvar_storage_core::device::BlockDevice;

/// Result of the analysis pass.
#[derive(Debug)]
pub struct AnalysisResult {
    /// Transactions that committed.
    pub committed: HashSet<TransactionId>,
    /// Transactions that aborted.
    pub aborted: HashSet<TransactionId>,
    /// All log records in order.
    pub records: Vec<(Lsn, WalRecord)>,
    /// Last checkpoint LSN (if any).
    pub last_checkpoint_lsn: Option<Lsn>,
    /// The highest watermark a checkpoint record carries: every
    /// transaction below it committed or left nothing on disk (ADR 0003).
    pub committed_below: TransactionId,
}

/// Performs the analysis pass on the WAL.
///
/// Scans the WAL from beginning to end and identifies which transactions
/// committed or aborted.
///
/// # Errors
///
/// Returns `WalError` if WAL cannot be read or is corrupted.
pub fn analyze<D: BlockDevice>(wal: &mut WalManager<D>) -> Result<AnalysisResult, WalError> {
    // Scan all records from WAL
    let records = wal.scan()?;

    let mut committed = HashSet::new();
    let mut aborted = HashSet::new();
    let mut last_checkpoint_lsn = None;
    let mut committed_below = TransactionId::new(0);

    // Analyze each record to determine transaction states
    for (lsn, record) in &records {
        match record {
            WalRecord::Commit { txn_id } => {
                committed.insert(*txn_id);
            }
            WalRecord::Abort { txn_id } => {
                aborted.insert(*txn_id);
            }
            WalRecord::Checkpoint {
                committed_below: below,
                ..
            } => {
                last_checkpoint_lsn = Some(*lsn);
                committed_below = committed_below.max(*below);
            }
            _ => {
                // Begin, Insert, Delete, PageWrite - just record them
            }
        }
    }

    Ok(AnalysisResult {
        committed,
        aborted,
        records,
        last_checkpoint_lsn,
        committed_below,
    })
}

/// Uncommitted insert information.
#[derive(Debug)]
pub struct UncommittedInsert {
    /// Relation name.
    pub relation_name: String,
    /// Serialized tuple data.
    pub tuple_data: Vec<u8>,
}

/// A change a committed transaction made to one relation, from the log.
#[derive(Debug, Clone, PartialEq)]
pub struct CommittedChange {
    /// Where the change is in the log.
    pub lsn: Lsn,
    /// The transaction that made it.
    pub txn_id: TransactionId,
    /// The relation it changed.
    pub relation_name: String,
    /// Whether the tuple was inserted (`true`) or deleted.
    pub present: bool,
    /// The serialized tuple.
    pub tuple_data: Vec<u8>,
}

/// Result of recovery process.
#[derive(Debug)]
pub struct RecoveryResult {
    /// The committed transactions (for MVCC visibility): the Commit
    /// records, plus every id below the last checkpoint's watermark.
    pub committed_txns: CommittedTxns,
    /// Every logged change of a committed transaction, in log order, for the
    /// caller to redo.
    pub committed_changes: Vec<CommittedChange>,
    /// List of uncommitted inserts that need to be undone.
    pub uncommitted_inserts: Vec<UncommittedInsert>,
    /// Maximum transaction ID seen in the WAL.
    /// Used to seed the transaction ID generator to avoid reusing IDs.
    pub max_txn_id: TransactionId,
    /// Transactions that began but neither committed nor aborted: the
    /// process crashed while they were live. The engine physically undoes
    /// their heap changes and then logs an Abort for each, so later opens
    /// do not repeat the undo pass.
    pub crashed_txns: HashSet<TransactionId>,
}

/// Performs recovery analysis and returns uncommitted operations.
///
/// This performs the analysis pass and identifies which operations
/// need to be undone. The actual undo is performed by the caller
/// (PersistentEngine) which has access to the catalog.
///
/// # Arguments
///
/// * `wal` - The WAL manager
///
/// # Errors
///
/// Returns `WalError` if analysis fails.
pub fn recover<D: BlockDevice>(wal: &mut WalManager<D>) -> Result<RecoveryResult, WalError> {
    // Analysis pass
    let analysis = analyze(wal)?;

    // Find uncommitted transactions (those with BEGIN but no COMMIT/ABORT)
    // Also track maximum transaction ID seen
    let mut active_txns = HashSet::new();
    let mut max_txn_id = TransactionId::new(0);

    for (_, record) in &analysis.records {
        if let Some(tid) = record.txn_id() {
            max_txn_id = max_txn_id.max(tid);
        }

        if let WalRecord::Begin { txn_id } = record {
            active_txns.insert(*txn_id);
        }
    }

    // Remove committed and aborted transactions from active set
    for txn_id in analysis.committed.iter().chain(analysis.aborted.iter()) {
        active_txns.remove(txn_id);
        max_txn_id = max_txn_id.max(*txn_id);
    }

    // A truncated log no longer holds the records of the transactions
    // below the checkpoint's watermark, but their ids were handed out:
    // never reuse them.
    if let Some(below_watermark) = analysis.committed_below.value().checked_sub(1) {
        max_txn_id = max_txn_id.max(TransactionId::new(below_watermark));
    }

    // Split the logged changes: committed ones to redo, uncommitted inserts
    // to undo. Changes of aborted transactions need neither.
    let mut committed_changes = Vec::new();
    let mut uncommitted_inserts = Vec::new();
    for (lsn, record) in analysis.records {
        let (txn_id, relation_name, present, tuple_data) = match record {
            WalRecord::Insert {
                txn_id,
                relation_name,
                tuple_data,
            } => (txn_id, relation_name, true, tuple_data),
            // A Delete's key is the whole tuple: every attribute is part of
            // a relation's implicit key.
            WalRecord::Delete {
                txn_id,
                relation_name,
                key_values,
            } => (txn_id, relation_name, false, key_values),
            _ => continue,
        };
        if analysis.committed.contains(&txn_id) {
            committed_changes.push(CommittedChange {
                lsn,
                txn_id,
                relation_name,
                present,
                tuple_data,
            });
        } else if present && active_txns.contains(&txn_id) {
            uncommitted_inserts.push(UncommittedInsert {
                relation_name,
                tuple_data,
            });
        }
    }

    Ok(RecoveryResult {
        committed_txns: {
            let mut committed = CommittedTxns::from(analysis.committed);
            committed.compact(analysis.committed_below);
            committed
        },
        committed_changes,
        uncommitted_inserts,
        max_txn_id,
        crashed_txns: active_txns,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recover_returns_only_committed_changes_in_log_order() {
        let mut wal = WalManager::create_on(MemBlockDevice::new()).unwrap();
        let [t1, t2, t3] = [1, 2, 3].map(TransactionId::new);
        let insert = |txn_id, byte| WalRecord::Insert {
            txn_id,
            relation_name: "R".to_string(),
            tuple_data: vec![byte],
        };
        for txn_id in [t1, t2, t3] {
            wal.log(WalRecord::Begin { txn_id }).unwrap();
        }
        wal.log(insert(t1, 1)).unwrap();
        wal.log(insert(t2, 2)).unwrap();
        wal.log(insert(t3, 3)).unwrap();
        wal.log(WalRecord::Delete {
            txn_id: t1,
            relation_name: "R".to_string(),
            key_values: vec![1],
        })
        .unwrap();
        wal.log(WalRecord::Commit { txn_id: t1 }).unwrap();
        wal.log(WalRecord::Abort { txn_id: t2 }).unwrap();

        let changes = recover(&mut wal).unwrap().committed_changes;
        let seen: Vec<_> = changes
            .iter()
            .map(|c| (c.txn_id, c.present, c.tuple_data.clone()))
            .collect();
        assert_eq!(seen, [(t1, true, vec![1]), (t1, false, vec![1])]);
        assert!(changes[0].lsn < changes[1].lsn);
    }

    use relvar_storage_core::device::MemBlockDevice;
    use tempfile::NamedTempFile;

    #[test]
    fn test_analyze_empty_wal() {
        let temp = NamedTempFile::new().unwrap();
        let mut wal = WalManager::create(temp.path()).unwrap();

        let result = analyze(&mut wal).unwrap();

        assert!(result.committed.is_empty());
        assert!(result.aborted.is_empty());
        assert!(result.records.is_empty());
    }

    // Phase 4.2: Recovery with Versions tests

    #[test]
    fn test_recovery_populates_committed_set() {
        let temp = NamedTempFile::new().unwrap();
        let mut wal = WalManager::create(temp.path()).unwrap();

        let txn1 = TransactionId::new(1);
        let txn2 = TransactionId::new(2);

        // T1 commits
        wal.log(WalRecord::Begin { txn_id: txn1 }).unwrap();
        wal.log(WalRecord::Insert {
            txn_id: txn1,
            relation_name: "test".to_string(),
            tuple_data: vec![1, 2, 3],
        })
        .unwrap();
        wal.log(WalRecord::Commit { txn_id: txn1 }).unwrap();

        // T2 aborts
        wal.log(WalRecord::Begin { txn_id: txn2 }).unwrap();
        wal.log(WalRecord::Insert {
            txn_id: txn2,
            relation_name: "test".to_string(),
            tuple_data: vec![4, 5, 6],
        })
        .unwrap();
        wal.log(WalRecord::Abort { txn_id: txn2 }).unwrap();

        let result = recover(&mut wal).unwrap();

        // T1 should be in committed set
        assert!(result.committed_txns.contains(&txn1));
        // T2 should NOT be in committed set (aborted)
        assert!(!result.committed_txns.contains(&txn2));
    }

    #[test]
    fn test_recovery_removes_uncommitted_versions() {
        let temp = NamedTempFile::new().unwrap();
        let mut wal = WalManager::create(temp.path()).unwrap();

        let txn1 = TransactionId::new(1);
        let txn2 = TransactionId::new(2);

        // T1 commits
        wal.log(WalRecord::Begin { txn_id: txn1 }).unwrap();
        wal.log(WalRecord::Insert {
            txn_id: txn1,
            relation_name: "test".to_string(),
            tuple_data: vec![1, 2, 3],
        })
        .unwrap();
        wal.log(WalRecord::Commit { txn_id: txn1 }).unwrap();

        // T2 doesn't commit (crash)
        wal.log(WalRecord::Begin { txn_id: txn2 }).unwrap();
        wal.log(WalRecord::Insert {
            txn_id: txn2,
            relation_name: "test".to_string(),
            tuple_data: vec![4, 5, 6],
        })
        .unwrap();

        let result = recover(&mut wal).unwrap();

        // T1's insert should NOT be in uncommitted list
        assert!(
            result
                .uncommitted_inserts
                .iter()
                .all(|ui| ui.tuple_data != vec![1, 2, 3])
        );

        // T2's insert should be in uncommitted list
        assert!(
            result
                .uncommitted_inserts
                .iter()
                .any(|ui| ui.tuple_data == vec![4, 5, 6])
        );
    }

    #[test]
    fn test_recovery_committed_versions_survive() {
        let temp = NamedTempFile::new().unwrap();
        let mut wal = WalManager::create(temp.path()).unwrap();

        let txn1 = TransactionId::new(10);
        let txn2 = TransactionId::new(20);
        let txn3 = TransactionId::new(30);

        // Multiple committed transactions
        for txn_id in [txn1, txn2, txn3] {
            wal.log(WalRecord::Begin { txn_id }).unwrap();
            wal.log(WalRecord::Insert {
                txn_id,
                relation_name: "test".to_string(),
                tuple_data: vec![txn_id.value() as u8],
            })
            .unwrap();
            wal.log(WalRecord::Commit { txn_id }).unwrap();
        }

        let result = recover(&mut wal).unwrap();

        // All should be in committed set
        assert_eq!(result.committed_txns.listed(), 3);
        assert!(result.committed_txns.contains(&txn1));
        assert!(result.committed_txns.contains(&txn2));
        assert!(result.committed_txns.contains(&txn3));

        // None should be in uncommitted
        assert!(result.uncommitted_inserts.is_empty());
    }

    #[test]
    fn test_recovery_mixed_committed_uncommitted() {
        let temp = NamedTempFile::new().unwrap();
        let mut wal = WalManager::create(temp.path()).unwrap();

        let t1 = TransactionId::new(1);
        let t2 = TransactionId::new(2);
        let t3 = TransactionId::new(3);

        // T1 commits
        wal.log(WalRecord::Begin { txn_id: t1 }).unwrap();
        wal.log(WalRecord::Commit { txn_id: t1 }).unwrap();

        // T2 uncommitted
        wal.log(WalRecord::Begin { txn_id: t2 }).unwrap();
        wal.log(WalRecord::Insert {
            txn_id: t2,
            relation_name: "test".to_string(),
            tuple_data: vec![2],
        })
        .unwrap();

        // T3 commits
        wal.log(WalRecord::Begin { txn_id: t3 }).unwrap();
        wal.log(WalRecord::Commit { txn_id: t3 }).unwrap();

        let result = recover(&mut wal).unwrap();

        assert!(result.committed_txns.contains(&t1));
        assert!(!result.committed_txns.contains(&t2));
        assert!(result.committed_txns.contains(&t3));

        assert_eq!(result.uncommitted_inserts.len(), 1);
    }

    #[test]
    fn test_recovery_result_structure() {
        let temp = NamedTempFile::new().unwrap();
        let mut wal = WalManager::create(temp.path()).unwrap();

        let txn1 = TransactionId::new(1);

        wal.log(WalRecord::Begin { txn_id: txn1 }).unwrap();
        wal.log(WalRecord::Insert {
            txn_id: txn1,
            relation_name: "employees".to_string(),
            tuple_data: vec![1, 2, 3],
        })
        .unwrap();
        wal.log(WalRecord::Commit { txn_id: txn1 }).unwrap();

        let result = recover(&mut wal).unwrap();

        // Verify RecoveryResult has both fields
        assert!(!result.committed_txns.is_empty());
        assert!(result.uncommitted_inserts.is_empty());
    }

    #[test]
    fn test_recovery_empty_wal_returns_empty_committed() {
        let temp = NamedTempFile::new().unwrap();
        let mut wal = WalManager::create(temp.path()).unwrap();

        let result = recover(&mut wal).unwrap();

        assert!(result.committed_txns.is_empty());
        assert!(result.uncommitted_inserts.is_empty());
    }

    #[test]
    fn test_recovery_aborted_not_in_committed() {
        let temp = NamedTempFile::new().unwrap();
        let mut wal = WalManager::create(temp.path()).unwrap();

        let txn1 = TransactionId::new(1);

        wal.log(WalRecord::Begin { txn_id: txn1 }).unwrap();
        wal.log(WalRecord::Insert {
            txn_id: txn1,
            relation_name: "test".to_string(),
            tuple_data: vec![1],
        })
        .unwrap();
        wal.log(WalRecord::Abort { txn_id: txn1 }).unwrap();

        let result = recover(&mut wal).unwrap();

        // Aborted transaction should NOT be in committed set
        assert!(!result.committed_txns.contains(&txn1));
    }

    fn checkpoint(below: u64) -> WalRecord {
        WalRecord::Checkpoint {
            min_active_lsn: Lsn::new(0),
            dirty_pages: Default::default(),
            committed_below: TransactionId::new(below),
        }
    }

    /// A truncated log starts with a checkpoint: every id below its
    /// watermark counts as committed, and none of them is handed out again.
    #[test]
    fn test_recovery_from_a_truncated_log() {
        let mut wal = WalManager::create_on(MemBlockDevice::new()).unwrap();
        wal.restart(checkpoint(10)).unwrap();
        let txn = TransactionId::new(10);
        wal.log(WalRecord::Begin { txn_id: txn }).unwrap();
        wal.log(WalRecord::Commit { txn_id: txn }).unwrap();

        let result = recover(&mut wal).unwrap();

        for id in 1..=10 {
            assert!(result.committed_txns.contains(&TransactionId::new(id)));
        }
        assert!(!result.committed_txns.contains(&TransactionId::new(11)));
        assert_eq!(result.max_txn_id, TransactionId::new(10));
        assert_eq!(result.committed_txns.listed(), 1);
    }

    #[test]
    fn test_recovery_watermark_alone_seeds_the_next_id() {
        let mut wal = WalManager::create_on(MemBlockDevice::new()).unwrap();
        wal.restart(checkpoint(42)).unwrap();

        let result = recover(&mut wal).unwrap();

        assert_eq!(result.max_txn_id, TransactionId::new(41));
        assert!(result.crashed_txns.is_empty());
    }

    #[test]
    fn test_recovery_keeps_the_highest_watermark() {
        let mut wal = WalManager::create_on(MemBlockDevice::new()).unwrap();
        wal.log(checkpoint(8)).unwrap();
        wal.log(checkpoint(5)).unwrap();

        let result = recover(&mut wal).unwrap();

        assert_eq!(result.committed_txns.below(), TransactionId::new(8));
    }
}
