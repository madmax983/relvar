//! How a tuple stores its values, and how operators build tuples from it.
//!
//! A tuple keeps its values in one shared slice, in the name order of its
//! heading's attributes, and takes the names from the heading. Tuples of one
//! relation share the heading, so no tuple stores a name (ADR 0014).

use crate::types::{Attributes, TupleType};
use crate::values::{ScalarValue, Tuple};
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cmp::Ordering;
use core::fmt;
use core::ops::Index;

/// The attribute values of a [`Tuple`], as a map from names to values.
///
/// A cheap view to copy around: it borrows the tuple. TTM Proscription 4:
/// values are identified by attribute name. Iteration goes by name, which
/// only makes it deterministic.
///
/// # Examples
///
/// ```
/// use relvar_core::tuple;
/// use relvar_core::values::ScalarValue;
///
/// let person = tuple! { name: "Alice", id: 1i64 };
/// let values = person.values();
///
/// assert_eq!(values["id"], ScalarValue::Int(1));
/// assert_eq!(values.get("age"), None);
/// for (name, value) in values {
///     println!("{name}: {value:?}");
/// }
/// ```
#[derive(Clone, Copy)]
pub struct TupleValues<'a> {
    attributes: &'a Attributes,
    values: &'a [ScalarValue],
}

impl<'a> TupleValues<'a> {
    pub(super) fn new(heading: &'a TupleType, values: &'a [ScalarValue]) -> Self {
        Self {
            attributes: heading.attributes(),
            values,
        }
    }

    /// The value of the attribute `name`, if there is one.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&'a ScalarValue> {
        self.values.get(self.attributes.position(name)?)
    }

    /// Whether there is an attribute `name`.
    #[must_use]
    pub fn contains_key(&self, name: &str) -> bool {
        self.attributes.contains_key(name)
    }

    /// How many attributes there are.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.values.len()
    }

    /// Whether there are none.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// Every name and value, by name.
    #[must_use]
    pub fn iter(&self) -> TupleValuesIter<'a> {
        TupleValuesIter {
            attributes: self.attributes.iter(),
            values: self.values.iter(),
        }
    }

    /// Every name, in name order.
    pub fn keys(&self) -> impl ExactSizeIterator<Item = &'a String> + Clone + use<'a> {
        self.attributes.keys()
    }

    /// Every value, in the order of [`keys`](Self::keys).
    pub fn values(&self) -> core::slice::Iter<'a, ScalarValue> {
        self.values.iter()
    }

    /// The values as an ordinary map, which copies them.
    #[must_use]
    pub fn to_map(&self) -> BTreeMap<String, ScalarValue> {
        self.iter()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect()
    }
}

/// Iterator over the names and values of a tuple, by name (see
/// [`TupleValues::iter`]).
#[derive(Clone)]
pub struct TupleValuesIter<'a> {
    attributes: crate::types::attributes::Iter<'a>,
    values: core::slice::Iter<'a, ScalarValue>,
}

impl<'a> Iterator for TupleValuesIter<'a> {
    type Item = (&'a String, &'a ScalarValue);

    fn next(&mut self) -> Option<Self::Item> {
        let (name, _) = self.attributes.next()?;
        Some((name, self.values.next()?))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.values.size_hint()
    }
}

impl ExactSizeIterator for TupleValuesIter<'_> {}

impl<'a> IntoIterator for TupleValues<'a> {
    type Item = (&'a String, &'a ScalarValue);
    type IntoIter = TupleValuesIter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl Index<&str> for TupleValues<'_> {
    type Output = ScalarValue;

    /// # Panics
    ///
    /// Panics if there is no attribute `name`, as indexing a map does. Use
    /// [`get`](TupleValues::get) when it may be missing.
    fn index(&self, name: &str) -> &ScalarValue {
        match self.get(name) {
            Some(value) => value,
            None => panic!("no attribute {name}"),
        }
    }
}

impl fmt::Debug for TupleValues<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

/// Equal when the names and the values are, whatever the headings' types.
impl PartialEq for TupleValues<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for TupleValues<'_> {}

impl PartialOrd for TupleValues<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// By the pairs of name and value in name order, as maps compare.
impl Ord for TupleValues<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.iter().cmp(other.iter())
    }
}

/// How an operator builds its result tuples: for each attribute of the
/// result heading, in name order, where the value comes from.
///
/// Working this out once per operation leaves nothing to look up by name
/// for each tuple.
#[derive(Debug)]
pub(crate) struct Layout<S> {
    heading: Arc<TupleType>,
    sources: Vec<S>,
}

impl<S> Layout<S> {
    /// A layout for tuples of `heading`, whose attribute `name` comes from
    /// `source(name)`. The caller guarantees that every attribute has a
    /// source, whose values are of the attribute's type.
    pub(crate) fn new(heading: Arc<TupleType>, source: impl FnMut(&str) -> Option<S>) -> Self {
        let sources: Vec<S> = heading
            .attribute_names()
            .map(String::as_str)
            .filter_map(source)
            .collect();
        debug_assert_eq!(
            sources.len(),
            heading.degree(),
            "every attribute has a source"
        );
        Self { heading, sources }
    }

    /// The tuple whose value from source `s` is `value(s)`.
    pub(crate) fn build(&self, value: impl FnMut(&S) -> ScalarValue) -> Tuple {
        let values = self.sources.iter().map(value).collect();
        Tuple::from_positional(Arc::clone(&self.heading), values)
    }
}

/// Moves the value at `position` out of `values` if nothing else shares
/// them, else copies it. A position may be taken only once.
pub(crate) fn take_value(values: &mut Arc<[ScalarValue]>, position: usize) -> ScalarValue {
    match Arc::get_mut(values) {
        Some(values) => core::mem::replace(&mut values[position], ScalarValue::Bool(false)),
        None => values[position].clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tuple;
    use alloc::format;
    use alloc::string::ToString;

    #[test]
    fn the_view_reads_like_a_map() {
        let t = tuple! { b: 2i64, a: "x" };
        let (view, map) = (t.values(), t.values().to_map());
        assert_eq!(view.len(), 2);
        assert!(!view.is_empty() && view.contains_key("a") && !view.contains_key("c"));
        assert!(view.keys().eq(map.keys()));
        assert!(view.values().eq(map.values()));
        assert!(view.iter().eq(map.iter()));
        assert_eq!(view.iter().len(), 2);
        assert_eq!(view["b"], map["b"]);
        assert_eq!(view.get("c"), None);
        assert_eq!(format!("{view:?}"), format!("{map:?}"));
    }

    #[test]
    fn views_compare_like_maps() {
        let tuples = [
            tuple! { a: 1i64, b: 2i64 },
            tuple! { a: 1i64, b: 3i64 },
            tuple! { a: 1i64, c: 0i64 },
            tuple! { a: 1i64 },
        ];
        for x in &tuples {
            for y in &tuples {
                let maps = (x.values().to_map(), y.values().to_map());
                assert_eq!(x.values().cmp(&y.values()), maps.0.cmp(&maps.1));
                assert_eq!(x.values() == y.values(), maps.0 == maps.1);
            }
        }
    }

    #[test]
    #[should_panic(expected = "no attribute c")]
    fn indexing_a_missing_attribute_panics() {
        let _ = &tuple! { a: 1i64 }.values()["c"];
    }

    #[test]
    fn taking_a_value_leaves_other_owners_alone() {
        let text = ScalarValue::String("x".to_string());
        let mut values: Arc<[ScalarValue]> = Arc::new([text.clone()]);
        let shared = Arc::clone(&values);
        assert_eq!(take_value(&mut values, 0), text);
        assert_eq!(shared[0], text);
        drop(shared);
        assert_eq!(take_value(&mut values, 0), text);
        assert_ne!(values[0], text, "moved out, not copied");
    }
}
