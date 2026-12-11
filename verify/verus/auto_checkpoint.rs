//! Automatic checkpointing by WAL size (ADR 0004): when the engine may
//! truncate the log on its own, and the bound that gives.
//!
//! The engine runs `AutoCheckpoint::is_due`
//! (`relvar-storage/src/persistent_engine/auto_checkpoint.rs`) at the end
//! of every transaction, whatever its outcome, and runs a checkpoint when
//! it says so. A checkpoint with no live transaction cuts the log back to
//! one record (`base` bytes); with one live it only appends (ADR 0003).
//!
//! What this proves:
//!
//! - `lemma_due_only_when_quiescent`: an automatic checkpoint never runs
//!   while a transaction is live, so it always truncates, and never drops
//!   a record recovery would need for a live transaction (the safety of
//!   that truncation is `wal.rs`, `theorem_restart_recovers_engine_state`).
//! - `lemma_disabled_never_due`: with the policy off, only a manual
//!   checkpoint shrinks the log.
//! - `lemma_not_due_below_threshold`: no checkpoint below the threshold.
//! - `theorem_end_bounds_the_log`: every transaction end that leaves the
//!   engine quiescent leaves the log below the threshold or at one record,
//!   whatever the log held before (so this also holds after a reopen).
//! - `theorem_bounded_is_invariant` / `theorem_run_stays_bounded`: from a
//!   bounded state, every operation sequence (begin, write, end, manual
//!   checkpoint) keeps every quiescent state bounded.
use vstd::prelude::*;

verus! {

/// `AutoCheckpoint`.
pub enum Policy {
    Disabled,
    /// The threshold, in bytes of durable log. Positive (`NonZeroU64`).
    AtWalBytes(nat),
}

/// `AutoCheckpoint::is_due(wal_bytes, live_txns)`.
pub open spec fn is_due(p: Policy, log: nat, live: nat) -> bool {
    match p {
        Policy::Disabled => false,
        Policy::AtWalBytes(t) => live == 0 && log >= t,
    }
}

/// The engine state the policy reads: log size, live transactions, the
/// size of the one record a truncation leaves, and the policy.
pub struct Engine {
    pub log: nat,
    pub live: nat,
    pub base: nat,
    pub policy: Policy,
}

/// `PersistentEngine::checkpoint`: quiescent truncates to one record;
/// otherwise a checkpoint record of `k` bytes is appended.
pub open spec fn checkpoint(e: Engine, k: nat) -> Engine {
    if e.live == 0 {
        Engine { log: e.base, ..e }
    } else {
        Engine { log: e.log + k, ..e }
    }
}

/// `PersistentEngine::auto_checkpoint_if_due`. A failed checkpoint leaves
/// the log as it was; the model takes the successful run, and a failure is
/// the same as the next end finding it still due.
pub open spec fn auto(e: Engine) -> Engine {
    if is_due(e.policy, e.log, e.live) { checkpoint(e, 0) } else { e }
}

/// The engine's operations, each with the bytes it appends to the log.
pub enum Op {
    /// `begin_transaction`: a Begin record.
    Begin(nat),
    /// A write inside a transaction: Insert/Delete records.
    Write(nat),
    /// `commit_transaction` / `rollback_transaction` (or a failed
    /// autocommit): a Commit or Abort record, then the automatic check.
    End(nat),
    /// A manual `checkpoint`.
    Checkpoint(nat),
    /// `set_auto_checkpoint`.
    SetPolicy(Policy),
}

/// One operation, or `None` where the engine refuses it (no transaction
/// to write in or end).
pub open spec fn step(e: Engine, op: Op) -> Option<Engine> {
    match op {
        Op::Begin(k) => Some(Engine { log: e.log + k, live: e.live + 1, ..e }),
        Op::Write(k) => if e.live > 0 { Some(Engine { log: e.log + k, ..e }) } else { None },
        Op::End(k) => if e.live > 0 {
            Some(auto(Engine { log: e.log + k, live: (e.live - 1) as nat, ..e }))
        } else {
            None
        },
        Op::Checkpoint(k) => Some(checkpoint(e, k)),
        Op::SetPolicy(p) => Some(Engine { policy: p, ..e }),
    }
}

/// Runs `ops` from `e`; `None` once one is refused.
pub open spec fn run(e: Engine, ops: Seq<Op>) -> Option<Engine>
    decreases ops.len(),
{
    if ops.len() == 0 {
        Some(e)
    } else {
        match step(e, ops[0]) {
            Some(next) => run(next, ops.subrange(1, ops.len() as int)),
            None => None,
        }
    }
}

/// The log is below the threshold or is the one record a truncation
/// leaves.
pub open spec fn within(e: Engine) -> bool {
    match e.policy {
        Policy::Disabled => true,
        Policy::AtWalBytes(t) => e.log < t || e.log == e.base,
    }
}

/// The bound the policy keeps: whenever no transaction is live, the log
/// is within it.
pub open spec fn bounded(e: Engine) -> bool {
    e.live == 0 ==> within(e)
}

pub proof fn lemma_due_only_when_quiescent(p: Policy, log: nat, live: nat)
    requires
        is_due(p, log, live),
    ensures
        live == 0,
{
}

pub proof fn lemma_disabled_never_due(log: nat, live: nat)
    ensures
        !is_due(Policy::Disabled, log, live),
{
}

pub proof fn lemma_not_due_below_threshold(t: nat, log: nat, live: nat)
    requires
        log < t,
    ensures
        !is_due(Policy::AtWalBytes(t), log, live),
{
}

/// An automatic checkpoint always truncates: it runs only when quiescent.
pub proof fn lemma_auto_truncates(e: Engine)
    requires
        is_due(e.policy, e.log, e.live),
    ensures
        auto(e).log == e.base,
        auto(e).live == 0,
{
}

/// The automatic check never changes the live transactions or the policy.
pub proof fn lemma_auto_frame(e: Engine)
    ensures
        auto(e).live == e.live,
        auto(e).policy == e.policy,
        auto(e).base == e.base,
{
}

/// Every transaction end that leaves the engine quiescent leaves the log
/// within the bound, whatever the log held before.
pub proof fn theorem_end_bounds_the_log(e: Engine, k: nat)
    requires
        e.live == 1,
    ensures
        step(e, Op::End(k)) is Some,
        within(step(e, Op::End(k))->Some_0),
        step(e, Op::End(k))->Some_0.live == 0,
{
}

/// A manual checkpoint when quiescent also leaves the log within the
/// bound, under every policy.
pub proof fn theorem_quiescent_checkpoint_bounds_the_log(e: Engine, k: nat)
    requires
        e.live == 0,
    ensures
        within(checkpoint(e, k)),
{
}

/// Every operation but `SetPolicy` keeps `bounded`. (`SetPolicy` can
/// lower the threshold under a log that is already larger; the next end
/// restores the bound, by `theorem_end_bounds_the_log`.)
pub proof fn theorem_bounded_is_invariant(e: Engine, op: Op)
    requires
        bounded(e),
        !(op is SetPolicy),
        step(e, op) is Some,
    ensures
        bounded(step(e, op)->Some_0),
{
}

/// No operation but a checkpoint (manual or automatic) shrinks the log.
pub proof fn lemma_only_checkpoints_shrink(e: Engine, op: Op)
    requires
        step(e, op) is Some,
        step(e, op)->Some_0.log < e.log,
    ensures
        op is End || op is Checkpoint,
{
}

/// From a bounded state, every run of operations that never changes the
/// policy ends bounded.
pub proof fn theorem_run_stays_bounded(e: Engine, ops: Seq<Op>)
    requires
        bounded(e),
        forall|i: int| 0 <= i < ops.len() ==> !(#[trigger] ops[i] is SetPolicy),
        run(e, ops) is Some,
    ensures
        bounded(run(e, ops)->Some_0),
    decreases ops.len(),
{
    if ops.len() > 0 {
        assert(!(ops[0] is SetPolicy));
        let next = step(e, ops[0])->Some_0;
        theorem_bounded_is_invariant(e, ops[0]);
        let rest = ops.subrange(1, ops.len() as int);
        assert forall|i: int| 0 <= i < rest.len() implies !(#[trigger] rest[i] is SetPolicy) by {
            assert(rest[i] == ops[i + 1]);
        }
        theorem_run_stays_bounded(next, rest);
    }
}

} // verus!
