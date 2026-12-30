//! Extend operator for adding computed attributes.
//!
//! The extend operator adds a new computed attribute to each tuple in a relation.
//! The new attribute's value is computed from the existing attribute values
//! using a user-provided function.
//!
//! # TTM Compliance
//!
//! - Result is a valid relation with an extended heading
//! - New attribute must not conflict with existing attribute names
//! - Set semantics are maintained
//!
//! # Example
//!
//! ```
//! use relvar_core::types::{TupleType, RelationType, ScalarType};
//! use relvar_core::values::{Relation, ScalarValue};
//! use relvar_core::tuple;
//!
//! let heading = TupleType::new()
//!     .with_attribute("price", ScalarType::Int)
//!     .with_attribute("quantity", ScalarType::Int);
//!
//! let mut relation = Relation::new(RelationType::new(heading));
//! relation.insert(tuple! { price: 10i64, quantity: 5i64 }).unwrap();
//!
//! // Add a computed "total" attribute
//! let result = relation.extend("total", ScalarType::Int, |t| {
//!     let price = t.get_typed::<i64>("price").unwrap();
//!     let quantity = t.get_typed::<i64>("quantity").unwrap();
//!     ScalarValue::Int(price * quantity)
//! }).unwrap();
//!
//! assert_eq!(result.degree(), 3);  // price, quantity, total
//! ```

use crate::types::{RelationType, ScalarType, TupleType};
use crate::values::tuple_values::{Layout, take_value};
use crate::values::{Relation, ScalarValue, Tuple};
use alloc::string::String;
use alloc::string::ToString;
use alloc::sync::Arc;
use thiserror::Error;

/// The boundaries of extending knowledge.
///
/// The `extend` operator breathes new life into a relation by generating new attributes
/// from existing data. However, the universe has rules.
///
/// # Recovery
/// - **AttributeExists:** You cannot overwrite an existing attribute. Relational attributes are immutable facts. If you want to replace an attribute, you must first `rename` the old one or `project` it away.
/// - **TupleCreation:** The closure you provided returned a `ScalarValue` that doesn't match the `ScalarType` you promised in the `extend` signature. Ensure your types align.
///
/// # Examples
///
/// ```
/// use relvar_core::algebra::ExtendError;
///
/// // The user attempted to create a new attribute that collides with an existing one.
/// // To recover, they should either pick a new name, or `project` away the old attribute.
/// let error = ExtendError::AttributeExists("id".to_string());
/// assert!(error.to_string().contains("Attribute 'id' already exists"));
/// ```
#[derive(Debug, Error)]
pub enum ExtendError {
    /// The new attribute name conflicts with an existing attribute.
    ///
    /// Each attribute in a relation must have a unique name. Use rename
    /// first if you need to replace an existing attribute.
    #[error("Attribute '{0}' already exists in relation")]
    AttributeExists(String),

    /// Failed to create a tuple with the extended attributes.
    ///
    /// This can occur if the computed value type doesn't match the
    /// declared result type.
    #[error("Failed to create extended tuple: {0}")]
    TupleCreation(String),
}

impl Relation {
    /// Extends the relation with a new computed attribute.
    ///
    /// This operator adds a new attribute to each tuple, where the value
    /// is computed from the tuple's existing attribute values using a user-provided
    /// function.
    ///
    /// # Arguments
    ///
    /// * `attr_name` - The name for the new attribute (must not already exist)
    /// * `attr_type` - The scalar type of the new attribute
    /// * `compute` - A function that computes the new attribute value from
    ///   each tuple
    ///
    /// # Returns
    ///
    /// A new relation with the additional computed attribute.
    ///
    /// # Errors
    ///
    /// Returns [`ExtendError::AttributeExists`] if an attribute with the
    /// given name already exists in the relation.
    /// # Examples
    ///
    /// ```
    /// use relvar_core::types::{TupleType, RelationType, ScalarType};
    /// use relvar_core::values::{Relation, ScalarValue};
    /// use relvar_core::tuple;
    ///
    /// let heading = TupleType::new().with_attribute("id", ScalarType::Int);
    /// let rel_type = RelationType::new(heading);
    /// let mut rel = Relation::new(rel_type);
    /// rel.insert(tuple! { id: 1i64 }).unwrap();
    ///
    /// let extended = rel.extend("double_id", ScalarType::Int, |t| {
    ///     ScalarValue::Int(t.get_typed::<i64>("id").unwrap() * 2)
    /// }).unwrap();
    /// assert_eq!(extended.cardinality(), 1);
    /// ```
    pub fn extend<F>(
        &self,
        attr_name: &str,
        attr_type: ScalarType,
        compute: F,
    ) -> Result<Relation, ExtendError>
    where
        F: Fn(&Tuple) -> ScalarValue,
    {
        // Check if attribute already exists
        if self.relation_type().has_attribute(attr_name) {
            return Err(ExtendError::AttributeExists(attr_name.to_string()));
        }

        // Create new heading with the additional attribute
        let mut new_heading = self.relation_type().tuple_type().clone();
        new_heading = new_heading.with_attribute(attr_name.to_string(), attr_type.clone());

        let new_heading_arc = Arc::new(new_heading);
        let new_rel_type = RelationType::new(Arc::clone(&new_heading_arc));
        let layout = extension_layout(self.relation_type().heading(), new_heading_arc);

        // Create extended tuples
        //
        // # Performance
        // We know exactly how many tuples will be produced because `extend` computes
        // exactly one new tuple for each input tuple. Pre-allocating the HashSet
        // avoids dynamic heap reallocations when collecting the results.
        // We iterate directly into a pre-sized HashSet and construct the relation
        // using `from_body_unchecked` to avoid any redundant internal reallocation or
        // O(N) validation overhead.
        let mut extended_tuples = crate::collections::HashSet::with_capacity(self.cardinality());
        for tuple in self.tuples() {
            let computed = compute_checked(tuple, attr_name, &attr_type, &compute)?;
            let values = tuple.positional();
            extended_tuples.insert(layout.build(|source| match *source {
                Some(position) => values[position].clone(),
                None => computed.clone(),
            }));
        }

        // Safety:
        // We guarantee that extended_tuples conform to new_rel_type because:
        // - new_rel_type uses new_heading
        // - The layout builds tuples of new_heading
        // - compute_checked ensures the computed value type matches
        Ok(Relation::from_body_unchecked(new_rel_type, extended_tuples))
    }

    /// Computes the extension of this relation, consuming it.
    ///
    /// This is an optimized version of `extend` that avoids O(N) tuple clones for the
    /// relation by consuming it.
    ///
    /// # Examples
    ///
    /// ```
    /// use relvar_core::types::{TupleType, RelationType, ScalarType};
    /// use relvar_core::values::{Relation, ScalarValue};
    /// use relvar_core::tuple;
    ///
    /// let heading = TupleType::new().with_attribute("id", ScalarType::Int);
    /// let rel_type = RelationType::new(heading);
    /// let mut rel = Relation::new(rel_type);
    /// rel.insert(tuple! { id: 1i64 }).unwrap();
    ///
    /// // `extend_into` consumes `rel`, taking ownership of its tuples
    /// // instead of cloning them.
    /// let extended = rel.extend_into("double_id", ScalarType::Int, |t| {
    ///     ScalarValue::Int(t.get_typed::<i64>("id").unwrap() * 2)
    /// }).unwrap();
    /// assert_eq!(extended.cardinality(), 1);
    /// ```
    pub fn extend_into<F>(
        self,
        attr_name: &str,
        attr_type: ScalarType,
        compute: F,
    ) -> Result<Relation, ExtendError>
    where
        F: Fn(&Tuple) -> ScalarValue,
    {
        // Check if attribute already exists
        if self.relation_type().has_attribute(attr_name) {
            return Err(ExtendError::AttributeExists(attr_name.to_string()));
        }

        // Create new heading with the additional attribute
        let mut new_heading = self.relation_type().tuple_type().clone();
        new_heading = new_heading.with_attribute(attr_name.to_string(), attr_type.clone());

        let new_heading_arc = Arc::new(new_heading);
        let new_rel_type = RelationType::new(Arc::clone(&new_heading_arc));
        let layout = extension_layout(self.relation_type().heading(), new_heading_arc);

        let mut extended_tuples = crate::collections::HashSet::with_capacity(self.cardinality());

        // Take ownership of the tuples from self
        for tuple in self.into_iter() {
            let computed = compute_checked(&tuple, attr_name, &attr_type, &compute)?;
            let mut values = tuple.into_positional();
            extended_tuples.insert(layout.build(|source| match *source {
                Some(position) => take_value(&mut values, position),
                None => computed.clone(),
            }));
        }

        Ok(Relation::from_body_unchecked(new_rel_type, extended_tuples))
    }
}

/// How to build an extended tuple: from the position of each attribute in
/// `source`, or the computed value (`None`) for the one that is not there.
fn extension_layout(source: &TupleType, new_heading: Arc<TupleType>) -> Layout<Option<usize>> {
    let source = source.attributes();
    Layout::new(new_heading, |name| Some(source.position(name)))
}

/// Computes the new attribute's value for `tuple` and checks its type.
///
/// The other values come from a valid tuple, so this is the only one to check.
fn compute_checked<F>(
    tuple: &Tuple,
    attr_name: &str,
    attr_type: &ScalarType,
    compute: &F,
) -> Result<ScalarValue, ExtendError>
where
    F: Fn(&Tuple) -> ScalarValue,
{
    let computed_value = compute(tuple);
    if !computed_value.is_type(attr_type) {
        return Err(ExtendError::TupleCreation(format!(
            "Type mismatch for attribute '{}': expected {}, got {}",
            attr_name,
            attr_type.name(),
            computed_value.scalar_type().name()
        )));
    }
    Ok(computed_value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tuple;
    use crate::types::{RelationType, ScalarType, TupleType};

    #[test]
    fn test_extend_adds_computed_attribute() {
        let heading = TupleType::new()
            .with_attribute("price".to_string(), ScalarType::Int)
            .with_attribute("quantity".to_string(), ScalarType::Int);

        let rel_type = RelationType::new(heading);
        let mut relation = Relation::new(rel_type);

        relation
            .insert(tuple! { price: 10i64, quantity: 5i64 })
            .unwrap();
        relation
            .insert(tuple! { price: 20i64, quantity: 3i64 })
            .unwrap();

        // Extend with total = price * quantity
        let result = relation
            .extend("total", ScalarType::Int, |t| {
                let price = t.get_typed::<i64>("price").unwrap();
                let quantity = t.get_typed::<i64>("quantity").unwrap();
                ScalarValue::Int(price * quantity)
            })
            .unwrap();

        assert_eq!(result.cardinality(), 2);
        assert_eq!(result.degree(), 3);
        assert!(result.relation_type().has_attribute("total"));

        // Check computed values
        for tuple in result.tuples() {
            let price = tuple.get_typed::<i64>("price").unwrap();
            let quantity = tuple.get_typed::<i64>("quantity").unwrap();
            let total = tuple.get_typed::<i64>("total").unwrap();
            assert_eq!(total, price * quantity);
        }
    }

    #[test]
    fn test_extend_fails_if_attribute_exists() {
        let heading = TupleType::new()
            .with_attribute("emp_id".to_string(), ScalarType::Int)
            .with_attribute("name".to_string(), ScalarType::String);

        let rel_type = RelationType::new(heading);
        let mut relation = Relation::new(rel_type);

        relation
            .insert(tuple! { emp_id: 1i64, name: "Alice" })
            .unwrap();

        // Try to extend with an attribute that already exists
        let result = relation.extend("name", ScalarType::String, |t| {
            t.get("name").unwrap().clone()
        });

        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ExtendError::AttributeExists(_)
        ));
    }

    #[test]
    fn test_extend_on_empty_relation() {
        let heading = TupleType::new()
            .with_attribute("emp_id".to_string(), ScalarType::Int)
            .with_attribute("salary".to_string(), ScalarType::Int);

        let rel_type = RelationType::new(heading);
        let relation = Relation::new(rel_type);

        let result = relation
            .extend("bonus", ScalarType::Int, |t| {
                let salary = t.get_typed::<i64>("salary").unwrap();
                ScalarValue::Int(salary / 10)
            })
            .unwrap();

        assert_eq!(result.cardinality(), 0);
        assert_eq!(result.degree(), 3);
        assert!(result.relation_type().has_attribute("bonus"));
    }

    #[test]
    fn test_extend_with_string_concatenation() {
        let heading = TupleType::new()
            .with_attribute("first_name".to_string(), ScalarType::String)
            .with_attribute("last_name".to_string(), ScalarType::String);

        let rel_type = RelationType::new(heading);
        let mut relation = Relation::new(rel_type);

        relation
            .insert(tuple! { first_name: "Alice", last_name: "Smith" })
            .unwrap();
        relation
            .insert(tuple! { first_name: "Bob", last_name: "Jones" })
            .unwrap();

        let result = relation
            .extend("full_name", ScalarType::String, |t| {
                let first = t.get_typed::<String>("first_name").unwrap();
                let last = t.get_typed::<String>("last_name").unwrap();
                ScalarValue::String(format!("{} {}", first, last))
            })
            .unwrap();

        assert_eq!(result.cardinality(), 2);
        assert_eq!(result.degree(), 3);

        for tuple in result.tuples() {
            let first = tuple.get_typed::<String>("first_name").unwrap();
            let last = tuple.get_typed::<String>("last_name").unwrap();
            let full = tuple.get_typed::<String>("full_name").unwrap();
            assert_eq!(full, format!("{} {}", first, last));
        }
    }

    #[test]
    fn test_extend_type_mismatch_fails() {
        let heading = TupleType::new().with_attribute("emp_id".to_string(), ScalarType::Int);

        let rel_type = RelationType::new(heading);
        let mut relation = Relation::new(rel_type);

        relation.insert(tuple! { emp_id: 1i64 }).unwrap();

        // Try to extend with a type mismatch
        // Expected: String, Computed: Int
        let result = relation.extend("name_length", ScalarType::String, |_| {
            // Return an Int instead of String
            ScalarValue::Int(10)
        });

        assert!(result.is_err());
        match result.unwrap_err() {
            ExtendError::TupleCreation(msg) => {
                assert!(msg.contains("Type mismatch"));
                assert!(msg.contains("expected String"));
                assert!(msg.contains("got Int"));
            }
            _ => panic!("Expected TupleCreation error"),
        }
    }

    #[test]
    fn test_extend_into_adds_computed_attribute() {
        let heading = TupleType::new()
            .with_attribute("price".to_string(), ScalarType::Int)
            .with_attribute("quantity".to_string(), ScalarType::Int);

        let rel_type = RelationType::new(heading);
        let mut relation = Relation::new(rel_type);

        relation
            .insert(tuple! { price: 10i64, quantity: 5i64 })
            .unwrap();
        relation
            .insert(tuple! { price: 20i64, quantity: 3i64 })
            .unwrap();

        let result = relation
            .extend_into("total", ScalarType::Int, |t| {
                let price = t.get_typed::<i64>("price").unwrap();
                let quantity = t.get_typed::<i64>("quantity").unwrap();
                crate::values::ScalarValue::Int(price * quantity)
            })
            .unwrap();

        assert_eq!(result.degree(), 3);
        assert_eq!(result.cardinality(), 2);

        let mut found_50 = false;
        let mut found_60 = false;

        for tuple in result.tuples() {
            if let Some(crate::values::ScalarValue::Int(total)) = tuple.get("total") {
                if *total == 50 {
                    found_50 = true;
                }
                if *total == 60 {
                    found_60 = true;
                }
            }
        }

        assert!(found_50 && found_60);
    }
}
