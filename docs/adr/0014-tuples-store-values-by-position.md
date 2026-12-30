# ADR 0014: Tuples store values by position

- Status: proposed
- Date: 2026-12-30

## Context

A `Tuple` held a `BTreeMap<String, ScalarValue>`, so each tuple had its own
copy of every attribute name. Decoding, copying, hashing or joining tuples
spent most of its time on those names, although all tuples of a relation
have the same ones (issue #1273 has a scan profile).

## Decision

A tuple holds its heading (`Arc<TupleType>`, shared by the tuples of a
relation) and its values (`Arc<[ScalarValue]>`), the value of each attribute
at the attribute's position in name order. The names are in the heading only.

- **Copying a tuple** is two reference counts.
- **Operators** work out once per operation where each result attribute comes
  from (`Layout` in `values/tuple_values.rs`), then copy values by position.
  `rename` shares the values outright when the order of the names is unchanged.
- **Reading from the heap** (`Tuple::values_seed`) compares the stored names
  with the heading's instead of allocating them. The stored format is
  unchanged.
- **Relations** give their own heading to a tuple that was built with an equal
  one, so a relation holds one heading.

Positions are not visible outside the crate. Attributes are still reached by
name only (RM Proscription 1).

## API changes

- `Tuple::values()` returns `TupleValues`, a view that reads like a map
  (`get`, `iter`, `keys`, `values`, indexing). `to_map()` gives a `BTreeMap`.
- `TupleType::attributes()` returns `&Attributes`, which reads like a map too.
- `Relation::remove` and `Tuple::values_seed` are new.

## Proof and tests

- **Verus** (`verify/verus/positional.rs`): comparing by position is tuple
  equality, checking types by position is conformance, and copying by layout
  builds the tuple the algebra defines.
- **Refinement tests** compare every operator with the reference model, whose
  tuples are maps.
- Unit tests compare the views with maps, and check that decoding rejects
  missing, extra, misnamed and mistyped values.

## Performance

Medians on 1,000 tuples, `relvar-core/benches/algebra.rs`, one machine:

| Benchmark | before | after |
|---|---:|---:|
| `project` | 284–311 µs | 118–126 µs |
| `project_wide` | 12.7 ms | 1.2 ms |
| `rename` | 497–512 µs | 57–59 µs |
| `extend` | 588 µs | 257 µs |
| `union` | 564–570 µs | 65–66 µs |
| `intersect` | 479 µs | 52 µs |
| `difference` | 593 µs | 78 µs |
| `divide` | 6.6 ms | 1.4 ms |
| `join` (100 tuples) | 1.1 ms | 0.27 ms |
| `summarize` | 33–48 µs | 31–39 µs |

The first read of 10,000 tuples from files takes 4.7–6.4 ms instead of 7.6 ms.
A relation of 2^20 four-attribute tuples built with `tuple!` takes 274 bytes a
tuple instead of 1,778.

## Consequences

- Finding an attribute by name searches the heading: one by one up to eight
  attributes, then by binary search.
- `Tuple::set` copies the values if another tuple shares them.
- `Tuple::values().clone()` copies the view, not the values. Code that wants a
  map calls `to_map()`.
