//! Checking a change instead of a value (ADR 0012).
//!
//! `Database::delete` and `Database::update` validate the candidate value
//! of a relvar by looking only at the tuples they remove and add
//! (`relvar-core/src/database/change_check.rs`). The Golden Rule says the
//! old value satisfies every constraint; under that hypothesis each theorem
//! here shows that the decision made on the change equals the decision on
//! the whole new value: accepting is sound and rejecting is required.
//!
//! - `theorem_key_check`: a key holds of the new value exactly when no added
//!   tuple repeats a key vector of the index that no removed tuple frees, and
//!   the added tuples have distinct key vectors.
//! - `theorem_tuple_constraint_check`: a type or CHECK constraint (any
//!   predicate of one tuple) holds of the new value exactly when it holds of
//!   the added tuples.
//! - `theorem_own_foreign_key_check`: a foreign key to another relvar holds
//!   of the new value exactly when it holds of the added tuples.
//! - `theorem_referenced_key_check`: every reference still finds a key
//!   exactly when none names a key vector that was removed and not added
//!   back.
//!
//! `database::tests::change_check` compares the runtime with whole-value
//! validation on random statements.
use vstd::prelude::*;
use crate::model::*;
use crate::fk_probe::*;

verus! {

/// `RelationChange`: `new` is `old` without `removed` and with `added`, and
/// both parts are exact.
pub open spec fn is_change(old: Set<Tuple>, removed: Set<Tuple>, added: Set<Tuple>, new: Set<Tuple>) -> bool {
    &&& removed.subset_of(old)
    &&& added.disjoint(old)
    &&& new == old.difference(removed).union(added)
}

/// `RelationChange`'s two parts for an `UPDATE` that replaces `matched` by
/// `replacements`, as `change_of_update` nets them.
pub open spec fn update_value(old: Set<Tuple>, matched: Set<Tuple>, replacements: Set<Tuple>) -> Set<Tuple> {
    old.difference(matched).union(replacements)
}

/// Netting is right: removing the matched tuples that are no replacement
/// and adding the replacements that were not there is the update.
pub proof fn theorem_update_is_net_change(old: Set<Tuple>, matched: Set<Tuple>, replacements: Set<Tuple>)
    requires
        matched.subset_of(old),
    ensures
        is_change(
            old,
            matched.difference(replacements),
            replacements.difference(old),
            update_value(old, matched, replacements),
        ),
{
    let removed = matched.difference(replacements);
    let added = replacements.difference(old);
    assert(update_value(old, matched, replacements) =~= old.difference(removed).union(added));
}

/// The key `k` (as an attribute list) holds of body `b`: equal key vectors,
/// equal tuples.
pub open spec fn key_unique(b: Set<Tuple>, k: Seq<Name>) -> bool {
    forall|t: Tuple, u: Tuple|
        b.contains(t) && b.contains(u) && #[trigger] values_at(t, k) == #[trigger] values_at(u, k) ==> t == u
}

/// A tuple's key vector is in the entry of any body that has the tuple.
pub proof fn lemma_vector_of_member(b: Set<Tuple>, k: Seq<Name>, t: Tuple)
    requires
        b.contains(t),
    ensures
        key_vectors(b, k).contains(values_at(t, k)),
{
}

/// A vector of an entry comes from some tuple.
pub proof fn lemma_member_of_vector(b: Set<Tuple>, k: Seq<Name>, v: Seq<Val>) -> (t: Tuple)
    requires
        key_vectors(b, k).contains(v),
    ensures
        b.contains(t),
        values_at(t, k) == v,
{
    choose|t: Tuple| #[trigger] b.contains(t) && values_at(t, k) == v
}

/// An added tuple's key vector is free: no tuple that stays has it.
pub open spec fn vector_free(index: Set<Seq<Val>>, removed: Set<Tuple>, k: Seq<Name>, t: Tuple) -> bool {
    !index.contains(values_at(t, k)) || key_vectors(removed, k).contains(values_at(t, k))
}

/// `Database::validate_added_keys`.
pub proof fn theorem_key_check(
    old: Set<Tuple>,
    removed: Set<Tuple>,
    added: Set<Tuple>,
    new: Set<Tuple>,
    k: Seq<Name>,
)
    requires
        is_change(old, removed, added, new),
        key_unique(old, k),
    ensures
        key_unique(new, k) <==> {
            &&& forall|t: Tuple| #[trigger] added.contains(t) ==> vector_free(key_vectors(old, k), removed, k, t)
            &&& key_unique(added, k)
        },
{
    let index = key_vectors(old, k);
    if key_unique(new, k) {
        assert forall|t: Tuple| #[trigger] added.contains(t) implies vector_free(index, removed, k, t) by {
            if index.contains(values_at(t, k)) {
                let u = lemma_member_of_vector(old, k, values_at(t, k));
                assert(new.contains(t));
                if !removed.contains(u) {
                    assert(new.contains(u));
                    assert(t == u);
                }
                lemma_vector_of_member(removed, k, u);
            }
        }
        assert forall|t: Tuple, u: Tuple|
            added.contains(t) && added.contains(u) && #[trigger] values_at(t, k) == #[trigger] values_at(u, k)
                implies t == u by {
            assert(new.contains(t) && new.contains(u));
        }
    }
    if (forall|t: Tuple| #[trigger] added.contains(t) ==> vector_free(index, removed, k, t)) && key_unique(added, k) {
        assert forall|t: Tuple, u: Tuple|
            new.contains(t) && new.contains(u) && #[trigger] values_at(t, k) == #[trigger] values_at(u, k)
                implies t == u by {
            if added.contains(t) && !added.contains(u) {
                lemma_staying_vector_is_not_free(old, removed, k, t, u);
            }
            if added.contains(u) && !added.contains(t) {
                lemma_staying_vector_is_not_free(old, removed, k, u, t);
            }
        }
    }
}

/// If `u` stays and has `t`'s key vector, the vector is not free.
proof fn lemma_staying_vector_is_not_free(old: Set<Tuple>, removed: Set<Tuple>, k: Seq<Name>, t: Tuple, u: Tuple)
    requires
        removed.subset_of(old),
        key_unique(old, k),
        old.contains(u),
        !removed.contains(u),
        values_at(t, k) == values_at(u, k),
    ensures
        !vector_free(key_vectors(old, k), removed, k, t),
{
    lemma_vector_of_member(old, k, u);
    if key_vectors(removed, k).contains(values_at(t, k)) {
        let w = lemma_member_of_vector(removed, k, values_at(t, k));
        assert(old.contains(w));
        assert(values_at(w, k) == values_at(u, k));
        assert(w == u);
    }
}

/// Type and CHECK constraints: predicates of one tuple.
pub proof fn theorem_tuple_constraint_check(
    old: Set<Tuple>,
    removed: Set<Tuple>,
    added: Set<Tuple>,
    new: Set<Tuple>,
    holds: spec_fn(Tuple) -> bool,
)
    requires
        is_change(old, removed, added, new),
        forall|t: Tuple| #[trigger] old.contains(t) ==> holds(t),
    ensures
        (forall|t: Tuple| #[trigger] new.contains(t) ==> holds(t))
            <==> (forall|t: Tuple| #[trigger] added.contains(t) ==> holds(t)),
{
    if forall|t: Tuple| #[trigger] new.contains(t) ==> holds(t) {
        assert forall|t: Tuple| #[trigger] added.contains(t) implies holds(t) by {
            assert(new.contains(t));
        }
    }
    if forall|t: Tuple| #[trigger] added.contains(t) ==> holds(t) {
        assert forall|t: Tuple| #[trigger] new.contains(t) implies holds(t) by {
            if !added.contains(t) {
                assert(old.contains(t));
            }
        }
    }
}

/// `Database::validate_added_references`: the referenced relvar `r2` does
/// not change.
pub proof fn theorem_own_foreign_key_check(
    old: Relation,
    removed: Set<Tuple>,
    added: Relation,
    new: Relation,
    r2: Relation,
    fk_attrs: Seq<Name>,
    ref_attrs: Seq<Name>,
)
    requires
        is_change(old.body, removed, added.body, new.body),
        fk_holds_pos(old, r2, fk_attrs, ref_attrs),
    ensures
        fk_holds_pos(new, r2, fk_attrs, ref_attrs) <==> fk_holds_pos(added, r2, fk_attrs, ref_attrs),
{
    theorem_tuple_constraint_check(
        old.body,
        removed,
        added.body,
        new.body,
        |t: Tuple| scan_accepts(r2, t, fk_attrs, ref_attrs),
    );
    let holds = |t: Tuple| scan_accepts(r2, t, fk_attrs, ref_attrs);
    assert forall|b: Relation| #[trigger] fk_holds_pos(b, r2, fk_attrs, ref_attrs)
        <==> (forall|t: Tuple| #[trigger] b.body.contains(t) ==> holds(t)) by {
        if fk_holds_pos(b, r2, fk_attrs, ref_attrs) {
            assert forall|t: Tuple| #[trigger] b.body.contains(t) implies holds(t) by {}
        }
        if forall|t: Tuple| #[trigger] b.body.contains(t) ==> holds(t) {
            assert forall|t: Tuple| #[trigger] b.body.contains(t) implies scan_accepts(r2, t, fk_attrs, ref_attrs) by {
                assert(holds(t));
            }
        }
    }
}

/// `Database::validate_removed_keys`: `refs` is the referencing relvar's
/// reference entry (`fk_reference.rs` shows that the foreign key is `refs`
/// being a subset of the key entry).
pub proof fn theorem_referenced_key_check(
    old: Set<Tuple>,
    removed: Set<Tuple>,
    added: Set<Tuple>,
    new: Set<Tuple>,
    k: Seq<Name>,
    refs: Set<Seq<Val>>,
)
    requires
        is_change(old, removed, added, new),
        key_unique(old, k),
        refs.subset_of(key_vectors(old, k)),
    ensures
        refs.subset_of(key_vectors(new, k)) <==> forall|v: Seq<Val>|
            #[trigger] key_vectors(removed, k).contains(v) && refs.contains(v) ==> key_vectors(added, k).contains(v),
{
    if refs.subset_of(key_vectors(new, k)) {
        assert forall|v: Seq<Val>| #[trigger] key_vectors(removed, k).contains(v) && refs.contains(v)
            implies key_vectors(added, k).contains(v) by {
            let w = lemma_member_of_vector(removed, k, v);
            assert(key_vectors(new, k).contains(v));
            let u = lemma_member_of_vector(new, k, v);
            if !added.contains(u) {
                assert(old.contains(u) && old.contains(w));
                assert(values_at(u, k) == values_at(w, k));
                assert(u == w);
            }
            lemma_vector_of_member(added, k, u);
        }
    }
    if forall|v: Seq<Val>|
        #[trigger] key_vectors(removed, k).contains(v) && refs.contains(v) ==> key_vectors(added, k).contains(v) {
        assert forall|v: Seq<Val>| #[trigger] refs.contains(v) implies key_vectors(new, k).contains(v) by {
            assert(key_vectors(old, k).contains(v));
            let u = lemma_member_of_vector(old, k, v);
            if removed.contains(u) {
                lemma_vector_of_member(removed, k, u);
                let w = lemma_member_of_vector(added, k, v);
                assert(new.contains(w));
                lemma_vector_of_member(new, k, w);
            } else {
                assert(new.contains(u));
                lemma_vector_of_member(new, k, u);
            }
        }
    }
}

} // verus!
