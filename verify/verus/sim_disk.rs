//! The simulated disk of deterministic simulation testing (ADR 0007):
//! what a crash may and may not do to a block device.
//!
//! `relvar-storage/src/sim/disk.rs` (`SimDisk`) runs this model: a disk is
//! the medium (`durable`) plus the operations the OS accepted but has not
//! flushed (`pending`). Reads see `durable` with `pending` applied in
//! order. A flush applies them to the medium. A crash gives each pending
//! operation a fate: lost, kept, or (a write) torn into some other image.
//! `sim::tests::disk_refines_the_spec_on_random_histories` checks the
//! runtime disk against this model on random histories.
//!
//! The DST harness (`relvar-storage/tests/dst.rs`) is only as strong as
//! this disk is faithful, and only as sound as it is not too cruel. What
//! this proves:
//!
//! - `lemma_read_your_write`: a read sees the last write, flushed or not.
//! - `theorem_flush_makes_durable`: after a flush, every crash leaves
//!   exactly what reads showed (the durability the WAL's commit point and
//!   the heap sync at commit rely on).
//! - `theorem_crash_touches_only_pending`: a crash, whatever the fates,
//!   changes no page that no operation since the last flush touched. Torn
//!   and lost writes are confined to what was in flight.
//! - `lemma_crash_keeping_all_is_a_flush` / `lemma_crash_losing_all_is_a_rollback`:
//!   the two extreme crashes are the flushed disk and the medium.
//! - `lemma_crash_leaves_nothing_pending` / `theorem_crash_is_idempotent`:
//!   after a crash nothing is in flight, so a crash during recovery,
//!   before recovery writes anything, changes nothing more.
use vstd::prelude::*;

verus! {

/// A page image, abstractly. A torn write leaves some image the device
/// never received whole; the runtime builds it sector by sector.
pub type Image = int;

/// An operation the OS accepted: `write_page` or `truncate`.
pub enum Op {
    Write(nat, Image),
    Truncate(nat),
}

/// `SimDisk`: the medium and the unflushed operations.
pub struct Disk {
    pub durable: Map<nat, Image>,
    pub pending: Seq<Op>,
}

/// One operation on a page map, as `disk::apply` does it.
pub open spec fn apply_op(m: Map<nat, Image>, op: Op) -> Map<nat, Image> {
    match op {
        Op::Write(p, v) => m.insert(p, v),
        Op::Truncate(n) => cut(m, n),
    }
}

/// The pages below `n` (`Vec::truncate`).
pub open spec fn cut(m: Map<nat, Image>, n: nat) -> Map<nat, Image> {
    m.restrict(m.dom().filter(|k: nat| k < n))
}

/// Operations applied in order.
pub open spec fn apply_all(m: Map<nat, Image>, ops: Seq<Op>) -> Map<nat, Image>
    decreases ops.len(),
{
    if ops.len() == 0 {
        m
    } else {
        apply_op(apply_all(m, ops.drop_last()), ops.last())
    }
}

/// What reads see (`SimDisk::current`).
pub open spec fn current(d: Disk) -> Map<nat, Image> {
    apply_all(d.durable, d.pending)
}

/// `SimDisk::read`: an unwritten page reads as zeros.
pub open spec fn read(d: Disk, p: nat) -> Image {
    if current(d).contains_key(p) { current(d)[p] } else { 0 }
}

/// A page of the medium.
pub open spec fn read_durable(d: Disk, p: nat) -> Image {
    if d.durable.contains_key(p) { d.durable[p] } else { 0 }
}

/// `SimDisk::write`.
pub open spec fn write(d: Disk, p: nat, v: Image) -> Disk {
    Disk { durable: d.durable, pending: d.pending.push(Op::Write(p, v)) }
}

/// `SimDisk::truncate`.
pub open spec fn truncate(d: Disk, n: nat) -> Disk {
    Disk { durable: d.durable, pending: d.pending.push(Op::Truncate(n)) }
}

/// `SimDisk::flush`.
pub open spec fn flush(d: Disk) -> Disk {
    Disk { durable: current(d), pending: Seq::empty() }
}

/// What a crash does to one pending operation.
pub enum Fate {
    Lost,
    Kept,
    /// A write reaches the medium as this image instead.
    Torn(Image),
}

/// The operation that reaches the medium, if any.
pub open spec fn survive(op: Op, f: Fate) -> Option<Op> {
    match f {
        Fate::Lost => None,
        Fate::Kept => Some(op),
        Fate::Torn(v) => match op {
            Op::Write(p, _) => Some(Op::Write(p, v)),
            Op::Truncate(n) => Some(Op::Truncate(n)),
        },
    }
}

/// The pending operations that reach the medium, in order.
pub open spec fn crash_ops(ops: Seq<Op>, fates: Seq<Fate>) -> Seq<Op>
    recommends fates.len() == ops.len(),
    decreases ops.len(),
{
    if ops.len() == 0 || fates.len() == 0 {
        Seq::empty()
    } else {
        let rest = crash_ops(ops.drop_last(), fates.drop_last());
        match survive(ops.last(), fates.last()) {
            Some(op) => rest.push(op),
            None => rest,
        }
    }
}

/// `SimDisk::crash`: the surviving operations reach the medium, the rest
/// vanish, and reads restart from the medium.
pub open spec fn crash(d: Disk, fates: Seq<Fate>) -> Disk {
    Disk { durable: apply_all(d.durable, crash_ops(d.pending, fates)), pending: Seq::empty() }
}

/// Does `op` change what page `p` reads?
pub open spec fn touches(op: Op, p: nat) -> bool {
    match op {
        Op::Write(q, _) => q == p,
        Op::Truncate(n) => p >= n,
    }
}

/// Does any of `ops` touch page `p`?
pub open spec fn touches_any(ops: Seq<Op>, p: nat) -> bool
    decreases ops.len(),
{
    if ops.len() == 0 {
        false
    } else {
        touches_any(ops.drop_last(), p) || touches(ops.last(), p)
    }
}

/// Page `p` of a map, zero when absent.
pub open spec fn at(m: Map<nat, Image>, p: nat) -> Image {
    if m.contains_key(p) { m[p] } else { 0 }
}

pub proof fn lemma_push_drop_last<A>(s: Seq<A>, a: A)
    ensures
        s.push(a).drop_last() == s,
        s.push(a).last() == a,
        s.push(a).len() == s.len() + 1,
{
    assert(s.push(a).drop_last() =~= s);
}

/// A read sees the last write, flushed or not.
pub proof fn lemma_read_your_write(d: Disk, p: nat, v: Image)
    ensures
        read(write(d, p, v), p) == v,
{
    lemma_push_drop_last(d.pending, Op::Write(p, v));
}

/// A truncation makes every page at or past the count read as zeros.
pub proof fn lemma_truncate_zeroes(d: Disk, n: nat, p: nat)
    requires
        p >= n,
    ensures
        read(truncate(d, n), p) == 0,
{
    lemma_push_drop_last(d.pending, Op::Truncate(n));
    let before = current(d);
    let after = cut(before, n);
    assert(!after.contains_key(p));
}

/// Applying no operations changes nothing.
pub proof fn lemma_apply_none(m: Map<nat, Image>)
    ensures
        apply_all(m, Seq::empty()) == m,
{
}

/// After a flush, every crash leaves exactly what reads showed.
pub proof fn theorem_flush_makes_durable(d: Disk, fates: Seq<Fate>)
    ensures
        current(crash(flush(d), fates)) == current(d),
        current(flush(d)) == current(d),
{
    let f = flush(d);
    assert(crash_ops(f.pending, fates) == Seq::<Op>::empty());
    lemma_apply_none(f.durable);
    lemma_apply_none(current(d));
}

/// Operations that do not touch `p` leave it as it was.
pub proof fn lemma_untouched_unchanged(m: Map<nat, Image>, ops: Seq<Op>, p: nat)
    requires
        !touches_any(ops, p),
    ensures
        apply_all(m, ops).contains_key(p) == m.contains_key(p),
        at(apply_all(m, ops), p) == at(m, p),
    decreases ops.len(),
{
    if ops.len() > 0 {
        lemma_untouched_unchanged(m, ops.drop_last(), p);
        let prev = apply_all(m, ops.drop_last());
        match ops.last() {
            Op::Write(q, v) => {
                assert(q != p);
                assert(prev.insert(q, v).contains_key(p) == prev.contains_key(p));
            },
            Op::Truncate(n) => {
                assert(p < n);
                let kept = cut(prev, n);
                assert(kept.contains_key(p) == prev.contains_key(p));
            },
        }
    }
}

/// What survives a crash touches only pages the pending operations
/// touched.
pub proof fn lemma_crash_ops_touch_less(ops: Seq<Op>, fates: Seq<Fate>, p: nat)
    requires
        !touches_any(ops, p),
    ensures
        !touches_any(crash_ops(ops, fates), p),
    decreases ops.len(),
{
    if ops.len() > 0 && fates.len() > 0 {
        lemma_crash_ops_touch_less(ops.drop_last(), fates.drop_last(), p);
        let rest = crash_ops(ops.drop_last(), fates.drop_last());
        match survive(ops.last(), fates.last()) {
            Some(op) => {
                lemma_push_drop_last(rest, op);
                assert(!touches(op, p));
            },
            None => {},
        }
    }
}

/// A crash, whatever the fates, changes no page that no operation since
/// the last flush touched: the page reads as it did before the crash, and
/// as the medium held it.
pub proof fn theorem_crash_touches_only_pending(d: Disk, fates: Seq<Fate>, p: nat)
    requires
        !touches_any(d.pending, p),
    ensures
        read(crash(d, fates), p) == read(d, p),
        read(crash(d, fates), p) == read_durable(d, p),
{
    let survivors = crash_ops(d.pending, fates);
    lemma_crash_ops_touch_less(d.pending, fates, p);
    lemma_untouched_unchanged(d.durable, survivors, p);
    lemma_untouched_unchanged(d.durable, d.pending, p);
    let after = crash(d, fates);
    lemma_apply_none(after.durable);
}

/// Every fate `Kept`.
pub open spec fn all_kept(fates: Seq<Fate>) -> bool {
    forall|i: int| 0 <= i < fates.len() ==> #[trigger] fates[i] == Fate::Kept
}

/// Every fate `Lost`.
pub open spec fn all_lost(fates: Seq<Fate>) -> bool {
    forall|i: int| 0 <= i < fates.len() ==> #[trigger] fates[i] == Fate::Lost
}

pub proof fn lemma_crash_ops_keep_all(ops: Seq<Op>, fates: Seq<Fate>)
    requires
        fates.len() == ops.len(),
        all_kept(fates),
    ensures
        crash_ops(ops, fates) == ops,
    decreases ops.len(),
{
    if ops.len() > 0 {
        assert(all_kept(fates.drop_last()));
        lemma_crash_ops_keep_all(ops.drop_last(), fates.drop_last());
        assert(fates.last() == Fate::Kept);
        assert(ops.drop_last().push(ops.last()) =~= ops);
    }
}

pub proof fn lemma_crash_ops_lose_all(ops: Seq<Op>, fates: Seq<Fate>)
    requires
        fates.len() == ops.len(),
        all_lost(fates),
    ensures
        crash_ops(ops, fates) == Seq::<Op>::empty(),
    decreases ops.len(),
{
    if ops.len() > 0 {
        assert(all_lost(fates.drop_last()));
        lemma_crash_ops_lose_all(ops.drop_last(), fates.drop_last());
        assert(fates.last() == Fate::Lost);
    }
}

/// A crash that keeps every pending operation is a flush.
pub proof fn lemma_crash_keeping_all_is_a_flush(d: Disk, fates: Seq<Fate>)
    requires
        fates.len() == d.pending.len(),
        all_kept(fates),
    ensures
        crash(d, fates) == flush(d),
{
    lemma_crash_ops_keep_all(d.pending, fates);
}

/// A crash that loses every pending operation leaves the medium as it was.
pub proof fn lemma_crash_losing_all_is_a_rollback(d: Disk, fates: Seq<Fate>)
    requires
        fates.len() == d.pending.len(),
        all_lost(fates),
    ensures
        crash(d, fates).durable == d.durable,
        current(crash(d, fates)) == d.durable,
{
    lemma_crash_ops_lose_all(d.pending, fates);
    lemma_apply_none(d.durable);
}

/// After a crash nothing is in flight, and reads show the medium.
pub proof fn lemma_crash_leaves_nothing_pending(d: Disk, fates: Seq<Fate>)
    ensures
        crash(d, fates).pending.len() == 0,
        current(crash(d, fates)) == crash(d, fates).durable,
{
    lemma_apply_none(crash(d, fates).durable);
}

/// A second crash before anything is written changes nothing: the
/// harness's crash during recovery only loses what recovery itself wrote.
pub proof fn theorem_crash_is_idempotent(d: Disk, fates: Seq<Fate>, again: Seq<Fate>)
    ensures
        crash(crash(d, fates), again) == crash(d, fates),
{
    let once = crash(d, fates);
    assert(crash_ops(once.pending, again) == Seq::<Op>::empty());
    lemma_apply_none(once.durable);
    assert(crash(once, again).pending =~= once.pending);
}

} // verus!
