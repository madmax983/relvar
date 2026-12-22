//! Foreign-key checks on insert by key-index probe (ADR 0005).
//!
//! `InsertContentPlan` (`relvar-core/src/database/insert_plan.rs`) decides
//! a foreign key to another relvar by probing that relvar's key-index entry
//! (`relvar-core/src/database/key_index.rs`) instead of scanning it. This
//! file models what the runtime does, positionally, as it does it:
//!
//! - the foreign key lists referencing attributes `fk_attrs` and referenced
//!   attributes `ref_attrs` pairwise (`fk_attrs[i]` references
//!   `ref_attrs[i]`); the scan (`ForeignKey::would_violate_on_insert`)
//!   accepts `t` when some referenced `u` has `u[ref_attrs[i]] ==
//!   t[fk_attrs[i]]` for every `i`;
//! - the key-index entry stores each referenced tuple's values in the
//!   *key's* attribute order `key_order`, which may list the same
//!   attributes in another order;
//! - the plan permutes the referencing attributes into key order with a
//!   position table `pos` (`ref_attrs[pos[j]] == key_order[j]`) and probes
//!   the entry with `t`'s values in that order.
//!
//! What this proves:
//!
//! - `lemma_probe_vector_matches`: the permuted probe vector equals a
//!   referenced tuple's key vector exactly when that tuple matches in the
//!   scan's sense. This is the permutation being right.
//! - `theorem_probe_equals_scan`: under the index invariant, the probe
//!   accepts `t` exactly when the scan does; with no entry the runtime
//!   scans, so the decision is the scan's either way.
//! - `theorem_probe_decides_fk_insert`: the probe accepts `t` exactly when
//!   inserting `t` into the referencing relvar keeps the foreign key.
//! - The invariant is kept by every way the runtime changes an entry:
//!   `lemma_entry_insert` (staged values applied after a committed insert),
//!   `lemma_entry_rebuild` (rebuilt from the new value after an
//!   assignment; a delete or update adjusts the entry by its change,
//!   `key_index_delta.rs`), `lemma_entry_invalidate` (dropped after a
//!   failed or undone write) and `lemma_entry_restore` (restored with the
//!   state on rollback, by the undo log of `key_index_delta.rs`).
use vstd::prelude::*;
use crate::model::*;

verus! {

/// The values of `u` at `attrs`, in that order: what the runtime stores in
/// (or probes) a key-index entry.
pub open spec fn values_at(u: Tuple, attrs: Seq<Name>) -> Seq<Val> {
    attrs.map(|j: int, a: Name| u[a])
}

/// A key-index entry: the key vectors of a body, in key order.
pub open spec fn key_vectors(b: Set<Tuple>, key_order: Seq<Name>) -> Set<Seq<Val>> {
    b.map(|u: Tuple| values_at(u, key_order))
}

/// The index invariant for one entry: present entries are exact, absent
/// entries claim nothing.
pub open spec fn entry_inv(r: Relation, key_order: Seq<Name>, entry: Option<Set<Seq<Val>>>) -> bool {
    match entry {
        Some(idx) => idx == key_vectors(r.body, key_order),
        None => true,
    }
}

/// A well-formed foreign-key declaration against key `key_order`: pairwise
/// attribute lists of equal length whose referenced side is exactly the
/// key's attributes, each once (what `validate_foreign_key_declaration`
/// enforces).
pub open spec fn fk_targets_key(fk_attrs: Seq<Name>, ref_attrs: Seq<Name>, key_order: Seq<Name>) -> bool {
    &&& fk_attrs.len() == ref_attrs.len()
    &&& ref_attrs.no_duplicates()
    &&& ref_attrs.to_set() == key_order.to_set()
}

/// The position table the runtime builds (`Iterator::position` over
/// `ref_attrs` for each key attribute): `ref_attrs[pos[j]] == key_order[j]`.
pub open spec fn is_position_table(pos: Seq<int>, ref_attrs: Seq<Name>, key_order: Seq<Name>) -> bool {
    &&& pos.len() == key_order.len()
    &&& forall|j: int| 0 <= j < pos.len() ==> 0 <= #[trigger] pos[j] < ref_attrs.len()
        && ref_attrs[pos[j]] == key_order[j]
}

/// The referencing attributes in key order (`probe_attributes`).
pub open spec fn probe_attrs(fk_attrs: Seq<Name>, pos: Seq<int>) -> Seq<Name> {
    pos.map(|j: int, p: int| fk_attrs[p])
}

/// The scan's match: `u` agrees with `t` on every referenced/referencing
/// pair.
pub open spec fn matches(u: Tuple, t: Tuple, fk_attrs: Seq<Name>, ref_attrs: Seq<Name>) -> bool {
    forall|i: int| 0 <= i < ref_attrs.len() ==> #[trigger] u[ref_attrs[i]] == t[fk_attrs[i]]
}

/// What the scan decides: some referenced tuple matches.
pub open spec fn scan_accepts(r2: Relation, t: Tuple, fk_attrs: Seq<Name>, ref_attrs: Seq<Name>) -> bool {
    exists|u: Tuple| #[trigger] r2.body.contains(u) && matches(u, t, fk_attrs, ref_attrs)
}

/// What the runtime decides: probe the entry when present, scan otherwise.
pub open spec fn runtime_accepts(
    entry: Option<Set<Seq<Val>>>,
    r2: Relation,
    t: Tuple,
    fk_attrs: Seq<Name>,
    ref_attrs: Seq<Name>,
    pos: Seq<int>,
) -> bool {
    match entry {
        Some(idx) => idx.contains(values_at(t, probe_attrs(fk_attrs, pos))),
        None => scan_accepts(r2, t, fk_attrs, ref_attrs),
    }
}

/// The permuted probe vector equals `u`'s key vector exactly when `u`
/// matches `t` in the scan's sense.
pub proof fn lemma_probe_vector_matches(
    u: Tuple,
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
        values_at(t, probe_attrs(fk_attrs, pos)) == values_at(u, key_order)
            <==> matches(u, t, fk_attrs, ref_attrs),
{
    let probe = values_at(t, probe_attrs(fk_attrs, pos));
    let key = values_at(u, key_order);
    if matches(u, t, fk_attrs, ref_attrs) {
        assert forall|j: int| 0 <= j < probe.len() implies probe[j] == key[j] by {
            assert(0 <= pos[j] < ref_attrs.len());
            assert(u[ref_attrs[pos[j]]] == t[fk_attrs[pos[j]]]);
        }
        assert(probe =~= key);
    }
    if probe == key {
        assert forall|i: int| 0 <= i < ref_attrs.len() implies #[trigger] u[ref_attrs[i]]
            == t[fk_attrs[i]] by {
            assert(ref_attrs.to_set().contains(ref_attrs[i]));
            assert(key_order.to_set().contains(ref_attrs[i]));
            let j = choose|j: int| 0 <= j < key_order.len() && key_order[j] == ref_attrs[i];
            assert(0 <= pos[j] < ref_attrs.len() && ref_attrs[pos[j]] == key_order[j]);
            // `ref_attrs` has no duplicates, so the position is `i` itself.
            assert(pos[j] == i);
            assert(probe[j] == key[j]);
        }
    }
}

/// Under the index invariant, the runtime's decision is the scan's.
pub proof fn theorem_probe_equals_scan(
    entry: Option<Set<Seq<Val>>>,
    r2: Relation,
    t: Tuple,
    fk_attrs: Seq<Name>,
    ref_attrs: Seq<Name>,
    key_order: Seq<Name>,
    pos: Seq<int>,
)
    requires
        entry_inv(r2, key_order, entry),
        fk_targets_key(fk_attrs, ref_attrs, key_order),
        is_position_table(pos, ref_attrs, key_order),
    ensures
        runtime_accepts(entry, r2, t, fk_attrs, ref_attrs, pos)
            <==> scan_accepts(r2, t, fk_attrs, ref_attrs),
{
    if let Some(idx) = entry {
        let probe = values_at(t, probe_attrs(fk_attrs, pos));
        if idx.contains(probe) {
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
}

/// The foreign key holds from `r1` to `r2`: every referencing tuple has a
/// match.
pub open spec fn fk_holds_pos(r1: Relation, r2: Relation, fk_attrs: Seq<Name>, ref_attrs: Seq<Name>) -> bool {
    forall|t: Tuple| #[trigger] r1.body.contains(t) ==> scan_accepts(r2, t, fk_attrs, ref_attrs)
}

/// The probe accepts `t` exactly when inserting it keeps the foreign key:
/// accepting is sound and rejecting is required.
pub proof fn theorem_probe_decides_fk_insert(
    entry: Option<Set<Seq<Val>>>,
    r1: Relation,
    r2: Relation,
    t: Tuple,
    fk_attrs: Seq<Name>,
    ref_attrs: Seq<Name>,
    key_order: Seq<Name>,
    pos: Seq<int>,
)
    requires
        fk_holds_pos(r1, r2, fk_attrs, ref_attrs),
        entry_inv(r2, key_order, entry),
        fk_targets_key(fk_attrs, ref_attrs, key_order),
        is_position_table(pos, ref_attrs, key_order),
    ensures
        fk_holds_pos(insert(r1, t), r2, fk_attrs, ref_attrs)
            <==> runtime_accepts(entry, r2, t, fk_attrs, ref_attrs, pos),
{
    theorem_probe_equals_scan(entry, r2, t, fk_attrs, ref_attrs, key_order, pos);
    assert(insert(r1, t).body.contains(t));
    if runtime_accepts(entry, r2, t, fk_attrs, ref_attrs, pos) {
        assert forall|t2: Tuple| #[trigger] insert(r1, t).body.contains(t2) implies scan_accepts(
            r2,
            t2,
            fk_attrs,
            ref_attrs,
        ) by {
            if t2 != t {
                assert(r1.body.contains(t2));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Keeping the entry exact.
// ---------------------------------------------------------------------------

/// After a committed insert the runtime adds the staged key vector.
pub proof fn lemma_entry_insert(r: Relation, key_order: Seq<Name>, idx: Set<Seq<Val>>, t: Tuple)
    requires
        entry_inv(r, key_order, Some(idx)),
    ensures
        entry_inv(insert(r, t), key_order, Some(idx.insert(values_at(t, key_order)))),
{
    let lhs = key_vectors(insert(r, t).body, key_order);
    let rhs = idx.insert(values_at(t, key_order));
    assert forall|v: Seq<Val>| lhs.contains(v) <==> rhs.contains(v) by {
        if lhs.contains(v) {
            let u = choose|u: Tuple| #[trigger] insert(r, t).body.contains(u) && values_at(u, key_order) == v;
            if u != t {
                assert(r.body.contains(u));
                assert(key_vectors(r.body, key_order).contains(v));
            }
        }
        if rhs.contains(v) {
            if v == values_at(t, key_order) {
                assert(insert(r, t).body.contains(t));
            } else {
                let u = choose|u: Tuple| #[trigger] r.body.contains(u) && values_at(u, key_order) == v;
                assert(insert(r, t).body.contains(u));
            }
        }
    }
    assert(lhs =~= rhs);
}

/// After a committed assignment the runtime rebuilds the entry from the new
/// value it holds.
pub proof fn lemma_entry_rebuild(r: Relation, key_order: Seq<Name>)
    ensures
        entry_inv(r, key_order, Some(key_vectors(r.body, key_order))),
{
}

/// After a failed or undone write the runtime drops the entry, whatever
/// storage now holds.
pub proof fn lemma_entry_invalidate(r: Relation, key_order: Seq<Name>)
    ensures
        entry_inv(r, key_order, None),
{
}

/// A rollback restores the relvar and the entry as they were at `begin`,
/// so the invariant that held then holds again.
pub proof fn lemma_entry_restore(r_begin: Relation, key_order: Seq<Name>, entry_begin: Option<Set<Seq<Val>>>)
    requires
        entry_inv(r_begin, key_order, entry_begin),
    ensures
        entry_inv(r_begin, key_order, entry_begin),
{
}

} // verus!
