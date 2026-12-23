//! Commit by the log alone, and redo at recovery (ADR 0011).
//!
//! A commit flushes the log and nothing else, so a crash may leave a heap
//! with any part of the changes made since the last checkpoint, page by
//! page. Recovery first undoes what uncommitted transactions left
//! (`HeapFile::undo_uncommitted_versions`), then redoes the net committed
//! change of every tuple the log names
//! (`relvar-storage/src/storage/heap/redo.rs`).
//!
//! Tuples are independent (a log record, an undo and a redo each name one
//! tuple value), so the model is one tuple of one relation: the versions of
//! it the heap holds, and its committed changes in log order.
//!
//! What this proves:
//!
//! - `lemma_undo_keeps_committed`: undo changes no version's standing: the
//!   versions that are live by committed transactions are the same before
//!   and after it, and afterwards only committed ids are left.
//! - `theorem_redo_decides_presence`: whatever part of the changes reached
//!   the heap, after redo the tuple has exactly one live version when its
//!   last committed change is an insert and none when it is a delete.
//! - `theorem_redo_idempotent`: redo of a redone heap changes nothing, so a
//!   crash during recovery, or a second recovery, is harmless.
//! - `lemma_compensated_statement_is_invisible`: a statement that fails half
//!   way logs the opposite of each change it logged; the net change is as if
//!   it had never run.
//! - `theorem_no_id_reuse`: with the log made durable before any heap page
//!   carrying its ids, an engine that restarts above every id in the log
//!   never hands out an id that is on a heap page.
//!
//! `dst.rs` runs the real engine through these steps with pages of live
//! transactions on disk, lost writes, torn writes and failed flushes.
use vstd::prelude::*;

verus! {

pub type TxnId = nat;

/// One stored version of the tuple.
pub struct Version {
    pub xmin: TxnId,
    pub xmax: Option<TxnId>,
}

/// One committed change of the tuple, in log order.
pub struct Change {
    pub txn: TxnId,
    pub present: bool,
}

/// A version counts as the tuple being in the relation: its creator
/// committed and no committed transaction deleted it.
pub open spec fn live(v: Version, committed: Set<TxnId>) -> bool {
    committed.contains(v.xmin) && !(v.xmax is Some && committed.contains(v.xmax->0))
}

pub open spec fn live_count(h: Seq<Version>, committed: Set<TxnId>) -> nat
    decreases h.len(),
{
    if h.len() == 0 {
        0
    } else {
        live_count(h.drop_last(), committed) + if live(h.last(), committed) { 1nat } else { 0nat }
    }
}

// ----- Undo -----

/// Undo of one version: gone if its creator did not commit, and without the
/// mark of a deleter that did not commit.
pub open spec fn undo_version(v: Version, committed: Set<TxnId>) -> Option<Version> {
    if !committed.contains(v.xmin) {
        None
    } else if v.xmax is Some && !committed.contains(v.xmax->0) {
        Some(Version { xmax: None, ..v })
    } else {
        Some(v)
    }
}

pub open spec fn undo(h: Seq<Version>, committed: Set<TxnId>) -> Seq<Version>
    decreases h.len(),
{
    if h.len() == 0 {
        h
    } else {
        match undo_version(h.last(), committed) {
            Some(v) => undo(h.drop_last(), committed).push(v),
            None => undo(h.drop_last(), committed),
        }
    }
}

/// Only committed ids are left on the heap.
pub open spec fn settled(h: Seq<Version>, committed: Set<TxnId>) -> bool {
    forall|i: int| 0 <= i < h.len() ==> {
        &&& committed.contains((#[trigger] h[i]).xmin)
        &&& h[i].xmax is Some ==> committed.contains(h[i].xmax->0)
    }
}

pub proof fn lemma_undo_keeps_committed(h: Seq<Version>, committed: Set<TxnId>)
    ensures
        live_count(undo(h, committed), committed) == live_count(h, committed),
        settled(undo(h, committed), committed),
    decreases h.len(),
{
    if h.len() > 0 {
        lemma_undo_keeps_committed(h.drop_last(), committed);
        let before = undo(h.drop_last(), committed);
        match undo_version(h.last(), committed) {
            Some(v) => {
                assert(before.push(v).drop_last() =~= before);
                assert(live(v, committed) == live(h.last(), committed));
            },
            None => {},
        }
    }
}

// ----- Redo -----

/// Marks live versions deleted by `txn`, all but the first `keep` of them.
/// (`HeapFile::redo` skips the first when the tuple is to stay.)
pub open spec fn mark_after(h: Seq<Version>, committed: Set<TxnId>, keep: nat, txn: TxnId) -> Seq<Version>
    decreases h.len(),
{
    if h.len() == 0 {
        h
    } else {
        let rest = mark_after(h.drop_last(), committed, keep, txn);
        let v = h.last();
        if live(v, committed) && live_count(h.drop_last(), committed) >= keep {
            rest.push(Version { xmax: Some(txn), ..v })
        } else {
            rest.push(v)
        }
    }
}

pub open spec fn min(a: nat, b: nat) -> nat {
    if a <= b { a } else { b }
}

pub proof fn lemma_mark_after(h: Seq<Version>, committed: Set<TxnId>, keep: nat, txn: TxnId)
    requires
        committed.contains(txn),
    ensures
        live_count(mark_after(h, committed, keep, txn), committed) == min(keep, live_count(h, committed)),
        live_count(h, committed) <= keep ==> mark_after(h, committed, keep, txn) == h,
    decreases h.len(),
{
    if h.len() > 0 {
        lemma_mark_after(h.drop_last(), committed, keep, txn);
        let rest = mark_after(h.drop_last(), committed, keep, txn);
        let all = mark_after(h, committed, keep, txn);
        assert(all.drop_last() =~= rest);
        if live_count(h, committed) <= keep {
            assert(all =~= h);
        }
    } else {
        assert(mark_after(h, committed, keep, txn) =~= h);
    }
}

/// `HeapFile::redo` for the tuple's last committed change `last`.
pub open spec fn redo(h: Seq<Version>, committed: Set<TxnId>, last: Change) -> Seq<Version> {
    if last.present {
        if live_count(h, committed) == 0 {
            h.push(Version { xmin: last.txn, xmax: None })
        } else {
            mark_after(h, committed, 1, last.txn)
        }
    } else {
        mark_after(h, committed, 0, last.txn)
    }
}

/// `h` is arbitrary: nothing is assumed about which changes reached it.
pub proof fn theorem_redo_decides_presence(h: Seq<Version>, committed: Set<TxnId>, log: Seq<Change>)
    requires
        log.len() > 0,
        committed.contains(log.last().txn),
    ensures
        live_count(redo(h, committed, log.last()), committed) == if log.last().present { 1nat } else { 0nat },
{
    let last = log.last();
    if last.present && live_count(h, committed) == 0 {
        let v = Version { xmin: last.txn, xmax: None };
        assert(h.push(v).drop_last() =~= h);
    } else {
        lemma_mark_after(h, committed, if last.present { 1 } else { 0 }, last.txn);
    }
}

pub proof fn theorem_redo_idempotent(h: Seq<Version>, committed: Set<TxnId>, last: Change)
    requires
        committed.contains(last.txn),
    ensures
        redo(redo(h, committed, last), committed, last) == redo(h, committed, last),
{
    theorem_redo_decides_presence(h, committed, seq![last]);
    assert(seq![last].last() == last);
    let once = redo(h, committed, last);
    lemma_mark_after(once, committed, if last.present { 1 } else { 0 }, last.txn);
}

// ----- Net changes -----

/// Whether the relation has the tuple after `log`, having had it (`base`)
/// at the checkpoint before.
pub open spec fn present_after(base: bool, log: Seq<Change>) -> bool {
    if log.len() == 0 { base } else { log.last().present }
}

/// A statement changes a tuple only when that changes its presence (an
/// insert of a present tuple and a delete of an absent one are no-ops and
/// log nothing). So the opposite record restores the presence the statement
/// found.
pub proof fn lemma_compensated_statement_is_invisible(base: bool, log: Seq<Change>, txn: TxnId)
    ensures
        ({
            let was = present_after(base, log);
            let logged = log.push(Change { txn, present: !was });
            present_after(base, logged.push(Change { txn, present: was })) == was
        }),
{
}

// ----- Transaction ids -----

/// The durable state an id can be in: a durable log record names it, or a
/// heap page on disk carries it. `next` is the running engine's next id.
pub struct Ids {
    pub logged: Set<TxnId>,
    pub buffered: Set<TxnId>,
    pub on_heap: Set<TxnId>,
    pub next: TxnId,
}

pub open spec fn ids_inv(s: Ids) -> bool {
    &&& s.on_heap.subset_of(s.logged)
    &&& forall|t: TxnId| #[trigger] s.logged.contains(t) ==> t < s.next
    &&& forall|t: TxnId| #[trigger] s.buffered.contains(t) ==> t < s.next
}

/// `log_change`: the id's Begin and change records are appended, unflushed.
pub open spec fn log_change(s: Ids, t: TxnId) -> Ids {
    Ids { buffered: s.buffered.insert(t), ..s }
}

pub open spec fn begin(s: Ids) -> Ids {
    Ids { next: s.next + 1, ..s }
}

pub open spec fn flush_log(s: Ids) -> Ids {
    Ids { logged: s.logged.union(s.buffered), buffered: Set::empty(), ..s }
}

/// `make_room`: flush the log, then let pages with any logged id out.
pub open spec fn write_back(s: Ids, pages: Set<TxnId>) -> Ids {
    let s = flush_log(s);
    Ids { on_heap: s.on_heap.union(pages), ..s }
}

/// A crash loses the unflushed log; the reopened engine starts at `next`,
/// above every id its log names.
pub open spec fn restart(s: Ids, next: TxnId) -> Ids {
    Ids { buffered: Set::empty(), next, ..s }
}

pub proof fn lemma_id_steps(s: Ids, t: TxnId, pages: Set<TxnId>, next: TxnId)
    requires
        ids_inv(s),
        t < s.next,
        pages.subset_of(s.logged.union(s.buffered)),
        forall|u: TxnId| #[trigger] s.logged.contains(u) ==> u < next,
    ensures
        ids_inv(begin(s)),
        ids_inv(log_change(s, t)),
        ids_inv(flush_log(s)),
        ids_inv(write_back(s, pages)),
        ids_inv(restart(s, next)),
{
}

pub proof fn theorem_no_id_reuse(s: Ids)
    requires
        ids_inv(s),
    ensures
        !s.on_heap.contains(s.next),
{
    if s.on_heap.contains(s.next) {
        assert(s.logged.contains(s.next));
    }
}

} // verus!
