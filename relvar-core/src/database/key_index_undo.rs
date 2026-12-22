//! Undo log of the key index for the active transaction.
//!
//! Rolling a transaction back must put the key index back to its state when
//! the transaction began, or it would no longer describe the relvars'
//! values (ADR 0012). Copying the whole index at every begin costs time in
//! the size of the database, for a copy most transactions throw away. The
//! log instead records, for each change the transaction makes to the index,
//! how to take that change back, so a transaction pays for what it writes.
//!
//! Undoing the records newest first restores the begin state exactly
//! (`verify/verus/key_index_delta.rs`, `theorem_undo_restores`).

use super::key_index::{KeyIndex, RelationIndex};
use crate::values::ScalarValue;
use alloc::string::String;
use alloc::vec::Vec;

/// How to take back one change to the key index.
#[derive(Debug)]
enum Undo {
    /// The relation's whole index was built, replaced or dropped; this is
    /// what it was before (`None`: absent).
    Whole(String, Option<RelationIndex>),
    /// Values were removed from and added to one of the relation's lists.
    Values {
        relation: String,
        list: usize,
        removed: Vec<Vec<ScalarValue>>,
        added: Vec<Vec<ScalarValue>>,
    },
}

/// The changes a transaction made to the key index, oldest first.
#[derive(Debug, Default)]
pub(crate) struct KeyIndexUndo {
    records: Vec<Undo>,
}

impl KeyIndexUndo {
    /// Records that `relation`'s whole index changed from `before`.
    pub(crate) fn note_whole(&mut self, relation: &str, before: Option<RelationIndex>) {
        self.records.push(Undo::Whole(relation.into(), before));
    }

    /// Records that `removed` left, and `added` entered, list number `list`
    /// of `relation`. Every value must really have changed membership: one
    /// that was already absent (or present) would be undone into a state
    /// that never was.
    pub(crate) fn note_values(
        &mut self,
        relation: &str,
        list: usize,
        removed: Vec<Vec<ScalarValue>>,
        added: Vec<Vec<ScalarValue>>,
    ) {
        if removed.is_empty() && added.is_empty() {
            return;
        }
        self.records.push(Undo::Values {
            relation: relation.into(),
            list,
            removed,
            added,
        });
    }

    /// Takes every recorded change back, newest first.
    pub(crate) fn undo(self, index: &mut KeyIndex) {
        for record in self.records.into_iter().rev() {
            match record {
                Undo::Whole(relation, Some(before)) => {
                    index.insert(relation, before);
                }
                Undo::Whole(relation, None) => {
                    index.remove(&relation);
                }
                Undo::Values {
                    relation,
                    list,
                    removed,
                    added,
                } => {
                    let entry = index
                        .get_mut(&relation)
                        .and_then(|relation| relation.lists.get_mut(list));
                    if let Some(entry) = entry {
                        for values in &added {
                            entry.values.remove(values);
                        }
                        entry.values.extend(removed);
                    }
                }
            }
        }
    }
}
