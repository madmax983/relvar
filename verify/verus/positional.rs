//! Tuples that store their values by position (ADR 0014).
//!
//! `relvar-core`'s `Tuple` keeps a sequence of values, and the heading says
//! which attribute each position holds: the heading's attributes in name
//! order. This file proves that the sequence is only another way to write
//! the `Map` of the model, so positions stay invisible (RM Proscription 1):
//!
//! - values compared position by position give tuple equality;
//! - types checked position by position give conformance to the heading;
//! - an operator that copies values from positions worked out once per
//!   operation (`Layout` in `values/tuple_values.rs`) builds the tuple the
//!   algebra defines;
//! - `rename` may reuse a tuple's values as they are when the new names are
//!   in the same order as the old ones.
use vstd::prelude::*;
use crate::model::*;

verus! {

/// The attribute names of a heading, each at the position of its value.
pub open spec fn is_layout(names: Seq<Name>) -> bool {
    names.no_duplicates()
}

/// The tuple that `values` stands for under the layout `names`.
pub open spec fn tuple_of(names: Seq<Name>, values: Seq<Val>) -> Tuple {
    Map::new(names.to_set(), |a: Name| values[names.index_of(a)])
}

/// The tuple's value for the name at a position is the value there.
pub proof fn lemma_value_at(names: Seq<Name>, values: Seq<Val>, i: int)
    requires
        is_layout(names),
        0 <= i < names.len(),
    ensures
        tuple_of(names, values).dom().contains(names[i]),
        tuple_of(names, values)[names[i]] == values[i],
{
    assert(names.contains(names[i]));
    assert(names.index_of(names[i]) == i);
}

/// Comparing two tuples of one heading position by position decides whether
/// they are equal as tuples.
pub proof fn theorem_positional_equality(names: Seq<Name>, v: Seq<Val>, w: Seq<Val>)
    requires
        is_layout(names),
        v.len() == names.len(),
        w.len() == names.len(),
    ensures
        v == w <==> tuple_of(names, v) == tuple_of(names, w),
{
    if tuple_of(names, v) == tuple_of(names, w) {
        assert forall|i: int| 0 <= i < v.len() implies v[i] == w[i] by {
            lemma_value_at(names, v, i);
            lemma_value_at(names, w, i);
        }
        assert(v =~= w);
    }
}

/// Values that have the type of their position's attribute make a tuple that
/// conforms to the heading: no attribute is missing and none is extra.
pub proof fn theorem_positional_conformance(names: Seq<Name>, values: Seq<Val>, h: Heading)
    requires
        is_layout(names),
        names.to_set() == h.dom(),
        values.len() == names.len(),
        forall|i: int| 0 <= i < names.len() ==> type_of(#[trigger] values[i]) == h[names[i]],
    ensures
        conforms(tuple_of(names, values), h),
{
    let t = tuple_of(names, values);
    assert(t.dom() =~= h.dom());
    assert forall|a: Name| #[trigger] h.dom().contains(a) implies type_of(t[a]) == h[a] by {
        assert(names.to_set().contains(a));
        let i = names.index_of(a);
        assert(names[i] == a);
        lemma_value_at(names, values, i);
        assert(type_of(values[i]) == h[names[i]]);
    }
}

/// `Layout::build`: the value at each position of the result is copied from
/// the source position that `sources` names. If those positions hold the
/// result's own attributes, the result is the source tuple restricted to
/// them. This is `project`; the other operators copy from two tuples, whose
/// union (`theorem_layout_joins`) is such a source.
pub proof fn theorem_layout_projects(
    source: Seq<Name>,
    values: Seq<Val>,
    result: Seq<Name>,
    sources: Seq<int>,
    built: Seq<Val>,
)
    requires
        is_layout(source),
        is_layout(result),
        values.len() == source.len(),
        sources.len() == result.len(),
        built.len() == result.len(),
        forall|i: int| 0 <= i < result.len() ==> {
            &&& 0 <= #[trigger] sources[i] < source.len()
            &&& source[sources[i]] == result[i]
            &&& built[i] == values[sources[i]]
        },
    ensures
        tuple_of(result, built) == tuple_project(tuple_of(source, values), result.to_set()),
{
    let got = tuple_of(result, built);
    let want = tuple_project(tuple_of(source, values), result.to_set());
    assert forall|a: Name| got.dom().contains(a) <==> want.dom().contains(a) by {
        if result.contains(a) {
            let i = result.index_of(a);
            assert(source[sources[i]] == result[i]);
            lemma_value_at(source, values, sources[i]);
        }
    }
    assert forall|a: Name| got.dom().contains(a) implies got[a] == want[a] by {
        let i = result.index_of(a);
        assert(result[i] == a);
        assert(source[sources[i]] == result[i]);
        lemma_value_at(source, values, sources[i]);
        lemma_value_at(result, built, i);
    }
    assert(got =~= want);
}

/// A layout with two sources, the first one winning for a common attribute,
/// builds the union of the two tuples: `join`, `extend`, `divide` and
/// `ungroup`.
pub proof fn theorem_layout_joins(
    first: Seq<Name>,
    v: Seq<Val>,
    second: Seq<Name>,
    w: Seq<Val>,
    result: Seq<Name>,
    built: Seq<Val>,
)
    requires
        is_layout(first),
        is_layout(second),
        is_layout(result),
        v.len() == first.len(),
        w.len() == second.len(),
        built.len() == result.len(),
        result.to_set() == first.to_set().union(second.to_set()),
        forall|i: int| 0 <= i < result.len() ==> #[trigger] built[i] == if first.contains(
            result[i],
        ) {
            v[first.index_of(result[i])]
        } else {
            w[second.index_of(result[i])]
        },
    ensures
        tuple_of(result, built) == tuple_of(second, w).union_prefer_right(tuple_of(first, v)),
{
    let got = tuple_of(result, built);
    let want = tuple_of(second, w).union_prefer_right(tuple_of(first, v));
    assert forall|a: Name| got.dom().contains(a) <==> want.dom().contains(a) by {
        assert(result.to_set().contains(a) <==> first.to_set().contains(a)
            || second.to_set().contains(a));
    }
    assert forall|a: Name| got.dom().contains(a) implies got[a] == want[a] by {
        let i = result.index_of(a);
        assert(result[i] == a);
        lemma_value_at(result, built, i);
        assert(result.to_set().contains(a));
        assert(built[i] == built[i]);
    }
    assert(got =~= want);
}

/// `rename` with the values kept as they are: when each new name is at the
/// position of the attribute it renames, every attribute keeps its value.
pub proof fn theorem_rename_keeps_values(old: Seq<Name>, new: Seq<Name>, values: Seq<Val>, i: int)
    requires
        is_layout(old),
        is_layout(new),
        old.len() == new.len(),
        values.len() == old.len(),
        0 <= i < old.len(),
    ensures
        tuple_of(new, values)[new[i]] == tuple_of(old, values)[old[i]],
        tuple_of(new, values).dom() == new.to_set(),
{
    lemma_value_at(old, values, i);
    lemma_value_at(new, values, i);
    assert(tuple_of(new, values).dom() =~= new.to_set());
}

} // verus!
