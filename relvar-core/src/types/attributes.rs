//! The attributes of a heading, stored for lookup by position.

use crate::types::ScalarType;
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Headings with at most this many attributes are searched one by one,
/// which is faster than a binary search for so few short names.
const LINEAR_SEARCH_DEGREE: usize = 8;

/// The attributes of a [`TupleType`](crate::types::TupleType): a map from
/// attribute names to scalar types.
///
/// TTM Proscription 4: attributes have no order. Iteration goes by name,
/// which only makes it deterministic. The position of an attribute in that
/// iteration is where a [`Tuple`](crate::values::Tuple) of the heading keeps
/// its value; it never leaves the crate.
///
/// # Examples
///
/// ```
/// use relvar_core::types::{ScalarType, TupleType};
///
/// let heading = TupleType::new()
///     .with_attribute("name", ScalarType::String)
///     .with_attribute("id", ScalarType::Int);
/// let attributes = heading.attributes();
///
/// assert_eq!(attributes.get("id"), Some(&ScalarType::Int));
/// assert_eq!(attributes.keys().collect::<Vec<_>>(), ["id", "name"]);
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Attributes {
    /// Sorted by name, without duplicates.
    entries: Vec<(String, ScalarType)>,
}

impl Attributes {
    /// The position of the attribute `name` in name order.
    pub(crate) fn position(&self, name: &str) -> Option<usize> {
        if self.entries.len() <= LINEAR_SEARCH_DEGREE {
            self.entries.iter().position(|(known, _)| known == name)
        } else {
            self.search(name).ok()
        }
    }

    fn search(&self, name: &str) -> Result<usize, usize> {
        self.entries
            .binary_search_by(|(known, _)| known.as_str().cmp(name))
    }

    /// Adds an attribute, or changes the type of the one with that name.
    pub(crate) fn insert(&mut self, name: String, ty: ScalarType) {
        match self.search(&name) {
            Ok(position) => self.entries[position].1 = ty,
            Err(position) => self.entries.insert(position, (name, ty)),
        }
    }

    /// The type of the attribute `name`, if there is one.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&ScalarType> {
        self.position(name)
            .map(|position| &self.entries[position].1)
    }

    /// Whether there is an attribute `name`.
    #[must_use]
    pub fn contains_key(&self, name: &str) -> bool {
        self.position(name).is_some()
    }

    /// How many attributes there are.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether there are none.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Every name and type, by name.
    pub fn iter(&self) -> Iter<'_> {
        self.entries.iter().map(as_pair)
    }

    /// Every name, in name order.
    pub fn keys(&self) -> impl ExactSizeIterator<Item = &String> + Clone {
        self.entries.iter().map(|(name, _)| name)
    }

    /// Every type, in the order of [`keys`](Self::keys).
    pub fn values(&self) -> impl ExactSizeIterator<Item = &ScalarType> + Clone {
        self.entries.iter().map(|(_, ty)| ty)
    }

    /// The attributes as an ordinary map.
    #[must_use]
    pub fn to_map(&self) -> BTreeMap<String, ScalarType> {
        self.entries.iter().cloned().collect()
    }
}

/// Iterator over the names and types of [`Attributes`].
pub type Iter<'a> = core::iter::Map<
    core::slice::Iter<'a, (String, ScalarType)>,
    fn(&'a (String, ScalarType)) -> (&'a String, &'a ScalarType),
>;

fn as_pair(entry: &(String, ScalarType)) -> (&String, &ScalarType) {
    (&entry.0, &entry.1)
}

impl<'a> IntoIterator for &'a Attributes {
    type Item = (&'a String, &'a ScalarType);
    type IntoIter = Iter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl From<BTreeMap<String, ScalarType>> for Attributes {
    fn from(map: BTreeMap<String, ScalarType>) -> Self {
        // A `BTreeMap` yields its keys sorted and once each.
        Self {
            entries: map.into_iter().collect(),
        }
    }
}

/// Serialized as the map it stands for.
impl Serialize for Attributes {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(self.iter())
    }
}

impl<'de> Deserialize<'de> for Attributes {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        BTreeMap::deserialize(deserializer).map(Self::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;

    /// `a0`, `a1`, ... inserted last to first.
    fn attributes(degree: usize) -> Attributes {
        let mut attributes = Attributes::default();
        for i in (0..degree).rev() {
            attributes.insert(alloc::format!("a{i:02}"), ScalarType::Int);
        }
        attributes
    }

    #[test]
    fn positions_follow_name_order_at_every_degree() {
        for degree in [0, 1, LINEAR_SEARCH_DEGREE, LINEAR_SEARCH_DEGREE + 1, 40] {
            let attributes = attributes(degree);
            assert_eq!(attributes.len(), degree);
            assert_eq!(attributes.is_empty(), degree == 0);
            for (position, name) in attributes.keys().enumerate() {
                assert_eq!(attributes.position(name), Some(position));
                assert_eq!(*name, alloc::format!("a{position:02}"));
            }
            assert!(!attributes.contains_key("b"));
        }
    }

    #[test]
    fn inserting_a_name_again_changes_its_type() {
        let mut attributes = attributes(2);
        attributes.insert("a01".to_string(), ScalarType::Bool);
        assert_eq!(attributes.len(), 2);
        assert_eq!(attributes.get("a01"), Some(&ScalarType::Bool));
        assert_eq!(
            attributes.values().collect::<Vec<_>>(),
            [&ScalarType::Int, &ScalarType::Bool]
        );
    }

    #[test]
    fn the_wire_format_is_the_maps() {
        let attributes = attributes(3);
        let map = attributes.to_map();
        let bytes = postcard::to_allocvec(&attributes).unwrap();
        assert_eq!(bytes, postcard::to_allocvec(&map).unwrap());
        assert_eq!(
            postcard::from_bytes::<Attributes>(&bytes).unwrap(),
            attributes
        );
        assert_eq!(Attributes::from(map), attributes);
    }
}
