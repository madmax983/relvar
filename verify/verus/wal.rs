//! WAL truncation at checkpoint (ADR 0003): why dropping the old log keeps
//! RM Prescription 17 (a committed transaction stays committed across a
//! crash, and an uncommitted one never becomes visible).
//!
//! Two parts:
//!
//! 1. **The committed set's watermark** (`relvar-storage/src/mvcc/committed.rs`,
//!    `CommittedTxns`). Recovery used to rebuild the set of committed
//!    transactions from every Commit record in the log, so the log could
//!    never shrink. The set is now "every id below `below`, plus `above`".
//!    A quiescent checkpoint raises `below` to the next transaction id once
//!    garbage collection has removed every version that names a
//!    non-committed transaction. The truncated log starts with a checkpoint
//!    record that carries `below`, so recovery rebuilds the same answers for
//!    every version still on disk.
//! 2. **The restart protocol** (`WalManager::restart`). The new log is
//!    written under a new epoch: its one page goes to the tail slot the old
//!    log does not use, then a header with the new epoch goes to the header
//!    slot the old log does not use. A crash at any point recovers either
//!    the old log, intact, or the new one.
use vstd::prelude::*;
use crate::mvcc::{Snapshot, TxnId, visible};

verus! {

// ---------------------------------------------------------------------------
// Part 1: the committed set with a watermark.
// ---------------------------------------------------------------------------

/// `CommittedTxns`: every id below `below` committed, plus the ids in
/// `above`.
pub struct Committed {
    pub below: TxnId,
    pub above: Set<TxnId>,
}

/// `CommittedTxns::contains`.
pub open spec fn is_committed(c: Committed, t: TxnId) -> bool {
    t < c.below || c.above.contains(t)
}

/// `set` is the set the visibility rules of `mvcc.rs` read for `c`.
pub open spec fn represents(set: Set<TxnId>, c: Committed) -> bool {
    forall|t: TxnId| #[trigger] set.contains(t) == is_committed(c, t)
}

/// `CommittedTxns::insert` (a commit).
pub open spec fn insert(c: Committed, t: TxnId) -> Committed {
    Committed { below: c.below, above: c.above.insert(t) }
}

pub open spec fn max(a: TxnId, b: TxnId) -> TxnId {
    if a >= b { a } else { b }
}

/// `CommittedTxns::compact`: raise the watermark to `w` and drop the ids
/// it now covers.
pub open spec fn compact(c: Committed, w: TxnId) -> Committed {
    let b = max(c.below, w);
    Committed { below: b, above: c.above.filter(|t: TxnId| t >= b) }
}

/// A commit adds exactly its own id.
pub proof fn lemma_insert(c: Committed, t: TxnId, u: TxnId)
    ensures
        is_committed(insert(c, t), u) <==> is_committed(c, u) || u == t,
{
}

/// Compaction never forgets a commit.
pub proof fn lemma_compact_keeps_commits(c: Committed, w: TxnId, t: TxnId)
    requires
        is_committed(c, t),
    ensures
        is_committed(compact(c, w), t),
{
}

/// Compaction only adds ids below the watermark.
pub proof fn lemma_compact_adds_only_below(c: Committed, w: TxnId, t: TxnId)
    requires
        is_committed(compact(c, w), t),
        !is_committed(c, t),
    ensures
        t < w,
{
}

/// A quiescent compaction (every id the engine handed out is below `next`,
/// and so is every committed one) leaves nothing in `above`, and ids from
/// `next` on, which no transaction holds yet, stay uncommitted.
pub proof fn lemma_quiescent_compact(c: Committed, next: TxnId, t: TxnId)
    requires
        c.below <= next,
        forall|u: TxnId| #[trigger] c.above.contains(u) ==> u < next,
        t >= next,
    ensures
        compact(c, next).above == Set::<TxnId>::empty(),
        !is_committed(compact(c, next), t),
{
    assert(compact(c, next).above =~= Set::<TxnId>::empty());
}

/// One tuple version on disk, as the visibility rules see it.
pub struct Version {
    pub xmin: TxnId,
    pub xmax: Option<TxnId>,
}

/// Garbage collection with no live transaction (`gc_process_page`): a
/// version whose creator never committed is removed, and a deletion mark
/// whose deleter never committed is cleared.
pub open spec fn gc(c: Committed, v: Version) -> Option<Version> {
    if !is_committed(c, v.xmin) {
        None
    } else {
        match v.xmax {
            Some(x) => if is_committed(c, x) {
                Some(v)
            } else {
                Some(Version { xmin: v.xmin, xmax: None })
            },
            None => Some(v),
        }
    }
}

/// After that collection, every id a surviving version names is committed.
pub proof fn lemma_gc_leaves_only_committed(c: Committed, v: Version, w: Version)
    requires
        gc(c, v) == Some(w),
    ensures
        is_committed(c, w.xmin),
        w.xmax matches Some(x) ==> is_committed(c, x),
{
}

/// **Compaction is invisible.** For a version that survived the
/// collection, every snapshot sees it the same way before and after the
/// watermark is raised: both ids it names are committed either way.
pub proof fn theorem_compaction_preserves_visibility(
    s: Snapshot,
    c: Committed,
    w: TxnId,
    before: Set<TxnId>,
    after: Set<TxnId>,
    v: Version,
)
    requires
        represents(before, c),
        represents(after, compact(c, w)),
        is_committed(c, v.xmin),
        v.xmax matches Some(x) ==> is_committed(c, x),
    ensures
        visible(s, after, v.xmin, v.xmax) == visible(s, before, v.xmin, v.xmax),
{
    lemma_compact_keeps_commits(c, w, v.xmin);
    assert(before.contains(v.xmin));
    assert(after.contains(v.xmin));
    if let Some(x) = v.xmax {
        lemma_compact_keeps_commits(c, w, x);
        assert(before.contains(x));
        assert(after.contains(x));
    }
}

// --- Recovery from the log ---------------------------------------------------

/// The log records recovery reads for the committed set.
pub enum Rec {
    Commit(TxnId),
    /// `WalRecord::Checkpoint { committed_below, .. }`.
    Checkpoint(TxnId),
    /// Begin, Abort, Insert, Delete, PageWrite.
    Other,
}

/// One record's effect on the recovered set.
pub open spec fn apply(c: Committed, r: Rec) -> Committed {
    match r {
        Rec::Commit(t) => insert(c, t),
        Rec::Checkpoint(w) => Committed { below: max(c.below, w), above: c.above },
        Rec::Other => c,
    }
}

/// `recover`: the committed set a log rebuilds, record by record.
pub open spec fn recover_from(c: Committed, log: Seq<Rec>) -> Committed
    decreases log.len(),
{
    if log.len() == 0 {
        c
    } else {
        apply(recover_from(c, log.drop_last()), log.last())
    }
}

pub open spec fn empty() -> Committed {
    Committed { below: 0, above: Set::empty() }
}

pub open spec fn recover(log: Seq<Rec>) -> Committed {
    recover_from(empty(), log)
}

/// Two sets that answer alike.
pub open spec fn same(a: Committed, b: Committed) -> bool {
    forall|t: TxnId| #[trigger] is_committed(a, t) == is_committed(b, t)
}

proof fn lemma_apply_same(a: Committed, b: Committed, r: Rec)
    requires
        same(a, b),
    ensures
        same(apply(a, r), apply(b, r)),
{
    assert forall|t: TxnId| #[trigger] is_committed(apply(a, r), t) == is_committed(apply(b, r), t) by {
        assert(is_committed(a, t) == is_committed(b, t));
        match r {
            Rec::Checkpoint(w) => {
                if a.below < w || b.below < w {
                    // Below both watermarks t is committed either way;
                    // above them, the answers come from the old sets.
                    assert(is_committed(a, t) == is_committed(b, t));
                }
            },
            _ => {},
        }
    }
}

/// Records after the start replay the same way from sets that answer alike.
pub proof fn lemma_replay_same(a: Committed, b: Committed, log: Seq<Rec>)
    requires
        same(a, b),
    ensures
        same(recover_from(a, log), recover_from(b, log)),
    decreases log.len(),
{
    if log.len() > 0 {
        lemma_replay_same(a, b, log.drop_last());
        lemma_apply_same(recover_from(a, log.drop_last()), recover_from(b, log.drop_last()), log.last());
    }
}

proof fn lemma_recover_append(c: Committed, log: Seq<Rec>, more: Seq<Rec>)
    ensures
        recover_from(c, log + more) == recover_from(recover_from(c, log), more),
    decreases more.len(),
{
    if more.len() == 0 {
        assert(log + more =~= log);
    } else {
        assert((log + more).drop_last() =~= log + more.drop_last());
        assert((log + more).last() == more.last());
        lemma_recover_append(c, log, more.drop_last());
    }
}

/// **The restarted log recovers what the engine holds.** The engine
/// compacts its set at `next` and restarts the log with one checkpoint
/// record carrying `next`. Recovering that log, and any records written
/// after it, answers exactly as the engine's own set does after applying
/// the same records.
pub proof fn theorem_restart_recovers_engine_state(c: Committed, next: TxnId, after: Seq<Rec>)
    requires
        0 <= next,
        c.below <= next,
        forall|u: TxnId| #[trigger] c.above.contains(u) ==> u < next,
    ensures
        same(recover(seq![Rec::Checkpoint(next)] + after), recover_from(compact(c, next), after)),
{
    let base = seq![Rec::Checkpoint(next)];
    lemma_recover_append(empty(), base, after);
    assert(base.drop_last() =~= Seq::<Rec>::empty());
    assert(base.last() == Rec::Checkpoint(next));
    assert(recover_from(empty(), base.drop_last()) == empty());
    let start = recover(base);
    assert(start == apply(empty(), Rec::Checkpoint(next)));
    assert(start.below == next && start.above == Set::<TxnId>::empty());
    assert forall|t: TxnId| #[trigger] is_committed(start, t) == is_committed(compact(c, next), t) by {
        if t >= next {
            lemma_quiescent_compact(c, next, t);
        } else {
            assert(compact(c, next).below == next);
        }
    }
    lemma_replay_same(start, compact(c, next), after);
}

/// Recovery never lowers the watermark, so ids below a checkpoint's
/// watermark stay committed through every later record.
pub proof fn lemma_watermark_monotone(c: Committed, log: Seq<Rec>, t: TxnId)
    requires
        t < c.below,
    ensures
        is_committed(recover_from(c, log), t),
        recover_from(c, log).below >= c.below,
    decreases log.len(),
{
    if log.len() > 0 {
        lemma_watermark_monotone(c, log.drop_last(), t);
    }
}

// ---------------------------------------------------------------------------
// Part 2: the restart protocol survives a crash at every step.
// ---------------------------------------------------------------------------

/// What a device page holds, as recovery classifies it: the epoch of a
/// page that decodes (header or data page), or `None` for a blank, torn or
/// damaged page. A torn write is modelled as `None`: the CRC catches it.
pub struct Dev {
    pub page: Map<int, Option<nat>>,
}

pub open spec fn pg(d: Dev, p: int) -> Option<nat> {
    if d.page.dom().contains(p) { d.page[p] } else { None }
}

/// Writes `v` to page `p`; a torn write leaves `None`.
pub open spec fn write(d: Dev, p: int, v: Option<nat>, torn: bool) -> Dev {
    Dev { page: d.page.insert(p, if torn { None } else { v }) }
}

/// The two header slots (`HEADER_SLOTS`), the two tail slots
/// (`TAIL_SLOTS`); home pages follow.
pub open spec fn is_header(p: int) -> bool { p == 0 || p == 1 }
pub open spec fn is_tail_slot(p: int) -> bool { p == 2 || p == 3 }

/// `open_on`: the log's epoch is the highest epoch among the valid headers.
pub open spec fn chosen(d: Dev) -> Option<nat> {
    match (pg(d, 0), pg(d, 1)) {
        (Some(a), Some(b)) => Some(if a >= b { a } else { b }),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

/// Every epoch on the device is at most `e`.
pub open spec fn bounded(d: Dev, e: nat) -> bool {
    forall|p: int| #[trigger] pg(d, p) is Some ==> pg(d, p).unwrap() <= e
}

/// The old log is recovered intact: its epoch is chosen and every page it
/// is made of (`pages`: its home pages and its tail slot copy) still holds
/// it. (Recovery of a log from its own pages is ADR 0002's property, tested
/// by `crash_mid_flush_keeps_every_earlier_flush`.)
pub open spec fn old_log(d: Dev, e: nat, pages: Set<int>) -> bool {
    chosen(d) == Some(e) && forall|p: int| #[trigger] pages.contains(p) ==> pg(d, p) == Some(e)
}

/// The new log is recovered: its epoch is chosen, its one page (in tail
/// slot `f`) holds it, and no other data page does, so the log is exactly
/// the base record.
pub open spec fn new_log(d: Dev, e: nat, f: int) -> bool {
    &&& chosen(d) == Some(e)
    &&& pg(d, f) == Some(e)
    &&& forall|p: int| p != f && !is_header(p) ==> #[trigger] pg(d, p) != Some(e)
}

/// The state `restart` starts from: the old log with epoch `e` and header
/// in slot `h`, made of `pages` (none of them a header or the free tail
/// slot `f`), and no epoch above `e` anywhere on the device.
pub open spec fn start(d: Dev, e: nat, h: int, pages: Set<int>, f: int) -> bool {
    &&& is_header(h)
    &&& is_tail_slot(f)
    &&& pg(d, h) == Some(e)
    &&& old_log(d, e, pages)
    &&& forall|p: int| #[trigger] pages.contains(p) ==> !is_header(p) && p != f
    &&& bounded(d, e)
}

pub open spec fn other_header(h: int) -> int { 1 - h }

/// Step 1: the new log's page goes to the free tail slot (epoch `e + 1`).
/// A crash after it, torn or not, recovers the old log.
pub proof fn lemma_step1_crash_keeps_old(d: Dev, e: nat, h: int, pages: Set<int>, f: int, torn: bool)
    requires
        start(d, e, h, pages, f),
    ensures
        old_log(write(d, f, Some(e + 1), torn), e, pages),
{
    let d1 = write(d, f, Some(e + 1), torn);
    assert(pg(d1, 0) == pg(d, 0) && pg(d1, 1) == pg(d, 1));
    assert forall|p: int| #[trigger] pages.contains(p) implies pg(d1, p) == Some(e) by {
        assert(p != f);
    }
}

/// Step 2: the header with the new epoch goes to the other header slot.
/// Torn, the old log is recovered; written, the new one is.
pub proof fn lemma_step2(d: Dev, e: nat, h: int, pages: Set<int>, f: int, torn: bool)
    requires
        start(d, e, h, pages, f),
    ensures
        ({
            let d1 = write(d, f, Some(e + 1), false);
            let d2 = write(d1, other_header(h), Some(e + 1), torn);
            &&& torn ==> old_log(d2, e, pages)
            &&& !torn ==> new_log(d2, e + 1, f)
            &&& bounded(d2, e + 1)
        }),
{
    let d1 = write(d, f, Some(e + 1), false);
    let g = other_header(h);
    let d2 = write(d1, g, Some(e + 1), torn);
    assert(pg(d2, h) == Some(e));
    if torn {
        assert(pg(d2, g) == None::<nat>);
        if h == 0 {
            assert(chosen(d2) == Some(e));
        } else {
            assert(chosen(d2) == Some(e));
        }
        assert forall|p: int| #[trigger] pages.contains(p) implies pg(d2, p) == Some(e) by {
            assert(p != f && p != g);
        }
    } else {
        assert(pg(d2, g) == Some(e + 1));
        if h == 0 {
            assert(chosen(d2) == Some(e + 1));
        } else {
            assert(chosen(d2) == Some(e + 1));
        }
        assert(pg(d2, f) == Some(e + 1));
        assert forall|p: int| p != f && !is_header(p) implies #[trigger] pg(d2, p) != Some(e + 1) by {
            assert(p != g);
            assert(pg(d2, p) == pg(d, p));
        }
    }
    assert forall|p: int| #[trigger] pg(d2, p) is Some implies pg(d2, p).unwrap() <= e + 1 by {
        if p != f && p != g {
            assert(pg(d2, p) == pg(d, p));
        }
    }
}

/// Step 3: the old log's pages are reclaimed (zeroed, or cut off the end
/// of the device). Each write may tear. The new log survives every one of
/// them, so a crash anywhere in this step recovers it.
pub proof fn lemma_step3_reclaim_keeps_new(d: Dev, e: nat, f: int, p: int, torn: bool)
    requires
        new_log(d, e, f),
        !is_header(p),
        p != f,
    ensures
        new_log(write(d, p, None, torn), e, f),
{
    let d3 = write(d, p, None, torn);
    assert(pg(d3, 0) == pg(d, 0) && pg(d3, 1) == pg(d, 1));
    assert(pg(d3, f) == pg(d, f));
    assert forall|q: int| q != f && !is_header(q) implies #[trigger] pg(d3, q) != Some(e) by {
        if q != p {
            assert(pg(d3, q) == pg(d, q));
        }
    }
}

/// After a restart, the device again satisfies `start` for the next
/// restart: the new log (epoch `e + 1`, header in the other slot, made of
/// the tail slot `f`, the other tail slot free) and no higher epoch. So
/// restarts can repeat forever.
pub proof fn lemma_restart_repeats(d: Dev, e: nat, h: int, pages: Set<int>, f: int)
    requires
        start(d, e, h, pages, f),
    ensures
        ({
            let d2 = write(write(d, f, Some(e + 1), false), other_header(h), Some(e + 1), false);
            start(d2, e + 1, other_header(h), set![f], 5 - f)
        }),
{
    lemma_step2(d, e, h, pages, f, false);
    let d2 = write(write(d, f, Some(e + 1), false), other_header(h), Some(e + 1), false);
    assert(old_log(d2, e + 1, set![f]));
}

} // verus!
