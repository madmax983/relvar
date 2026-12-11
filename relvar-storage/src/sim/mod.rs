//! Deterministic simulation of the storage medium (feature `sim`).
//!
//! The engine reaches storage only through [`DeviceProvider`] and
//! [`BlockDevice`]. This module puts a simulated machine behind that seam,
//! so a test can run the real engine (WAL, checkpoints, heaps, catalog,
//! recovery) against a disk that misbehaves on purpose, and replay any
//! failure exactly from its seed:
//!
//! - **Durability is real.** A write is visible to reads at once but
//!   reaches the medium only on `flush`. [`SimWorld::crash`] cuts the
//!   power: each unflushed operation survives, is lost or (by
//!   [`TearScope`]) tears at sector granularity. Losing an unflushed write
//!   is something the in-memory and file devices never do in a test, so
//!   this is the first place a missing `flush` shows up as lost data.
//! - **I/O fails.** [`FaultConfig`] injects read, write, flush and open
//!   errors at chosen rates; [`FlushFailure::DropDirty`] reproduces Linux's
//!   behaviour after an `fsync` error.
//! - **A crash fences the dead engine.** Every provider and device handed
//!   out before a crash fails afterwards, so nothing the old engine does
//!   while it is dropped can reach the new one's disks.
//! - **Everything comes from the seed.** One [`SimRng`] drives the faults;
//!   [`SimWorld::trace_hash`] fingerprints the whole I/O history, so a test
//!   can check two runs of a seed are identical.
//!
//! The disk model is proved in `verify/verus/sim_disk.rs`
//! (`theorem_flush_makes_durable`, `theorem_crash_touches_only_pending`),
//! and the harness that drives the engine with it is
//! `relvar-storage/tests/dst.rs`. See ADR 0007.
//!
//! [`DeviceProvider`]: crate::provider::DeviceProvider
//! [`BlockDevice`]: relvar_storage_core::device::BlockDevice
//!
//! # Examples
//!
//! ```
//! use relvar_core::storage_engine::StorageEngine;
//! use relvar_core::tuple;
//! use relvar_core::types::{RelationType, ScalarType, TupleType};
//! use relvar_storage::PersistentEngine;
//! use relvar_storage::sim::{FaultConfig, SimWorld};
//!
//! let world = SimWorld::new(42, FaultConfig::crashes_only());
//! let mut engine = PersistentEngine::open_on(world.provider()).unwrap();
//! let heading = TupleType::new().with_attribute("id", ScalarType::Int);
//! engine.create_relation("R", RelationType::new(heading)).unwrap();
//! engine.insert_tuple("R", tuple! { id: 1i64 }).unwrap();
//!
//! // Power fails; whatever was not flushed may be gone.
//! drop(engine);
//! world.crash();
//!
//! // A committed insert was flushed, so it survives.
//! let engine = PersistentEngine::open_on(world.provider()).unwrap();
//! assert_eq!(engine.load_relation("R").unwrap().cardinality(), 1);
//! ```

mod disk;
mod rng;
mod world;

pub use disk::CrashOutcome;
pub use rng::SimRng;
pub use world::{
    FaultConfig, FlushFailure, IoOp, SimDevice, SimIoError, SimProvider, SimStats, SimWorld,
    TearScope,
};

#[cfg(test)]
mod tests;
