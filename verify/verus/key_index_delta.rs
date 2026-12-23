//! Keeping the key index exact at the cost of the change (ADR 0012).
//!
//! `fk_probe.rs` and `fk_reference.rs` rely on the index invariant: a
//! present entry holds exactly the relvar's vectors for its attribute list.
//! `Database::delete` and `Database::update` used to keep it by rebuilding
//! the entry from the new value. They now apply a difference
//! (`Database::key_index_delta`), and a transaction keeps an undo log of
//! those differences instead of a copy of the index
//! (`relvar-core/src/database/key_index_undo.rs`).
//!
//! What this proves:
//!
//! - `theorem_delta_exact`: the entry after the difference holds exactly the
//!   new value's vectors.
//! - `lemma_key_needs_no_scan`: for a key, a removed tuple's vector is no
//!   other tuple's, so the pass over the staying tuples that a shared
//!   reference needs can be left out.
//! - `theorem_undo_restores`: undoing any sequence of recorded changes,
//!   newest first, gives back the entry the transaction began with.
use vstd::prelude::*;
use crate::model::*;
use crate::fk_probe::*;
use crate::delta_check::*;

verus! {

/// Vectors that leave the entry: a removed tuple had them, and neither an
/// added tuple nor one that stays does.
pub open spec fn delta_removed(old: Set<Tuple>, removed: Set<Tuple>, added: Set<Tuple>, k: Seq<Name>) -> Set<Seq<Val>> {
    key_vectors(removed, k).difference(key_vectors(added, k)).difference(key_vectors(old.difference(removed), k))
}

/// Vectors that enter the entry.
pub open spec fn delta_added(entry: Set<Seq<Val>>, added: Set<Tuple>, k: Seq<Name>) -> Set<Seq<Val>> {
    key_vectors(added, k).difference(entry)
}

/// `Database::apply_key_index_delta` on one list.
pub open spec fn apply_delta(entry: Set<Seq<Val>>, gone: Set<Seq<Val>>, new: Set<Seq<Val>>) -> Set<Seq<Val>> {
    entry.difference(gone).union(new)
}

pub proof fn theorem_delta_exact(
    old: Set<Tuple>,
    removed: Set<Tuple>,
    added: Set<Tuple>,
    new: Set<Tuple>,
    k: Seq<Name>,
    entry: Set<Seq<Val>>,
)
    requires
        is_change(old, removed, added, new),
        entry == key_vectors(old, k),
    ensures
        apply_delta(entry, delta_removed(old, removed, added, k), delta_added(entry, added, k)) == key_vectors(new, k),
{
    let staying = old.difference(removed);
    let after = apply_delta(entry, delta_removed(old, removed, added, k), delta_added(entry, added, k));
    let expected = key_vectors(new, k);
    assert forall|v: Seq<Val>| after.contains(v) <==> expected.contains(v) by {
        if expected.contains(v) {
            let t = lemma_member_of_vector(new, k, v);
            if added.contains(t) {
                lemma_vector_of_member(added, k, t);
            } else {
                assert(staying.contains(t));
                lemma_vector_of_member(staying, k, t);
                lemma_vector_of_member(old, k, t);
            }
        }
        if after.contains(v) {
            if key_vectors(added, k).contains(v) {
                let t = lemma_member_of_vector(added, k, v);
                assert(new.contains(t));
                lemma_vector_of_member(new, k, t);
            } else {
                let t = lemma_member_of_vector(old, k, v);
                if removed.contains(t) {
                    lemma_vector_of_member(removed, k, t);
                    let u = lemma_member_of_vector(staying, k, v);
                    assert(new.contains(u));
                    lemma_vector_of_member(new, k, u);
                } else {
                    assert(new.contains(t));
                    lemma_vector_of_member(new, k, t);
                }
            }
        }
    }
    assert(after =~= expected);
}

pub proof fn lemma_key_needs_no_scan(old: Set<Tuple>, removed: Set<Tuple>, added: Set<Tuple>, k: Seq<Name>)
    requires
        removed.subset_of(old),
        key_unique(old, k),
    ensures
        delta_removed(old, removed, added, k) == key_vectors(removed, k).difference(key_vectors(added, k)),
{
    let staying = old.difference(removed);
    assert forall|v: Seq<Val>| key_vectors(removed, k).contains(v) implies !key_vectors(staying, k).contains(v) by {
        if key_vectors(staying, k).contains(v) {
            let t = lemma_member_of_vector(removed, k, v);
            let u = lemma_member_of_vector(staying, k, v);
            assert(old.contains(t) && old.contains(u));
            assert(values_at(t, k) == values_at(u, k));
            assert(t == u);
        }
    }
    assert(delta_removed(old, removed, added, k) =~= key_vectors(removed, k).difference(key_vectors(added, k)));
}

// ---------------------------------------------------------------------------
// The undo log.
// ---------------------------------------------------------------------------

/// An index entry as the runtime holds it: present or absent.
pub type Entry = Option<Set<Seq<Val>>>;

/// A change to an entry during a transaction, and its undo record.
pub enum Step {
    /// The entry was built, replaced or dropped (`Undo::Whole` keeps the old
    /// one).
    Whole(Entry),
    /// Vectors left and entered the entry (`Undo::Values`).
    Values { removed: Set<Seq<Val>>, added: Set<Seq<Val>> },
}

/// `KeyIndexUndo::note_values`' condition: every vector really changes
/// membership.
pub open spec fn step_ok(e: Entry, s: Step) -> bool {
    match (e, s) {
        (_, Step::Whole(_)) => true,
        (Some(set), Step::Values { removed, added }) => removed.subset_of(set) && added.disjoint(set),
        (None, Step::Values { .. }) => false,
    }
}

pub open spec fn do_step(e: Entry, s: Step) -> Entry {
    match (e, s) {
        (_, Step::Whole(after)) => after,
        (Some(set), Step::Values { removed, added }) => Some(apply_delta(set, removed, added)),
        (None, Step::Values { .. }) => None,
    }
}

/// `KeyIndexUndo::undo` for one record made when the entry was `before`.
pub open spec fn undo_step(before: Entry, s: Step, now: Entry) -> Entry {
    match (now, s) {
        (_, Step::Whole(_)) => before,
        (Some(set), Step::Values { removed, added }) => Some(set.difference(added).union(removed)),
        (None, Step::Values { .. }) => None,
    }
}

pub open spec fn do_all(e: Entry, steps: Seq<Step>) -> Entry
    decreases steps.len(),
{
    if steps.len() == 0 {
        e
    } else {
        do_step(do_all(e, steps.drop_last()), steps.last())
    }
}

pub open spec fn all_ok(e: Entry, steps: Seq<Step>) -> bool
    decreases steps.len(),
{
    steps.len() == 0 || {
        &&& all_ok(e, steps.drop_last())
        &&& step_ok(do_all(e, steps.drop_last()), steps.last())
    }
}

/// Undoes the last step first, then the ones before it.
pub open spec fn undo_all(begin: Entry, steps: Seq<Step>, now: Entry) -> Entry
    decreases steps.len(),
{
    if steps.len() == 0 {
        now
    } else {
        let before = do_all(begin, steps.drop_last());
        undo_all(begin, steps.drop_last(), undo_step(before, steps.last(), now))
    }
}

pub proof fn lemma_undo_one(e: Entry, s: Step)
    requires
        step_ok(e, s),
    ensures
        undo_step(e, s, do_step(e, s)) == e,
{
    match (e, s) {
        (Some(set), Step::Values { removed, added }) => {
            assert(apply_delta(set, removed, added).difference(added).union(removed) =~= set);
        },
        _ => {},
    }
}

pub proof fn theorem_undo_restores(begin: Entry, steps: Seq<Step>)
    requires
        all_ok(begin, steps),
    ensures
        undo_all(begin, steps, do_all(begin, steps)) == begin,
    decreases steps.len(),
{
    if steps.len() > 0 {
        lemma_undo_one(do_all(begin, steps.drop_last()), steps.last());
        theorem_undo_restores(begin, steps.drop_last());
    }
}

} // verus!
