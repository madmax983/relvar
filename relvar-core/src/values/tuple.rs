//! Tuple values for the relational model.
//!
//! A tuple is a set of attribute-value pairs that conforms to a tuple type.
//! This module provides the [`Tuple`] struct and the `tuple!` macro for
//! convenient tuple creation.
//!
//! # TTM Compliance
//!
//! - **Proscription 1**: No NULL values - all attributes must have values
//! - **Proscription 4**: No attribute ordering - attributes identified by name
//! - Tuple equality is based on attribute values, not physical identity
//!
//! # Example
//!
//! ```
//! use relvar_core::tuple;
//! use relvar_core::values::ScalarValue;
//!
//! // Create a tuple using the macro
//! let employee = tuple! {
//!     emp_id: 1i64,
//!     name: "Alice",
//!     active: true,
//! };
//!
//! assert_eq!(employee.degree(), 3);
//! assert_eq!(employee.get("name"), Some(&ScalarValue::String("Alice".to_string())));
//! ```

use crate::types::TupleType;
use crate::values::tuple_values::take_value;
use crate::values::{ScalarValue, TupleValues};
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::string::ToString;
use alloc::sync::Arc;
use alloc::vec::Vec;
use serde::de::{DeserializeSeed, Deserializer, Error as _, MapAccess, Visitor};
use serde::ser::SerializeStruct;
use serde::{Deserialize, Serialize, Serializer};
use thiserror::Error;

pub(crate) mod arc_serde {
    use alloc::sync::Arc;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    /// Helper for Serde to serialize an `Arc<T>` transparently.
    ///
    /// This exists because `Tuple` stores its `TupleType` in an `Arc` for performance,
    /// but the default Serde serialization would fail or create nested structures. This ensures
    /// the underlying type is serialized cleanly.
    ///
    /// # Errors
    /// Yields a Serde error if the inner value cannot be serialized.
    /// # Examples
    ///
    /// ```
    /// use relvar_core::types::{TupleType, ScalarType};
    /// use std::sync::Arc;
    /// // Internally used by serde
    /// ```
    pub fn serialize<S, T>(val: &Arc<T>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
        T: Serialize,
    {
        T::serialize(val, serializer)
    }

    /// Helper for Serde to deserialize directly into an `Arc<T>`.
    ///
    /// This exists to rehydrate a `Tuple` from disk seamlessly wrapped in an `Arc` for fast
    /// memory sharing, rather than allocating a new unshared heap pointer.
    ///
    /// # Errors
    /// Yields a Serde error if the inner value cannot be deserialized.
    /// # Examples
    ///
    /// ```
    /// use relvar_core::types::{TupleType, ScalarType};
    /// use std::sync::Arc;
    /// // Internally used by serde
    /// ```
    pub fn deserialize<'de, D, T>(deserializer: D) -> Result<Arc<T>, D::Error>
    where
        D: Deserializer<'de>,
        T: Deserialize<'de>,
    {
        let val = T::deserialize(deserializer)?;
        Ok(Arc::new(val))
    }
}

/// Errors that can occur when creating or modifying tuples.
#[derive(Debug, Error)]
pub enum TupleError {
    /// An attribute name was provided that doesn't exist in the tuple type.
    #[error("Attribute '{0}' not found in tuple type")]
    AttributeNotFound(String),

    /// A value's type doesn't match the expected type for its attribute.
    #[error("Type mismatch for attribute '{0}': expected {1:?}, got {2:?}")]
    TypeMismatch(String, String, String),

    /// An attribute defined in the tuple type has no corresponding value.
    ///
    /// This enforces TTM Proscription 1 (no NULL values).
    #[error("Missing value for attribute '{0}'")]
    MissingValue(String),
}

/// A tuple value that conforms to a tuple type.
///
/// A tuple is an unordered set of attribute-value pairs. Each attribute
/// has a name and a scalar value. The tuple must conform to its tuple type,
/// meaning all attributes defined in the type must be present with values
/// of the correct types.
///
/// # No NULL Values
///
/// Per TTM Proscription 1, every attribute must have a value. Attempting to
/// create a tuple with missing attributes will result in an error.
///
/// # Equality
///
/// Two tuples are equal if and only if they have the same tuple type and
/// all their attribute values are equal. The order of insertion does not
/// affect equality.
///
/// # Examples
///
/// ```
/// use relvar_core::tuple;
/// use relvar_core::values::ScalarValue;
///
/// let person = tuple! {
///     id: 1i64,
///     name: "Alice",
///     age: 30i64,
/// };
///
/// // Access values by attribute name
/// assert_eq!(person.get("id"), Some(&ScalarValue::Int(1)));
///
/// // Use typed access
/// let age: i64 = person.get_typed("age").unwrap();
/// assert_eq!(age, 30);
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "TupleUnchecked")]
pub struct Tuple {
    /// The tuple type (heading) that this tuple conforms to.
    tuple_type: Arc<TupleType>,
    /// The attribute values, in the name order of the heading's attributes:
    /// one per attribute, each of its attribute's type. The names are in the
    /// heading only. Shared between clones and copied on the first write, so
    /// cloning a tuple allocates nothing (ADR 0014).
    values: Arc<[ScalarValue]>,
}

/// Serialized as the heading and a map from names to values: the shape of
/// `TupleUnchecked`.
impl Serialize for Tuple {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        struct Values<'a>(TupleValues<'a>);
        impl Serialize for Values<'_> {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.collect_map(self.0)
            }
        }
        let mut wire = serializer.serialize_struct("Tuple", 2)?;
        wire.serialize_field("tuple_type", self.tuple_type.as_ref())?;
        wire.serialize_field("values", &Values(self.values()))?;
        wire.end()
    }
}

/// Wire shape of [`Tuple`]: decoded first, then validated by `TryFrom` so a
/// deserialized tuple upholds every invariant [`Tuple::new`] does. Field names
/// match [`Tuple`]'s, so the serialized format is unchanged.
#[derive(Deserialize)]
struct TupleUnchecked {
    #[serde(with = "arc_serde")]
    tuple_type: Arc<TupleType>,
    values: BTreeMap<String, ScalarValue>,
}

impl TryFrom<TupleUnchecked> for Tuple {
    type Error = TupleError;

    /// Accepts the decoded tuple only if its values exactly conform to its
    /// heading: the same attribute names, each value of its declared type.
    fn try_from(unchecked: TupleUnchecked) -> Result<Self, Self::Error> {
        Self::from_map(unchecked.tuple_type, unchecked.values)
    }
}

/// Checks that `values` exactly conforms to `tuple_type`: no value for an
/// attribute outside the heading, every value of its attribute's type, and
/// (TTM Proscription 1) a value for every attribute of the heading.
///
/// # Errors
///
/// The first violation found, as the same [`TupleError`] variant
/// [`Tuple::new`] reports for it.
fn check_conformance(
    tuple_type: &TupleType,
    values: &BTreeMap<String, ScalarValue>,
) -> Result<(), TupleError> {
    for (attr_name, value) in values {
        let expected_type = tuple_type
            .get_attribute_type(attr_name)
            .ok_or_else(|| TupleError::AttributeNotFound(attr_name.clone()))?;
        if !value.is_type(expected_type) {
            return Err(TupleError::TypeMismatch(
                attr_name.clone(),
                expected_type.name().to_string(),
                value.scalar_type().name().to_string(),
            ));
        }
    }
    // Every value names a heading attribute, so equal counts mean every
    // heading attribute has a value.
    if values.len() != tuple_type.degree()
        && let Some(missing) = tuple_type
            .attribute_names()
            .find(|name| !values.contains_key(name.as_str()))
    {
        return Err(TupleError::MissingValue(missing.clone()));
    }
    Ok(())
}

impl Tuple {
    /// Creates a new tuple from a type and values.
    ///
    /// Validates that all attributes defined in the tuple type have
    /// corresponding values and that all values match their expected types.
    ///
    /// # Arguments
    ///
    /// * `tuple_type` - The tuple type (heading) this tuple must conform to
    /// * `values` - A map of attribute names to scalar values. Can be HashMap or BTreeMap (via IntoIterator)
    ///
    /// # Errors
    ///
    /// - [`TupleError::MissingValue`] - An attribute has no value (violates Proscription 1)
    /// - [`TupleError::AttributeNotFound`] - A value is provided for an undefined attribute
    /// - [`TupleError::TypeMismatch`] - A value's type doesn't match the attribute type
    ///
    /// # Examples
    ///
    /// ```
    /// use relvar_core::types::{TupleType, ScalarType};
    /// use relvar_core::values::{Tuple, ScalarValue};
    /// use relvar_core::collections::HashMap;
    ///
    /// let tuple_type = TupleType::new()
    ///     .with_attribute("id", ScalarType::Int)
    ///     .with_attribute("name", ScalarType::String);
    ///
    /// let mut values = HashMap::new();
    /// values.insert("id".to_string(), ScalarValue::Int(1));
    /// values.insert("name".to_string(), ScalarValue::String("Alice".to_string()));
    ///
    /// let tuple = Tuple::new(tuple_type, values).unwrap();
    /// assert_eq!(tuple.degree(), 2);
    /// ```
    /// # Examples
    ///
    /// ```
    /// use relvar_core::values::{Tuple, ScalarValue};
    /// use relvar_core::types::{TupleType, ScalarType};
    /// use std::collections::BTreeMap;
    ///
    /// let heading = TupleType::new()
    ///     .with_attribute("id", ScalarType::Int)
    ///     .with_attribute("name", ScalarType::String);
    ///
    /// let mut values = BTreeMap::new();
    /// values.insert("id".to_string(), ScalarValue::Int(1));
    /// values.insert("name".to_string(), ScalarValue::String("Alice".to_string()));
    ///
    /// let tuple = Tuple::new(heading, values).unwrap();
    /// assert_eq!(tuple.degree(), 2);
    /// ```
    pub fn new<T, M>(tuple_type: T, values: M) -> Result<Self, TupleError>
    where
        T: Into<Arc<TupleType>>,
        M: IntoIterator<Item = (String, ScalarValue)>,
    {
        let tuple_type: Arc<TupleType> = tuple_type.into();
        let attributes = tuple_type.attributes();
        let mut slots: Vec<Option<ScalarValue>> = Vec::new();
        slots.resize_with(attributes.len(), || None);

        for (attr_name, value) in values {
            let position = attributes.position(&attr_name);
            let slot = position.and_then(|p| slots.get_mut(p));
            let (Some(slot), Some(expected_type)) = (slot, attributes.get(&attr_name)) else {
                return Err(TupleError::AttributeNotFound(attr_name));
            };
            if !value.is_type(expected_type) {
                return Err(TupleError::TypeMismatch(
                    attr_name,
                    expected_type.name().to_string(),
                    value.scalar_type().name().to_string(),
                ));
            }
            *slot = Some(value);
        }

        // TTM Proscription 1: every attribute has a value.
        let values = attributes
            .keys()
            .zip(slots)
            .map(|(name, slot)| slot.ok_or_else(|| TupleError::MissingValue(name.clone())))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self::from_positional(tuple_type, values.into()))
    }

    /// Creates a tuple from an owned map of attribute values.
    ///
    /// Accepts and rejects exactly what [`Tuple::new`] does, with the same
    /// errors. The map is already sorted by name, so each value is matched
    /// with its attribute without a lookup.
    ///
    /// TTM: RM Proscription 4 (no nulls) and the TUPLE type generator; the
    /// check is proved exact by `lemma_conformance_check_exact` in
    /// `verify/verus/model.rs`.
    ///
    /// # Examples
    ///
    /// ```
    /// use relvar_core::types::{ScalarType, TupleType};
    /// use relvar_core::values::{ScalarValue, Tuple};
    /// use std::collections::BTreeMap;
    ///
    /// let heading = TupleType::new()
    ///     .with_attribute("id", ScalarType::Int)
    ///     .with_attribute("name", ScalarType::String);
    ///
    /// let mut values = BTreeMap::new();
    /// values.insert("id".to_string(), ScalarValue::Int(1));
    /// values.insert("name".to_string(), ScalarValue::String("Alice".to_string()));
    ///
    /// let tuple = Tuple::from_map(heading, values).unwrap();
    /// assert_eq!(tuple.get("id"), Some(&ScalarValue::Int(1)));
    /// ```
    ///
    /// # Errors
    ///
    /// - [`TupleError::AttributeNotFound`] if `values` names an attribute the
    ///   heading does not have.
    /// - [`TupleError::TypeMismatch`] if a value is not of its attribute's
    ///   type.
    /// - [`TupleError::MissingValue`] if an attribute of the heading has no
    ///   value.
    pub fn from_map<T>(
        tuple_type: T,
        values: BTreeMap<String, ScalarValue>,
    ) -> Result<Self, TupleError>
    where
        T: Into<Arc<TupleType>>,
    {
        let tuple_type: Arc<TupleType> = tuple_type.into();
        check_conformance(&tuple_type, &values)?;
        // Conforming means the same names, and both sides are sorted by name.
        let values = values.into_values().collect::<Vec<_>>();
        Ok(Self::from_positional(tuple_type, values.into()))
    }

    /// Decodes the serialized values of one tuple of the known `heading`:
    /// what follows the heading in a serialized [`Tuple`].
    ///
    /// Accepts the map a tuple serializes its values as: every attribute of
    /// the heading once, in name order, with a value of its type. It checks
    /// the names in place, so decoding allocates only the values.
    ///
    /// # Examples
    ///
    /// ```
    /// use relvar_core::tuple;
    /// use relvar_core::values::Tuple;
    /// use serde::de::DeserializeSeed;
    /// use std::sync::Arc;
    ///
    /// let tuple = tuple! { id: 1i64, name: "Alice" };
    /// let bytes = postcard::to_allocvec(&tuple).unwrap();
    /// let heading_len = postcard::to_allocvec(tuple.tuple_type()).unwrap().len();
    ///
    /// let heading = Arc::new(tuple.tuple_type().clone());
    /// let mut values = postcard::Deserializer::from_bytes(&bytes[heading_len..]);
    /// let decoded = Tuple::values_seed(&heading).deserialize(&mut values).unwrap();
    /// assert_eq!(decoded, tuple);
    /// ```
    pub fn values_seed<'de>(
        heading: &Arc<TupleType>,
    ) -> impl DeserializeSeed<'de, Value = Self> + use<'de, '_> {
        ValuesSeed(heading)
    }

    /// Creates a tuple from its values by position, without checking them.
    ///
    /// The caller guarantees that `values` has one value for each attribute
    /// of `tuple_type`, in name order, each of its attribute's type. If not,
    /// the tuple breaks RM Prescription 9 (memory safety is not at stake).
    pub(crate) fn from_positional(tuple_type: Arc<TupleType>, values: Arc<[ScalarValue]>) -> Self {
        debug_assert_eq!(values.len(), tuple_type.degree());
        Self { tuple_type, values }
    }

    /// The values, in the name order of the heading's attributes.
    pub(crate) fn positional(&self) -> &[ScalarValue] {
        &self.values
    }

    /// [`positional`](Self::positional), to share with another tuple.
    pub(crate) fn positional_arc(&self) -> &Arc<[ScalarValue]> {
        &self.values
    }

    /// [`positional`](Self::positional), giving up the tuple.
    pub(crate) fn into_positional(self) -> Arc<[ScalarValue]> {
        self.values
    }

    /// Takes `heading`, which must equal the tuple's own, as the shared copy
    /// to keep. The tuples of a relation all hold the relation's heading, so
    /// that comparing two of them compares pointers and the other copies can
    /// be freed.
    pub(crate) fn share_heading(&mut self, heading: &Arc<TupleType>) {
        debug_assert_eq!(&self.tuple_type, heading);
        self.tuple_type = Arc::clone(heading);
    }

    /// Get the tuple type
    /// # Examples
    ///
    /// ```
    /// use relvar_core::tuple;
    ///
    /// let t = tuple!{ id: 1i64 };
    /// assert_eq!(t.tuple_type().degree(), 1);
    /// ```
    pub fn tuple_type(&self) -> &TupleType {
        &self.tuple_type
    }

    /// The shared handle to this tuple's heading.
    ///
    /// Crate-internal: lets bulk constructors cache a heading they have
    /// already validated by *holding* a clone of the `Arc` (so its address
    /// cannot be freed and reused) and comparing with [`Arc::ptr_eq`].
    pub(crate) fn tuple_type_arc(&self) -> &Arc<TupleType> {
        &self.tuple_type
    }

    /// Get a value by attribute name
    /// # Examples
    ///
    /// ```
    /// use relvar_core::tuple;
    /// use relvar_core::values::ScalarValue;
    ///
    /// let t = tuple!{ id: 1i64 };
    /// assert_eq!(t.get("id"), Some(&ScalarValue::Int(1)));
    /// assert_eq!(t.get("name"), None);
    /// ```
    pub fn get(&self, attr_name: &str) -> Option<&ScalarValue> {
        self.values().get(attr_name)
    }

    /// Get a typed value by attribute name.
    /// Extracts the value by reference to avoid allocating or cloning the `ScalarValue` enum wrapper.
    /// # Examples
    ///
    /// ```
    /// use relvar_core::tuple;
    ///
    /// let t = tuple!{ id: 1i64, active: true };
    /// assert_eq!(t.get_typed::<i64>("id"), Some(1));
    /// assert_eq!(t.get_typed::<bool>("active"), Some(true));
    /// ```
    pub fn get_typed<T>(&self, attr_name: &str) -> Option<T>
    where
        T: for<'a> TryFrom<&'a ScalarValue>,
    {
        self.get(attr_name).and_then(|v| T::try_from(v).ok())
    }

    /// Get all attribute names
    /// # Examples
    ///
    /// ```
    /// use relvar_core::tuple;
    ///
    /// let t = tuple!{ a: 1i64, b: 2i64 };
    /// let names: Vec<_> = t.attribute_names().collect();
    /// assert_eq!(names, vec!["a", "b"]);
    /// ```
    pub fn attribute_names(&self) -> impl Iterator<Item = &String> {
        self.tuple_type.attribute_names()
    }

    /// Get all values, as a map from attribute names to values
    /// # Examples
    ///
    /// ```
    /// use relvar_core::tuple;
    /// use relvar_core::values::ScalarValue;
    ///
    /// let t = tuple!{ id: 1i64 };
    /// let map = t.values();
    /// assert_eq!(map.len(), 1);
    /// assert_eq!(map.get("id"), Some(&ScalarValue::Int(1)));
    /// ```
    pub fn values(&self) -> TupleValues<'_> {
        TupleValues::new(&self.tuple_type, &self.values)
    }

    /// Consumes the tuple and returns its values
    /// # Examples
    ///
    /// ```
    /// use relvar_core::tuple;
    /// use relvar_core::values::ScalarValue;
    ///
    /// let t = tuple!{ id: 1i64 };
    /// let map = t.into_values();
    /// assert_eq!(map.len(), 1);
    /// assert_eq!(map.get("id"), Some(&ScalarValue::Int(1)));
    /// ```
    pub fn into_values(mut self) -> BTreeMap<String, ScalarValue> {
        let names = self.tuple_type.attribute_names().enumerate();
        names
            .map(|(position, name)| (name.clone(), take_value(&mut self.values, position)))
            .collect()
    }

    /// Get the degree (number of attributes)
    /// # Examples
    ///
    /// ```
    /// use relvar_core::tuple;
    ///
    /// let t = tuple!{ a: 1i64, b: 2i64 };
    /// assert_eq!(t.degree(), 2);
    /// ```
    pub fn degree(&self) -> usize {
        self.values.len()
    }

    /// Check if this tuple conforms to a given tuple type
    /// # Examples
    ///
    /// ```
    /// use relvar_core::tuple;
    /// use relvar_core::types::{TupleType, ScalarType};
    ///
    /// let t = tuple!{ id: 1i64 };
    ///
    /// let correct_heading = TupleType::new().with_attribute("id", ScalarType::Int);
    /// assert!(t.conforms_to(&correct_heading));
    ///
    /// let wrong_heading = TupleType::new().with_attribute("id", ScalarType::String);
    /// assert!(!t.conforms_to(&wrong_heading));
    /// ```
    pub fn conforms_to(&self, tuple_type: &TupleType) -> bool {
        // Both sides are in name order, so equal headings match pairwise.
        self.degree() == tuple_type.degree()
            && self
                .values()
                .iter()
                .zip(tuple_type.attributes())
                .all(|((name, value), (expected, ty))| name == expected && value.is_type(ty))
    }

    /// Set a value for an attribute (mutable)
    /// # Examples
    ///
    /// ```
    /// use relvar_core::tuple;
    /// use relvar_core::values::ScalarValue;
    ///
    /// let mut t = tuple!{ id: 1i64 };
    /// t.set("id".to_string(), ScalarValue::Int(2)).unwrap();
    ///
    /// assert_eq!(t.get_typed::<i64>("id"), Some(2));
    /// ```
    pub fn set(&mut self, attr_name: String, value: ScalarValue) -> Result<(), TupleError> {
        let attributes = self.tuple_type.attributes();
        let (Some(position), Some(expected_type)) =
            (attributes.position(&attr_name), attributes.get(&attr_name))
        else {
            return Err(TupleError::AttributeNotFound(attr_name));
        };
        if !value.is_type(expected_type) {
            return Err(TupleError::TypeMismatch(
                attr_name,
                expected_type.name().to_string(),
                value.scalar_type().name().to_string(),
            ));
        }

        Arc::make_mut(&mut self.values)[position] = value;
        Ok(())
    }
}

/// See [`Tuple::values_seed`].
struct ValuesSeed<'a>(&'a Arc<TupleType>);

impl<'de> DeserializeSeed<'de> for ValuesSeed<'_> {
    type Value = Tuple;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Tuple, D::Error> {
        deserializer.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for ValuesSeed<'_> {
    type Value = Tuple;

    fn expecting(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("a value for each attribute of the heading, in name order")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Tuple, A::Error> {
        let mut values = Vec::with_capacity(self.0.degree());
        for (name, ty) in self.0.attributes() {
            if map.next_key_seed(ExpectedName(name))?.is_none() {
                return Err(A::Error::custom(TupleError::MissingValue(name.clone())));
            }
            let value: ScalarValue = map.next_value()?;
            if !value.is_type(ty) {
                return Err(A::Error::custom(TupleError::TypeMismatch(
                    name.clone(),
                    ty.name().to_string(),
                    value.scalar_type().name().to_string(),
                )));
            }
            values.push(value);
        }
        if let Some(name) = map.next_key::<String>()? {
            return Err(A::Error::custom(TupleError::AttributeNotFound(name)));
        }
        Ok(Tuple::from_positional(Arc::clone(self.0), values.into()))
    }
}

/// Decodes a string that must be this name, without copying it.
struct ExpectedName<'a>(&'a str);

impl<'de> DeserializeSeed<'de> for ExpectedName<'_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_str(self)
    }
}

impl Visitor<'_> for ExpectedName<'_> {
    type Value = ();

    fn expecting(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "the attribute {}", self.0)
    }

    fn visit_str<E: serde::de::Error>(self, name: &str) -> Result<(), E> {
        if name == self.0 {
            Ok(())
        } else {
            Err(E::invalid_value(serde::de::Unexpected::Str(name), &self))
        }
    }
}

impl core::hash::Hash for Tuple {
    fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
        // Values only, in attribute-name order. Equal tuples have equal
        // values in that order, which is all `Hash` needs, and tuples in one
        // relation share a heading, so hashing it too would cost time on
        // every tuple and tell none of them apart. Tuples that differ only
        // in heading may collide; `Eq` tells them apart.
        self.values.len().hash(state);
        for value in self.values.iter() {
            value.hash(state);
        }
    }
}

impl PartialOrd for Tuple {
    fn partial_cmp(&self, other: &Self) -> Option<core::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// A deterministic total order on tuples, consistent with `Eq`: by heading
/// (see [`TupleType`]'s `Ord`), then by the attribute values in
/// attribute-name order (using [`ScalarValue`]'s `Ord`).
///
/// The order carries no relational meaning; it exists so tuples (and the
/// relation values containing them) can be sorted canonically.
impl Ord for Tuple {
    fn cmp(&self, other: &Self) -> core::cmp::Ordering {
        let headings = if Arc::ptr_eq(&self.tuple_type, &other.tuple_type) {
            core::cmp::Ordering::Equal
        } else {
            self.tuple_type.as_ref().cmp(other.tuple_type.as_ref())
        };
        // Equal headings imply equal names, so this compares the values
        // attribute by attribute.
        headings.then_with(|| self.values.cmp(&other.values))
    }
}

/// Enables zero-copy extraction of string attributes from a Tuple.
/// This prevents unnecessary heap allocations when borrowing as `&str` is sufficient.
impl<'a> TryFrom<&'a ScalarValue> for &'a str {
    type Error = ();
    fn try_from(value: &'a ScalarValue) -> Result<Self, Self::Error> {
        match value {
            ScalarValue::String(v) => Ok(v.as_str()),
            _ => Err(()),
        }
    }
}

/// Helper macro for creating tuples
#[macro_export]
macro_rules! tuple {
    ($($name:ident: $value:expr),* $(,)?) => {{
        // `$crate` (not bare `crate`): this macro is `#[macro_export]`ed, so
        // it expands in downstream crates where `crate` would resolve there.
        use $crate::collections::HashMap;
        let mut type_builder = $crate::types::TupleType::new();
        let mut values = HashMap::new();

        $(
            let value = $crate::values::ScalarValue::from($value);
            type_builder = type_builder.with_attribute(stringify!($name), value.scalar_type());
            values.insert(stringify!($name).to_string(), value);
        )*

        $crate::values::Tuple::new(type_builder, values).unwrap()
    }};
}

// Implement From for common types to ScalarValue
impl From<i64> for ScalarValue {
    fn from(v: i64) -> Self {
        ScalarValue::Int(v)
    }
}

impl From<f64> for ScalarValue {
    fn from(v: f64) -> Self {
        ScalarValue::Float(v)
    }
}

impl From<String> for ScalarValue {
    fn from(v: String) -> Self {
        ScalarValue::String(v)
    }
}

impl From<&str> for ScalarValue {
    fn from(v: &str) -> Self {
        ScalarValue::String(v.to_string())
    }
}

impl From<bool> for ScalarValue {
    fn from(v: bool) -> Self {
        ScalarValue::Bool(v)
    }
}

impl From<Vec<u8>> for ScalarValue {
    fn from(v: Vec<u8>) -> Self {
        ScalarValue::Bytes(v)
    }
}

// Implement TryFrom for extracting typed values
impl TryFrom<ScalarValue> for i64 {
    type Error = ();
    fn try_from(value: ScalarValue) -> Result<Self, Self::Error> {
        match value {
            ScalarValue::Int(v) => Ok(v),
            _ => Err(()),
        }
    }
}

impl TryFrom<ScalarValue> for f64 {
    type Error = ();
    fn try_from(value: ScalarValue) -> Result<Self, Self::Error> {
        match value {
            ScalarValue::Float(v) => Ok(v),
            _ => Err(()),
        }
    }
}

impl TryFrom<ScalarValue> for String {
    type Error = ();
    fn try_from(mut value: ScalarValue) -> Result<Self, Self::Error> {
        match value {
            ScalarValue::String(ref mut v) => Ok(core::mem::take(v)),
            _ => Err(()),
        }
    }
}

impl TryFrom<ScalarValue> for bool {
    type Error = ();
    fn try_from(value: ScalarValue) -> Result<Self, Self::Error> {
        match value {
            ScalarValue::Bool(v) => Ok(v),
            _ => Err(()),
        }
    }
}

impl TryFrom<ScalarValue> for Vec<u8> {
    type Error = ();
    fn try_from(mut value: ScalarValue) -> Result<Self, Self::Error> {
        match value {
            ScalarValue::Bytes(ref mut v) => Ok(core::mem::take(v)),
            _ => Err(()),
        }
    }
}

impl<'a> TryFrom<&'a ScalarValue> for i64 {
    type Error = ();
    fn try_from(value: &'a ScalarValue) -> Result<Self, Self::Error> {
        match value {
            ScalarValue::Int(v) => Ok(*v),
            _ => Err(()),
        }
    }
}

impl<'a> TryFrom<&'a ScalarValue> for f64 {
    type Error = ();
    fn try_from(value: &'a ScalarValue) -> Result<Self, Self::Error> {
        match value {
            ScalarValue::Float(v) => Ok(*v),
            _ => Err(()),
        }
    }
}

impl<'a> TryFrom<&'a ScalarValue> for String {
    type Error = ();
    fn try_from(value: &'a ScalarValue) -> Result<Self, Self::Error> {
        match value {
            ScalarValue::String(v) => Ok(v.clone()),
            _ => Err(()),
        }
    }
}

impl<'a> TryFrom<&'a ScalarValue> for bool {
    type Error = ();
    fn try_from(value: &'a ScalarValue) -> Result<Self, Self::Error> {
        match value {
            ScalarValue::Bool(v) => Ok(*v),
            _ => Err(()),
        }
    }
}

impl<'a> TryFrom<&'a ScalarValue> for Vec<u8> {
    type Error = ();
    fn try_from(value: &'a ScalarValue) -> Result<Self, Self::Error> {
        match value {
            ScalarValue::Bytes(v) => Ok(v.clone()),
            _ => Err(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collections::HashMap;
    use crate::types::ScalarType;

    #[test]
    fn test_tuple_conforms_to_type() {
        let tuple_type = TupleType::new()
            .with_attribute("emp_id", ScalarType::Int)
            .with_attribute("name", ScalarType::String);

        let mut values = HashMap::new();
        values.insert("emp_id".to_string(), ScalarValue::Int(1));
        values.insert("name".to_string(), ScalarValue::String("Alice".to_string()));

        let tuple = Tuple::new(tuple_type, values).unwrap();
        assert_eq!(tuple.degree(), 2);
    }

    #[test]
    fn test_tuple_missing_value_fails() {
        let tuple_type = TupleType::new()
            .with_attribute("emp_id", ScalarType::Int)
            .with_attribute("name", ScalarType::String);

        let mut values = HashMap::new();
        values.insert("emp_id".to_string(), ScalarValue::Int(1));
        // Missing "name"

        let result = Tuple::new(tuple_type, values);
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), TupleError::MissingValue(_)));
    }

    #[test]
    fn test_tuple_type_mismatch_fails() {
        let tuple_type = TupleType::new()
            .with_attribute("emp_id", ScalarType::Int)
            .with_attribute("name", ScalarType::String);

        let mut values = HashMap::new();
        values.insert("emp_id".to_string(), ScalarValue::Int(1));
        values.insert("name".to_string(), ScalarValue::Int(42)); // Wrong type

        let result = Tuple::new(tuple_type, values);
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            TupleError::TypeMismatch(_, _, _)
        ));
    }

    #[test]
    fn test_tuple_equality() {
        let tuple_type = TupleType::new()
            .with_attribute("emp_id", ScalarType::Int)
            .with_attribute("name", ScalarType::String);

        let mut values1 = HashMap::new();
        values1.insert("emp_id".to_string(), ScalarValue::Int(1));
        values1.insert("name".to_string(), ScalarValue::String("Alice".to_string()));

        let mut values2 = HashMap::new();
        values2.insert("name".to_string(), ScalarValue::String("Alice".to_string()));
        values2.insert("emp_id".to_string(), ScalarValue::Int(1)); // Different insertion order

        let tuple1 = Tuple::new(tuple_type.clone(), values1).unwrap();
        let tuple2 = Tuple::new(tuple_type, values2).unwrap();

        assert_eq!(tuple1, tuple2);
    }

    #[test]
    fn test_tuple_attribute_access() {
        let tuple_type = TupleType::new()
            .with_attribute("emp_id", ScalarType::Int)
            .with_attribute("name", ScalarType::String);

        let mut values = HashMap::new();
        values.insert("emp_id".to_string(), ScalarValue::Int(42));
        values.insert("name".to_string(), ScalarValue::String("Bob".to_string()));

        let tuple = Tuple::new(tuple_type, values).unwrap();

        assert_eq!(tuple.get("emp_id"), Some(&ScalarValue::Int(42)));
        assert_eq!(
            tuple.get("name"),
            Some(&ScalarValue::String("Bob".to_string()))
        );
        assert_eq!(tuple.get("nonexistent"), None);
    }

    #[test]
    fn test_tuple_macro() {
        let tuple = tuple! {
            emp_id: 1i64,
            name: "Alice",
            active: true,
        };

        assert_eq!(tuple.degree(), 3);
        assert_eq!(tuple.get("emp_id"), Some(&ScalarValue::Int(1)));
        assert_eq!(
            tuple.get("name"),
            Some(&ScalarValue::String("Alice".to_string()))
        );
        assert_eq!(tuple.get("active"), Some(&ScalarValue::Bool(true)));
    }

    #[test]
    fn test_get_typed() {
        let tuple = tuple! {
            emp_id: 42i64,
            name: "Bob",
        };

        let emp_id: i64 = tuple.get_typed("emp_id").unwrap();
        assert_eq!(emp_id, 42);

        let name: String = tuple.get_typed("name").unwrap();
        assert_eq!(name, "Bob");
    }

    #[test]
    fn test_tuple_hash_consistency_with_different_insertion_order() {
        use crate::collections::new_hasher;
        use core::hash::{Hash, Hasher};

        let tuple_type = TupleType::new()
            .with_attribute("a", ScalarType::Int)
            .with_attribute("b", ScalarType::Int)
            .with_attribute("c", ScalarType::Int);

        // Insertion order 1: a, b, c
        let mut values1 = HashMap::new();
        values1.insert("a".to_string(), ScalarValue::Int(1));
        values1.insert("b".to_string(), ScalarValue::Int(2));
        values1.insert("c".to_string(), ScalarValue::Int(3));
        let tuple1 = Tuple::new(tuple_type.clone(), values1).unwrap();

        // Insertion order 2: c, b, a (reversed)
        let mut values2 = HashMap::new();
        values2.insert("c".to_string(), ScalarValue::Int(3));
        values2.insert("b".to_string(), ScalarValue::Int(2));
        values2.insert("a".to_string(), ScalarValue::Int(1));
        let tuple2 = Tuple::new(tuple_type, values2).unwrap();

        // Hashes should be identical despite different insertion orders
        let mut hasher1 = new_hasher();
        tuple1.hash(&mut hasher1);
        let hash1 = hasher1.finish();

        let mut hasher2 = new_hasher();
        tuple2.hash(&mut hasher2);
        let hash2 = hasher2.finish();

        assert_eq!(
            hash1, hash2,
            "Tuples with same content but different insertion order must hash identically"
        );
    }

    #[test]
    fn test_tuple_extra_attribute_fails() {
        let tuple_type = TupleType::new().with_attribute("emp_id", ScalarType::Int);

        let mut values = HashMap::new();
        values.insert("emp_id".to_string(), ScalarValue::Int(1));
        values.insert("extra".to_string(), ScalarValue::Int(2)); // Extra attribute

        let result = Tuple::new(tuple_type, values);
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            TupleError::AttributeNotFound(attr) if attr == "extra"
        ));
    }

    #[test]
    fn test_tuple_empty() {
        let tuple_type = TupleType::new(); // Empty type (degree 0)
        let values: HashMap<String, ScalarValue> = HashMap::new(); // Empty values

        let tuple = Tuple::new(tuple_type, values).unwrap();
        assert_eq!(tuple.degree(), 0);
        assert!(tuple.values().is_empty());
        assert_eq!(tuple.get("any"), None);
    }

    #[test]
    fn test_tuple_set_valid() {
        let tuple_type = TupleType::new().with_attribute("val", ScalarType::Int);

        let mut values = HashMap::new();
        values.insert("val".to_string(), ScalarValue::Int(10));

        let mut tuple = Tuple::new(tuple_type, values).unwrap();

        // Update valid attribute with valid type
        let result = tuple.set("val".to_string(), ScalarValue::Int(20));
        assert!(result.is_ok());
        assert_eq!(tuple.get("val"), Some(&ScalarValue::Int(20)));
    }

    #[test]
    fn test_tuple_set_invalid_type() {
        let tuple_type = TupleType::new().with_attribute("val", ScalarType::Int);

        let mut values = HashMap::new();
        values.insert("val".to_string(), ScalarValue::Int(10));

        let mut tuple = Tuple::new(tuple_type, values).unwrap();

        // Update valid attribute with WRONG type
        let result = tuple.set("val".to_string(), ScalarValue::String("wrong".to_string()));
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            TupleError::TypeMismatch(_, _, _)
        ));

        // Verify value was NOT updated
        assert_eq!(tuple.get("val"), Some(&ScalarValue::Int(10)));
    }

    #[test]
    fn test_tuple_set_attribute_not_found() {
        let tuple_type = TupleType::new().with_attribute("val", ScalarType::Int);

        let mut values = HashMap::new();
        values.insert("val".to_string(), ScalarValue::Int(10));

        let mut tuple = Tuple::new(tuple_type, values).unwrap();

        // Try to set non-existent attribute
        let result = tuple.set("new_attr".to_string(), ScalarValue::Int(20));
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            TupleError::AttributeNotFound(attr) if attr == "new_attr"
        ));
    }

    #[test]
    fn test_tuple_from_different_iterators() {
        let tuple_type = TupleType::new()
            .with_attribute("a", ScalarType::Int)
            .with_attribute("b", ScalarType::Int);

        // Case 1: Vec<(String, ScalarValue)>
        let vec_values = vec![
            ("a".to_string(), ScalarValue::Int(1)),
            ("b".to_string(), ScalarValue::Int(2)),
        ];
        let tuple_from_vec = Tuple::new(tuple_type.clone(), vec_values).unwrap();
        assert_eq!(tuple_from_vec.degree(), 2);

        // Case 2: BTreeMap<String, ScalarValue>
        use alloc::collections::BTreeMap;
        let mut btree_values = BTreeMap::new();
        btree_values.insert("a".to_string(), ScalarValue::Int(1));
        btree_values.insert("b".to_string(), ScalarValue::Int(2));

        let tuple_from_btree = Tuple::new(tuple_type, btree_values).unwrap();
        assert_eq!(tuple_from_btree.degree(), 2);

        assert_eq!(tuple_from_vec, tuple_from_btree);
    }

    #[test]
    fn test_try_from_scalar_value_mismatch() {
        let int_val = ScalarValue::Int(42);
        let float_val = ScalarValue::Float(1.23);
        let str_val = ScalarValue::String("hello".to_string());
        let bool_val = ScalarValue::Bool(true);
        let bytes_val = ScalarValue::Bytes(vec![1, 2, 3]);

        // Test TryFrom<ScalarValue> mismatch (consuming)
        assert_eq!(i64::try_from(float_val.clone()), Err(()));
        assert_eq!(f64::try_from(int_val.clone()), Err(()));
        assert_eq!(String::try_from(int_val.clone()), Err(()));
        assert_eq!(bool::try_from(int_val.clone()), Err(()));
        assert_eq!(Vec::<u8>::try_from(int_val.clone()), Err(()));

        // Test TryFrom<&ScalarValue> mismatch (borrowing)
        assert_eq!(<&str>::try_from(&int_val), Err(()));
        assert_eq!(i64::try_from(&str_val), Err(()));
        assert_eq!(f64::try_from(&str_val), Err(()));
        assert_eq!(String::try_from(&bool_val), Err(()));
        assert_eq!(bool::try_from(&bytes_val), Err(()));
        assert_eq!(Vec::<u8>::try_from(&str_val), Err(()));

        // Test get_typed mismatch
        let tuple = tuple! {
            id: 1i64,
            name: "Alice",
        };

        assert_eq!(tuple.get_typed::<f64>("id"), None);
        assert_eq!(tuple.get_typed::<String>("id"), None);
        assert_eq!(tuple.get_typed::<i64>("name"), None);
    }
}

#[cfg(test)]
mod sentry_tuple_missing_coverage {
    use super::*;

    #[test]
    fn test_tuple_into_values() {
        let t = tuple! { id: 1i64, name: "Test" };
        let map = t.into_values();
        assert_eq!(map.len(), 2);
        assert_eq!(map.get("id"), Some(&ScalarValue::Int(1)));
        assert_eq!(
            map.get("name"),
            Some(&ScalarValue::String("Test".to_string()))
        );
    }

    #[test]
    fn test_tuple_attribute_names() {
        let t = tuple! { id: 1i64, name: "Test" };
        let mut names: Vec<&String> = t.attribute_names().collect();
        names.sort();

        // BTreeMap iterators are already sorted by key, but sorting expected ensures safety
        assert_eq!(names.len(), 2);
        assert_eq!(names[0], &"id".to_string());
        assert_eq!(names[1], &"name".to_string());
    }
}

/// Deserialization must uphold the same invariants as [`Tuple::new`]: the
/// values exactly conform to the heading (TTM Proscription 1: no missing
/// values; every value of its attribute's declared type).
#[cfg(test)]
mod deserialize_validation_tests {
    use super::*;
    use crate::types::ScalarType;

    fn id_heading() -> Arc<TupleType> {
        Arc::new(TupleType::new().with_attribute("id", ScalarType::Int))
    }

    /// What a [`Tuple`] serializes as, with any values at all.
    #[derive(Serialize)]
    struct Forged {
        tuple_type: TupleType,
        values: BTreeMap<String, ScalarValue>,
    }

    /// Builds a corrupted or hostile payload.
    fn forged(values: &[(&str, ScalarValue)]) -> Forged {
        let values = values
            .iter()
            .map(|(name, value)| ((*name).to_string(), value.clone()))
            .collect();
        Forged {
            tuple_type: TupleType::clone(&id_heading()),
            values,
        }
    }

    fn assert_rejected(forged: &Forged) {
        let json = serde_json::to_string(forged).unwrap();
        assert!(
            serde_json::from_str::<Tuple>(&json).is_err(),
            "JSON accepted a non-conforming tuple: {json}"
        );
        let bytes = postcard::to_allocvec(forged).unwrap();
        assert!(
            postcard::from_bytes::<Tuple>(&bytes).is_err(),
            "postcard accepted a non-conforming tuple"
        );
        let values = postcard::to_allocvec(&forged.values).unwrap();
        assert!(
            decode_values(&values).is_err(),
            "the values seed accepted a non-conforming tuple"
        );
    }

    /// Decodes the values of a tuple of [`id_heading`].
    fn decode_values(bytes: &[u8]) -> Result<Tuple, postcard::Error> {
        let mut deserializer = postcard::Deserializer::from_bytes(bytes);
        Tuple::values_seed(&id_heading()).deserialize(&mut deserializer)
    }

    #[test]
    fn values_seed_round_trips_a_tuple() {
        let t = tuple! { id: 1i64 };
        let bytes = postcard::to_allocvec(&t.values().to_map()).unwrap();
        assert_eq!(decode_values(&bytes).unwrap(), t);
        let json = serde_json::to_string(&t.values().to_map()).unwrap();
        let mut deserializer = serde_json::Deserializer::from_str(&json);
        let seed = Tuple::values_seed(t.tuple_type_arc());
        assert_eq!(seed.deserialize(&mut deserializer).unwrap(), t);
    }

    #[test]
    fn the_wire_format_is_a_heading_and_a_map() {
        let t = tuple! { id: 1i64 };
        let wire = forged(&[("id", ScalarValue::Int(1))]);
        assert_eq!(
            postcard::to_allocvec(&t).unwrap(),
            postcard::to_allocvec(&wire).unwrap()
        );
        assert_eq!(
            serde_json::to_string(&t).unwrap(),
            serde_json::to_string(&wire).unwrap()
        );
    }

    #[test]
    fn deserialize_round_trips_valid_tuple() {
        let t = tuple! { id: 1i64, name: "Alice" };
        let json = serde_json::to_string(&t).unwrap();
        let back: Tuple = serde_json::from_str(&json).unwrap();
        assert_eq!(back, t);
        let bytes = postcard::to_allocvec(&t).unwrap();
        assert_eq!(postcard::from_bytes::<Tuple>(&bytes).unwrap(), t);
    }

    #[test]
    fn deserialize_rejects_value_of_wrong_type() {
        assert_rejected(&forged(&[("id", ScalarValue::String("x".into()))]));
    }

    #[test]
    fn deserialize_rejects_missing_value() {
        assert_rejected(&forged(&[]));
    }

    #[test]
    fn deserialize_rejects_value_for_unknown_attribute() {
        assert_rejected(&forged(&[
            ("id", ScalarValue::Int(1)),
            ("extra", ScalarValue::Int(2)),
        ]));
    }

    #[test]
    fn deserialize_rejects_renamed_attribute() {
        // Same degree, different attribute name.
        assert_rejected(&forged(&[("ident", ScalarValue::Int(1))]));
    }
}
