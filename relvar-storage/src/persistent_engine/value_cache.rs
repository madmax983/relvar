//! Current relvar values kept in memory between statements (ADR 0013).
//!
//! Reading a relvar's value from its heap decodes every tuple. A
//! [`ValueCache`] keeps the value a read produced and carries it through the
//! writes that follow, so the next read is one lookup.
//!
//! An entry holds the relvar's **latest committed value**, or that value
//! plus the changes of one live transaction, its **writer**. The cache
//! answers a read only when the reader's snapshot sees exactly that:
//!
//! - the last commit that changed the relvar is visible to the snapshot, and
//! - the reader is the entry's writer, or the entry has no writer and the
//!   reader has not changed the relvar either.
//!
//! Any other read goes to the heap. Whenever the cache cannot tell what the
//! entry should become (a second writer, a rollback, a failed statement) it
//! drops the entry: a missing entry is always correct. The rules are
//! modelled and proved in `verify/verus/value_cache.rs`.
//!
//! TTM: RM Prescription 13 (a relvar holds a relation value). The cache is
//! invisible above the engine: it never changes which value a read returns.

use crate::collections::{HashMap, HashSet};
use crate::mvcc::TransactionSnapshot;
use crate::wal::{Lsn, TransactionId};
use alloc::string::{String, ToString};
use relvar_core::values::{Relation, Tuple};

/// The default bound on the tuples the value cache holds, over all relvars:
/// 2^20 with `std`, and none (no caching) without it, where memory is
/// scarce.
pub const DEFAULT_VALUE_CACHE_TUPLES: usize = if cfg!(feature = "std") { 1 << 20 } else { 0 };

/// One relvar's cached value.
#[derive(Debug)]
struct Entry {
    /// The latest committed value, plus `writer`'s changes if there is one.
    value: Relation,
    /// The live transaction whose changes `value` includes.
    writer: Option<TransactionId>,
    /// When the entry was last read or filled, in cache ticks.
    last_used: u64,
}

/// See the [module documentation](self).
#[derive(Debug)]
pub(super) struct ValueCache {
    /// The most tuples the entries may hold together.
    capacity: usize,
    entries: HashMap<String, Entry>,
    /// The relvars each live transaction has changed.
    changed: HashMap<TransactionId, HashSet<String>>,
    /// The position of the last commit that changed a relvar. A relvar that
    /// is missing was last changed before every live snapshot was taken.
    last_commit: HashMap<String, Lsn>,
    /// Orders uses of the entries, for eviction.
    tick: u64,
}

impl ValueCache {
    /// An empty cache that holds at most `capacity` tuples.
    pub(super) fn new(capacity: usize) -> Self {
        Self {
            capacity,
            entries: HashMap::new(),
            changed: HashMap::new(),
            last_commit: HashMap::new(),
            tick: 0,
        }
    }

    /// The most tuples the cache holds.
    pub(super) const fn capacity(&self) -> usize {
        self.capacity
    }

    /// Changes the bound, evicting entries that no longer fit.
    pub(super) fn set_capacity(&mut self, capacity: usize) {
        self.capacity = capacity;
        self.shrink_to_capacity(None);
    }

    /// The value of relvar `name` as `snapshot` sees it, if the cache knows.
    pub(super) fn read(&mut self, name: &str, snapshot: &TransactionSnapshot) -> Option<Relation> {
        if !self.sees_last_commit(name, snapshot) {
            return None;
        }
        let writer = self.writer_for(name, snapshot.txn_id);
        let entry = self.entries.get_mut(name)?;
        if entry.writer != writer {
            return None;
        }
        self.tick += 1;
        entry.last_used = self.tick;
        Some(entry.value.clone())
    }

    /// Offers `value`, which a heap scan found relvar `name` to have in
    /// `snapshot`. It is kept if it is a value an entry may hold and no
    /// live writer's entry is in the way.
    pub(super) fn fill(&mut self, name: &str, snapshot: &TransactionSnapshot, value: &Relation) {
        let taken = self.entries.get(name).is_some_and(|e| e.writer.is_some());
        if taken
            || value.cardinality() > self.capacity
            || self.capacity == 0
            || !self.sees_last_commit(name, snapshot)
        {
            return;
        }
        self.tick += 1;
        let entry = Entry {
            value: value.clone(),
            writer: self.writer_for(name, snapshot.txn_id),
            last_used: self.tick,
        };
        self.entries.insert(name.to_string(), entry);
        self.shrink_to_capacity(Some(name));
    }

    /// Records that `snapshot`'s transaction is about to change relvar
    /// `name`. Must come before the change reaches the heap.
    ///
    /// The transaction becomes the entry's writer. If the entry does not
    /// hold what the transaction sees, it is dropped.
    pub(super) fn begin_change(&mut self, name: &str, snapshot: &TransactionSnapshot) {
        let txn_id = snapshot.txn_id;
        let visible = self.sees_last_commit(name, snapshot);
        let expected = self.writer_for(name, txn_id);
        if let Some(entry) = self.entries.get_mut(name) {
            if visible && entry.writer == expected {
                entry.writer = Some(txn_id);
            } else {
                self.entries.remove(name);
            }
        }
        let changed = self.changed.entry(txn_id).or_default();
        if !changed.contains(name) {
            changed.insert(name.to_string());
        }
    }

    /// Carries a change that transaction `txn_id` made to relvar `name` into
    /// the entry, if there is one: `removed` left and `added` came.
    pub(super) fn apply_change<'a>(
        &mut self,
        name: &str,
        txn_id: TransactionId,
        removed: impl IntoIterator<Item = &'a Tuple>,
        added: impl IntoIterator<Item = &'a Tuple>,
    ) {
        let Some(entry) = self.entries.get_mut(name) else {
            return;
        };
        let mut known = entry.writer == Some(txn_id);
        for tuple in removed {
            known = known && entry.value.remove(tuple);
        }
        for tuple in added {
            known = known && matches!(entry.value.insert(tuple.clone()), Ok(true));
        }
        if known {
            self.shrink_to_capacity(Some(name));
        } else {
            self.entries.remove(name);
        }
    }

    /// Drops the entry of relvar `name`: its value is no longer known.
    pub(super) fn forget(&mut self, name: &str) {
        self.entries.remove(name);
    }

    /// Transaction `txn_id` committed at `commit_lsn`. `others_live` tells
    /// whether any other transaction is live.
    pub(super) fn commit(&mut self, txn_id: TransactionId, commit_lsn: Lsn, others_live: bool) {
        for name in self.changed.remove(&txn_id).into_iter().flatten() {
            match self.entries.get_mut(&name) {
                Some(entry) if entry.writer == Some(txn_id) => entry.writer = None,
                _ => {
                    self.entries.remove(&name);
                }
            }
            self.last_commit.insert(name, commit_lsn);
        }
        if !others_live {
            // Every snapshot from now on sees every commit so far.
            self.last_commit.clear();
        }
    }

    /// Transaction `txn_id` rolled back: drops the entries that hold its
    /// changes.
    pub(super) fn abort(&mut self, txn_id: TransactionId) {
        for name in self.changed.remove(&txn_id).into_iter().flatten() {
            if self
                .entries
                .get(&name)
                .is_some_and(|entry| entry.writer == Some(txn_id))
            {
                self.entries.remove(&name);
            }
        }
    }

    /// Whether `snapshot` sees the last commit that changed relvar `name`,
    /// and so all of them.
    fn sees_last_commit(&self, name: &str, snapshot: &TransactionSnapshot) -> bool {
        self.last_commit
            .get(name)
            .is_none_or(|commit| *commit <= snapshot.snapshot_lsn)
    }

    /// The writer an entry of relvar `name` must have to hold what
    /// transaction `txn_id` sees.
    fn writer_for(&self, name: &str, txn_id: TransactionId) -> Option<TransactionId> {
        self.changed
            .get(&txn_id)
            .is_some_and(|names| names.contains(name))
            .then_some(txn_id)
    }

    /// Evicts entries, the least recently used first and `keep` last, until
    /// the rest fit.
    fn shrink_to_capacity(&mut self, keep: Option<&str>) {
        let mut held: usize = self.entries.values().map(|e| e.value.cardinality()).sum();
        while held > self.capacity {
            let victim = self
                .entries
                .iter()
                .min_by_key(|(name, entry)| (keep == Some(name.as_str()), entry.last_used))
                .map(|(name, _)| name.clone());
            let Some(entry) = victim.and_then(|name| self.entries.remove(&name)) else {
                return;
            };
            held -= entry.value.cardinality();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use relvar_core::tuple;
    use relvar_core::types::{RelationType, ScalarType, TupleType};

    fn numbers(ids: &[i64]) -> Relation {
        let heading = TupleType::new().with_attribute("id", ScalarType::Int);
        let tuples = ids.iter().map(|&id| tuple! { id: id });
        Relation::from_tuples(RelationType::new(heading), tuples).unwrap()
    }

    fn at(txn: u64, lsn: u64) -> TransactionSnapshot {
        TransactionSnapshot::new(TransactionId::new(txn), Lsn::new(lsn))
    }

    fn filled(ids: &[i64]) -> ValueCache {
        let mut cache = ValueCache::new(100);
        cache.fill("R", &at(0, 10), &numbers(ids));
        cache
    }

    fn change(cache: &mut ValueCache, by: &TransactionSnapshot, removed: &[i64], added: &[i64]) {
        cache.begin_change("R", by);
        let (removed, added) = (numbers(removed), numbers(added));
        cache.apply_change("R", by.txn_id, removed.tuples(), added.tuples());
    }

    #[test]
    fn a_filled_value_is_read_back() {
        let mut cache = filled(&[1, 2]);
        assert_eq!(cache.read("R", &at(7, 10)), Some(numbers(&[1, 2])));
        assert_eq!(cache.read("S", &at(7, 10)), None);
    }

    #[test]
    fn a_writer_reads_its_changes_and_others_do_not() {
        let mut cache = filled(&[1, 2]);
        let writer = at(5, 10);
        change(&mut cache, &writer, &[1], &[3]);
        assert_eq!(cache.read("R", &writer), Some(numbers(&[2, 3])));
        assert_eq!(cache.read("R", &at(6, 10)), None);
        // What the other reader scanned must not replace the writer's entry.
        cache.fill("R", &at(6, 10), &numbers(&[1, 2]));
        assert_eq!(cache.read("R", &writer), Some(numbers(&[2, 3])));
    }

    #[test]
    fn a_commit_publishes_the_entry_to_later_snapshots_only() {
        let mut cache = filled(&[1]);
        change(&mut cache, &at(5, 10), &[], &[2]);
        cache.commit(TransactionId::new(5), Lsn::new(20), true);
        assert_eq!(cache.read("R", &at(6, 19)), None, "taken before the commit");
        assert_eq!(cache.read("R", &at(7, 20)), Some(numbers(&[1, 2])));
        // An old snapshot's scan is not the latest committed value.
        cache.forget("R");
        cache.fill("R", &at(6, 19), &numbers(&[1]));
        assert_eq!(cache.read("R", &at(7, 20)), None);
    }

    #[test]
    fn a_rollback_drops_the_writers_entry() {
        let mut cache = filled(&[1]);
        change(&mut cache, &at(5, 10), &[], &[2]);
        cache.abort(TransactionId::new(5));
        assert_eq!(cache.read("R", &at(6, 10)), None);
    }

    #[test]
    fn a_rollback_keeps_an_entry_without_its_changes() {
        let mut cache = ValueCache::new(100);
        change(&mut cache, &at(5, 10), &[], &[2]);
        cache.fill("R", &at(6, 10), &numbers(&[1]));
        cache.abort(TransactionId::new(5));
        assert_eq!(cache.read("R", &at(6, 10)), Some(numbers(&[1])));
    }

    #[test]
    fn a_commit_the_entry_missed_drops_it() {
        let mut cache = ValueCache::new(100);
        change(&mut cache, &at(5, 10), &[], &[2]);
        // Filled by a reader that does not see transaction 5's change.
        cache.fill("R", &at(6, 10), &numbers(&[1]));
        cache.commit(TransactionId::new(5), Lsn::new(20), true);
        assert_eq!(cache.read("R", &at(7, 20)), None);
    }

    #[test]
    fn a_second_writer_drops_the_entry() {
        let mut cache = filled(&[1]);
        change(&mut cache, &at(5, 10), &[], &[2]);
        change(&mut cache, &at(6, 10), &[], &[3]);
        assert_eq!(cache.read("R", &at(5, 10)), None);
        assert_eq!(cache.read("R", &at(6, 10)), None);
    }

    #[test]
    fn a_writer_that_filled_the_entry_owns_it() {
        let mut cache = ValueCache::new(100);
        let writer = at(5, 10);
        change(&mut cache, &writer, &[], &[2]);
        cache.fill("R", &writer, &numbers(&[1, 2]));
        assert_eq!(cache.read("R", &writer), Some(numbers(&[1, 2])));
        assert_eq!(cache.read("R", &at(6, 10)), None);
    }

    #[test]
    fn a_writer_with_an_old_snapshot_drops_the_entry() {
        let mut cache = filled(&[1]);
        change(&mut cache, &at(5, 10), &[], &[2]);
        cache.commit(TransactionId::new(5), Lsn::new(20), true);
        change(&mut cache, &at(6, 10), &[], &[3]);
        assert_eq!(cache.read("R", &at(7, 20)), None);
    }

    #[test]
    fn a_change_that_does_not_fit_the_entry_drops_it() {
        for (removed, added) in [(vec![9], vec![]), (vec![], vec![1])] {
            let mut cache = filled(&[1]);
            change(&mut cache, &at(5, 10), &removed, &added);
            assert_eq!(cache.read("R", &at(5, 10)), None);
        }
    }

    #[test]
    fn the_least_recently_used_entry_is_evicted() {
        let mut cache = ValueCache::new(4);
        let reader = at(0, 10);
        cache.fill("A", &reader, &numbers(&[1, 2]));
        cache.fill("B", &reader, &numbers(&[1, 2]));
        assert!(cache.read("A", &reader).is_some());
        cache.fill("C", &reader, &numbers(&[1]));
        assert!(cache.read("A", &reader).is_some());
        assert!(cache.read("B", &reader).is_none());
        assert!(cache.read("C", &reader).is_some());
        cache.set_capacity(1);
        assert!(cache.read("A", &reader).is_none());
        assert!(cache.read("C", &reader).is_some());
    }

    #[test]
    fn a_value_over_the_capacity_is_not_kept() {
        let mut cache = ValueCache::new(1);
        cache.fill("R", &at(0, 10), &numbers(&[1, 2]));
        assert_eq!(cache.read("R", &at(0, 10)), None);
        // Nor is one that grows over it.
        cache.fill("R", &at(0, 10), &numbers(&[1]));
        change(&mut cache, &at(5, 10), &[], &[2]);
        assert_eq!(cache.read("R", &at(5, 10)), None);
        // A capacity of zero turns the cache off, empty relvars included.
        cache.set_capacity(0);
        cache.fill("R", &at(0, 10), &numbers(&[]));
        assert_eq!(cache.read("R", &at(0, 10)), None);
    }

    #[test]
    fn values_handed_out_do_not_change() {
        let mut cache = filled(&[1]);
        let before = cache.read("R", &at(5, 10)).unwrap();
        change(&mut cache, &at(5, 10), &[1], &[2]);
        assert_eq!(before, numbers(&[1]));
    }
}
