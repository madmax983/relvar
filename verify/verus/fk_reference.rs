//! Foreign-key checks on delete and update of the referenced relvar by a
//! reference index (ADR 0009).
//!
//! When a statement changes a referenced relvar `r2` but leaves the
//! referencing relvar `r1` alone, the runtime
//! (`Database::validate_foreign_keys_for_changes`) no longer loads `r1`.
//! It reads `r1`'s *reference entry* for the foreign key: the set of `r1`'s
//! referencing values, permuted into the referenced key's attribute order
//! (the same `probe_attrs` the insert probe uses, `fk_probe.rs`). It then
//! checks that every value in the entry is a key vector of `r2`'s new
//! value.
//!
//! The reference entry is a key-index entry in every way that matters: an
//! exact projection of one relvar on a list of attributes, kept by the same
//! four changes (`lemma_entry_insert`, `lemma_entry_rebuild`,
//! `lemma_entry_invalidate`, `lemma_entry_restore` in `fk_probe.rs`, which
//! are stated for any attribute list). So only the decision needs a proof.
//!
//! What this proves:
//!
//! - `lemma_reference_vector_found`: `t`'s reference vector is a key vector
//!   of `r2` exactly when some tuple of `r2` matches `t` in the scan's
//!   sense.
//! - `theorem_reference_check_equals_fk`: under the entry invariant, "the
//!   entry is a subset of `r2`'s key vectors" is exactly "the foreign key
//!   holds from `r1` to `r2`".
//! - `theorem_runtime_reference_check`: the runtime's decision, the subset
//!   check when the entry is present and the full scan otherwise, is
//!   exactly whether the foreign key holds on the post-statement state.
use vstd::prelude::*;
use crate::model::*;
use crate::fk_probe::*;

verus! {

/// The reference entry the runtime keeps for one foreign key of `r1`: each
/// referencing tuple's values, in the referenced key's attribute order.
pub open spec fn reference_vectors(r1: Relation, fk_attrs: Seq<Name>, pos: Seq<int>) -> Set<Seq<Val>> {
    key_vectors(r1.body, probe_attrs(fk_attrs, pos))
}

/// What the runtime decides for a foreign key whose referenced side
/// changed and referencing side did not: a subset check of the reference
/// entry when present, the full scan otherwise.
pub open spec fn runtime_reference_accepts(
    entry: Option<Set<Seq<Val>>>,
    r1: Relation,
    r2: Relation,
    fk_attrs: Seq<Name>,
    ref_attrs: Seq<Name>,
    key_order: Seq<Name>,
) -> bool {
    match entry {
        Some(refs) => refs.subset_of(key_vectors(r2.body, key_order)),
        None => fk_holds_pos(r1, r2, fk_attrs, ref_attrs),
    }
}

/// `t`'s reference vector is one of `r2`'s key vectors exactly when some
/// tuple of `r2` matches `t`.
pub proof fn lemma_reference_vector_found(
    r2: Relation,
    t: Tuple,
    fk_attrs: Seq<Name>,
    ref_attrs: Seq<Name>,
    key_order: Seq<Name>,
    pos: Seq<int>,
)
    requires
        fk_targets_key(fk_attrs, ref_attrs, key_order),
        is_position_table(pos, ref_attrs, key_order),
    ensures
        key_vectors(r2.body, key_order).contains(values_at(t, probe_attrs(fk_attrs, pos)))
            <==> scan_accepts(r2, t, fk_attrs, ref_attrs),
{
    let probe = values_at(t, probe_attrs(fk_attrs, pos));
    if key_vectors(r2.body, key_order).contains(probe) {
        let u = choose|u: Tuple| #[trigger] r2.body.contains(u) && values_at(u, key_order) == probe;
        lemma_probe_vector_matches(u, t, fk_attrs, ref_attrs, key_order, pos);
        assert(r2.body.contains(u) && matches(u, t, fk_attrs, ref_attrs));
    }
    if scan_accepts(r2, t, fk_attrs, ref_attrs) {
        let u = choose|u: Tuple| #[trigger] r2.body.contains(u) && matches(u, t, fk_attrs, ref_attrs);
        lemma_probe_vector_matches(u, t, fk_attrs, ref_attrs, key_order, pos);
        assert(key_vectors(r2.body, key_order).contains(values_at(u, key_order)));
    }
}

/// The subset check on an exact reference entry is the foreign key.
pub proof fn theorem_reference_check_equals_fk(
    r1: Relation,
    r2: Relation,
    fk_attrs: Seq<Name>,
    ref_attrs: Seq<Name>,
    key_order: Seq<Name>,
    pos: Seq<int>,
)
    requires
        fk_targets_key(fk_attrs, ref_attrs, key_order),
        is_position_table(pos, ref_attrs, key_order),
    ensures
        reference_vectors(r1, fk_attrs, pos).subset_of(key_vectors(r2.body, key_order))
            <==> fk_holds_pos(r1, r2, fk_attrs, ref_attrs),
{
    let refs = reference_vectors(r1, fk_attrs, pos);
    let keys = key_vectors(r2.body, key_order);
    let probe_order = probe_attrs(fk_attrs, pos);
    if refs.subset_of(keys) {
        assert forall|t: Tuple| #[trigger] r1.body.contains(t) implies scan_accepts(
            r2,
            t,
            fk_attrs,
            ref_attrs,
        ) by {
            assert(refs.contains(values_at(t, probe_order)));
            lemma_reference_vector_found(r2, t, fk_attrs, ref_attrs, key_order, pos);
        }
    }
    if fk_holds_pos(r1, r2, fk_attrs, ref_attrs) {
        assert forall|v: Seq<Val>| refs.contains(v) implies keys.contains(v) by {
            let t = choose|t: Tuple| #[trigger] r1.body.contains(t) && values_at(t, probe_order) == v;
            lemma_reference_vector_found(r2, t, fk_attrs, ref_attrs, key_order, pos);
        }
    }
}

/// The runtime's decision on the post-statement state is exactly whether
/// the foreign key holds there: accepting is sound and rejecting is
/// required. `r1` is the referencing relvar's value, which the statement
/// does not change, and `entry` is its reference entry.
pub proof fn theorem_runtime_reference_check(
    entry: Option<Set<Seq<Val>>>,
    r1: Relation,
    r2_new: Relation,
    fk_attrs: Seq<Name>,
    ref_attrs: Seq<Name>,
    key_order: Seq<Name>,
    pos: Seq<int>,
)
    requires
        entry_inv(r1, probe_attrs(fk_attrs, pos), entry),
        fk_targets_key(fk_attrs, ref_attrs, key_order),
        is_position_table(pos, ref_attrs, key_order),
    ensures
        runtime_reference_accepts(entry, r1, r2_new, fk_attrs, ref_attrs, key_order)
            <==> fk_holds_pos(r1, r2_new, fk_attrs, ref_attrs),
{
    theorem_reference_check_equals_fk(r1, r2_new, fk_attrs, ref_attrs, key_order, pos);
}

/// A reference entry is a key-index entry: it is kept exact by a
/// committed insert into `r1` that stages `t`'s reference vector.
pub proof fn lemma_reference_entry_insert(
    r1: Relation,
    fk_attrs: Seq<Name>,
    pos: Seq<int>,
    refs: Set<Seq<Val>>,
    t: Tuple,
)
    requires
        entry_inv(r1, probe_attrs(fk_attrs, pos), Some(refs)),
    ensures
        entry_inv(
            insert(r1, t),
            probe_attrs(fk_attrs, pos),
            Some(refs.insert(values_at(t, probe_attrs(fk_attrs, pos)))),
        ),
{
    lemma_entry_insert(r1, probe_attrs(fk_attrs, pos), refs, t);
}

} // verus!
