//! Relvar values kept in memory between statements (ADR 0013,
//! `relvar-storage/src/persistent_engine/value_cache.rs`).
//!
//! The model is one relvar: its latest committed value, the position of the
//! last commit that changed it, the change each live transaction has made to
//! it, and the cache entry. The steps transcribe the runtime's:
//! `begin_change` followed by `apply_change` (`write`), `commit`, `abort`,
//! `fill` and `forget`.
//!
//! - `theorem_steps_preserve_inv`: every step keeps the entry equal to the
//!   committed value plus its writer's change.
//! - `theorem_hit_is_the_value`: under that invariant, a read the cache
//!   answers returns exactly what the reader's snapshot sees, so the cache
//!   cannot be observed.
//!
//! What a snapshot sees is defined in `mvcc.rs`. Here it is the committed
//! value at the snapshot plus the reader's own change, and `faithful` says
//! the one fact used: a snapshot that sees the last commit sees the latest
//! committed value. `persistent_engine/tests/value_cache.rs` compares the
//! runtime with heap scans on random interleavings.
use vstd::prelude::*;
use crate::model::*;
use crate::mvcc::TxnId;

verus! {

/// The change one transaction made: tuples removed and tuples added.
pub struct Change {
    pub removed: Set<Tuple>,
    pub added: Set<Tuple>,
}

/// `v` after the change.
pub open spec fn changed(v: Set<Tuple>, c: Change) -> Set<Tuple> {
    v.difference(c.removed).union(c.added)
}

/// A cached value and the live transaction whose change it includes.
pub struct Entry {
    pub value: Set<Tuple>,
    pub writer: Option<TxnId>,
}

/// One relvar.
pub struct State {
    /// The latest committed value.
    pub committed: Set<Tuple>,
    /// Position of the last commit that changed it.
    pub last_commit: int,
    /// The change of every live transaction that has one.
    pub live: Map<TxnId, Change>,
    pub entry: Option<Entry>,
}

/// A reader: its transaction, the position its snapshot was taken at, and
/// the committed value the snapshot sees.
pub struct Reader {
    pub me: TxnId,
    pub at: int,
    pub seen: Set<Tuple>,
}

/// A snapshot that sees the last commit sees the latest committed value.
pub open spec fn faithful(s: State, r: Reader) -> bool {
    s.last_commit <= r.at ==> r.seen == s.committed
}

/// What the reader sees: its snapshot plus its own change.
pub open spec fn view(s: State, r: Reader) -> Set<Tuple> {
    if s.live.dom().contains(r.me) {
        changed(r.seen, s.live[r.me])
    } else {
        r.seen
    }
}

/// `writer_for`: the writer an entry needs to hold what `t` sees.
pub open spec fn writer_for(s: State, t: TxnId) -> Option<TxnId> {
    if s.live.dom().contains(t) {
        Some(t)
    } else {
        None
    }
}

/// The entry is the committed value plus its live writer's change.
pub open spec fn inv(s: State) -> bool {
    match s.entry {
        None => true,
        Some(e) => match e.writer {
            None => e.value == s.committed,
            Some(w) => s.live.dom().contains(w) && e.value == changed(s.committed, s.live[w]),
        },
    }
}

/// `read`: the cached answer, if there is one.
pub open spec fn read(s: State, r: Reader) -> Option<Set<Tuple>> {
    match s.entry {
        Some(e) => if s.last_commit <= r.at && e.writer == writer_for(s, r.me) {
            Some(e.value)
        } else {
            None
        },
        None => None,
    }
}

/// A read the cache answers returns what the reader sees.
pub proof fn theorem_hit_is_the_value(s: State, r: Reader)
    requires
        inv(s),
        faithful(s, r),
        read(s, r) is Some,
    ensures
        read(s, r) == Some(view(s, r)),
{
}

/// A statement's exact net change on top of an earlier one.
pub open spec fn then(c: Change, removed: Set<Tuple>, added: Set<Tuple>) -> Change {
    Change {
        removed: c.removed.union(removed),
        added: c.added.difference(removed).union(added),
    }
}

/// `t`'s change so far, empty if it has none.
pub open spec fn change_of(s: State, t: TxnId) -> Change {
    if s.live.dom().contains(t) {
        s.live[t]
    } else {
        Change { removed: Set::empty(), added: Set::empty() }
    }
}

/// `begin_change` and `apply_change`: `r.me` removes `removed` and adds
/// `added`. The entry follows if it holds what `r` sees, else it goes.
pub open spec fn write(s: State, r: Reader, removed: Set<Tuple>, added: Set<Tuple>) -> State {
    State {
        live: s.live.insert(r.me, then(change_of(s, r.me), removed, added)),
        entry: match read(s, r) {
            Some(v) => Some(Entry { value: v.difference(removed).union(added), writer: Some(r.me) }),
            None => None,
        },
        ..s
    }
}

/// `commit` of `t` at `at`. A transaction with no change to the relvar
/// leaves it alone.
pub open spec fn commit(s: State, t: TxnId, at: int) -> State {
    if s.live.dom().contains(t) {
        State {
            committed: changed(s.committed, s.live[t]),
            last_commit: at,
            live: s.live.remove(t),
            entry: match s.entry {
                Some(e) => if e.writer == Some(t) {
                    Some(Entry { writer: None, ..e })
                } else {
                    None
                },
                None => None,
            },
        }
    } else {
        s
    }
}

/// `abort` of `t`.
pub open spec fn abort(s: State, t: TxnId) -> State {
    State {
        live: s.live.remove(t),
        entry: match s.entry {
            Some(e) => if e.writer == Some(t) {
                None
            } else {
                Some(e)
            },
            None => None,
        },
        ..s
    }
}

/// `fill` with what a heap scan returned to `r`, which is what `r` sees.
pub open spec fn fill(s: State, r: Reader) -> State {
    let taken = s.entry is Some && s.entry->0.writer is Some;
    if taken || !(s.last_commit <= r.at) {
        s
    } else {
        State { entry: Some(Entry { value: view(s, r), writer: writer_for(s, r.me) }), ..s }
    }
}

/// `forget`, eviction, and every case where the runtime gives up.
pub open spec fn forget(s: State) -> State {
    State { entry: None, ..s }
}

/// Composing changes and applying the composition is applying both.
pub proof fn lemma_then_composes(v: Set<Tuple>, c: Change, removed: Set<Tuple>, added: Set<Tuple>)
    ensures
        changed(v, then(c, removed, added)) == changed(v, c).difference(removed).union(added),
{
    assert(changed(v, then(c, removed, added)) =~= changed(v, c).difference(removed).union(added));
}

/// Every step keeps the invariant, whoever takes it.
pub proof fn theorem_steps_preserve_inv(
    s: State,
    r: Reader,
    removed: Set<Tuple>,
    added: Set<Tuple>,
    at: int,
)
    requires
        inv(s),
        faithful(s, r),
    ensures
        inv(write(s, r, removed, added)),
        inv(commit(s, r.me, at)),
        inv(abort(s, r.me)),
        inv(fill(s, r)),
        inv(forget(s)),
{
    lemma_then_composes(s.committed, change_of(s, r.me), removed, added);
    assert(changed(s.committed, Change { removed: Set::empty(), added: Set::empty() }) =~= s.committed);
}

/// Every step other than a commit keeps old snapshots faithful, and a commit
/// does so for snapshots taken before it: it moves the last commit past
/// them.
pub proof fn lemma_commit_keeps_old_snapshots_faithful(s: State, r: Reader, t: TxnId, at: int)
    requires
        faithful(s, r),
        r.at < at,
    ensures
        faithful(commit(s, t, at), r),
{
}

/// Forgetting the position of the last commit once no transaction is live is
/// sound: every later snapshot sees the latest committed value anyway.
pub proof fn lemma_quiescent_position_is_not_needed(s: State, r: Reader, earlier: int)
    requires
        r.seen == s.committed,
    ensures
        faithful(State { last_commit: earlier, ..s }, r),
{
}

} // verus!
