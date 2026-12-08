//! Hash collections that work with and without `std`.
//!
//! With `std` these are the standard library's maps (no behaviour change for
//! the file-backed engine). Without it they are `hashbrown`'s, whose API the
//! storage code uses identically.

#[cfg(feature = "std")]
pub(crate) use std::collections::{HashMap, HashSet, hash_map::Entry};

#[cfg(not(feature = "std"))]
pub(crate) use hashbrown::{HashMap, HashSet, hash_map::Entry};
