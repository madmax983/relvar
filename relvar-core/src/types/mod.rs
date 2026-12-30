//! Type system for the relational model.
//!
//! This module defines the type hierarchy used throughout Relvar:
//!
//! - `ScalarType` - Primitive and user-defined scalar types
//! - `TupleType` - A heading (set of attribute name-type pairs)
//! - `RelationType` - The type of a relation (defined by its heading)
//!
//! # Type Hierarchy
//!
//! ```text
//! ScalarType          -- Primitive types (Int, Float, String, Bool, Bytes)
//!    │                   or user-defined types (POSSREP pattern)
//!    │                   or relation-valued attributes
//!    v
//! TupleType           -- A set of (attribute_name, ScalarType) pairs
//!    │                   This is the "heading" in relational terminology
//!    v
//! RelationType        -- Wraps a TupleType as the type of a relation
//! ```
//!
//! # TTM Compliance
//!
//! - **Prescription 1**: User-defined scalar types via POSSREP pattern
//! - **Proscription 4**: No attribute ordering (attributes identified by name)
//! - Type equality is structural, not physical
//!
//! # Example
//!
//! ```
//! use relvar_core::types::{ScalarType, TupleType, RelationType};
//!
//! // Define a tuple type (heading)
//! let employee_heading = TupleType::new()
//!     .with_attribute("emp_id", ScalarType::Int)
//!     .with_attribute("name", ScalarType::String)
//!     .with_attribute("salary", ScalarType::Float);
//!
//! // Create a relation type from the heading
//! let employee_type = RelationType::new(employee_heading);
//!
//! assert_eq!(employee_type.degree(), 3);
//! ```

pub(crate) mod attributes;
pub mod operators;
pub(crate) mod relation_type;
pub(crate) mod scalar;
pub(crate) mod tuple_type;

pub use attributes::Attributes;
pub use operators::{OperatorError, OperatorRegistry, OperatorSignature, RegisteredOperator};
pub use relation_type::RelationType;
pub use scalar::ScalarType;
pub use tuple_type::TupleType;

/// Maximum nesting depth for types to prevent stack overflow.
/// This limits recursion in type definitions (UserDefined, Relation)
/// and prevents Denial of Service attacks via deep nesting.
pub const MAX_TYPE_DEPTH: usize = 64;

/// A deserialized type was nested deeper than [`MAX_TYPE_DEPTH`].
///
/// The constructors ([`TupleType::with_attribute`], [`RelationType::new`])
/// panic on such types; deserialization reports this error instead, so that
/// untrusted input can never yield a type the constructors would reject.
#[derive(Debug, thiserror::Error)]
#[error("Type nesting too deep: {depth} (limit: {limit})")]
pub(crate) struct TypeDepthError {
    /// The depth of the rejected type.
    pub(crate) depth: usize,
    /// The maximum permitted depth ([`MAX_TYPE_DEPTH`]).
    pub(crate) limit: usize,
}

impl TypeDepthError {
    /// Returns `Ok(())` when `depth` is within [`MAX_TYPE_DEPTH`].
    pub(crate) fn check(depth: usize) -> Result<(), Self> {
        if depth > MAX_TYPE_DEPTH {
            Err(Self {
                depth,
                limit: MAX_TYPE_DEPTH,
            })
        } else {
            Ok(())
        }
    }
}
