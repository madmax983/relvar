//! The simulated machine: every disk of one database, the fault plan, and
//! the clock of crashes ("generations") that fences a dead engine off.

use alloc::collections::BTreeMap;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use core::fmt;
use relvar_core::storage_engine::StorageError;
use relvar_storage_core::device::BlockDevice;
use relvar_storage_core::page::{PAGE_SIZE, PageId};
use spin::Mutex;

use super::disk::{CrashOutcome, CrashPolicy, SimDisk};
use super::rng::SimRng;
use crate::provider::{CATALOG_DEVICE, DeviceProvider, WAL_DEVICE};

/// What a failed `flush` leaves behind.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FlushFailure {
    /// Nothing reached the medium; the dirty data stays queued, so a later
    /// flush that succeeds persists it (a retry works).
    #[default]
    KeepDirty,
    /// Linux's behaviour on an `fsync` error: some of the dirty data
    /// reached the medium, the rest is dropped for good, and reads still
    /// show all of it until the next crash. A retried flush then succeeds
    /// without persisting what was dropped.
    DropDirty,
}

/// Which devices can tear a page when power fails mid-write.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TearScope {
    /// Every page write is atomic (a medium with 4 KiB atomic writes).
    #[default]
    Never,
    /// Only the WAL and the catalog, whose formats are built to detect and
    /// survive a torn page (CRCs, two header slots, two superblocks).
    LogAndCatalog,
    /// Every device, heaps included.
    Every,
}

impl TearScope {
    fn covers(self, device: &str) -> bool {
        match self {
            Self::Never => false,
            Self::LogAndCatalog => device == WAL_DEVICE || device == CATALOG_DEVICE,
            Self::Every => true,
        }
    }
}

/// The fault plan: how often each kind of I/O fails and what a crash does.
///
/// Probabilities are in basis points (1/10 000), so `100` is 1 %.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FaultConfig {
    /// A `read_page` fails.
    pub read_error_bp: u32,
    /// A `write_page` or `truncate` fails (nothing is written).
    pub write_error_bp: u32,
    /// A `flush` fails (see [`FlushFailure`]).
    pub flush_error_bp: u32,
    /// Opening, creating or removing a device fails.
    pub open_error_bp: u32,
    /// What a failed flush leaves behind.
    pub flush_failure: FlushFailure,
    /// On a crash, the chance that each unflushed operation survives.
    pub crash_keep_bp: u32,
    /// On a crash, the chance that a surviving write tears.
    pub torn_write_bp: u32,
    /// Which devices can tear.
    pub tear_scope: TearScope,
    /// Bytes a torn write keeps or loses together.
    pub sector_size: usize,
}

impl FaultConfig {
    /// No injected I/O errors; a crash keeps or loses each unflushed
    /// operation with even odds and tears nothing.
    #[must_use]
    pub const fn crashes_only() -> Self {
        Self {
            read_error_bp: 0,
            write_error_bp: 0,
            flush_error_bp: 0,
            open_error_bp: 0,
            flush_failure: FlushFailure::KeepDirty,
            crash_keep_bp: 5_000,
            torn_write_bp: 0,
            tear_scope: TearScope::Never,
            sector_size: 512,
        }
    }
}

impl Default for FaultConfig {
    fn default() -> Self {
        Self::crashes_only()
    }
}

/// The kind of I/O an error was injected into.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum IoOp {
    /// `read_page`.
    Read,
    /// `write_page`.
    Write,
    /// `flush`.
    Flush,
    /// `truncate`.
    Truncate,
    /// Opening, creating or removing a device.
    Open,
}

/// Errors of a simulated device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SimIoError {
    /// The fault plan failed this operation.
    Injected {
        /// What failed.
        op: IoOp,
        /// On which device.
        device: String,
    },
    /// The handle belongs to an engine that crashed: the machine has
    /// restarted since it was opened.
    Crashed,
    /// The device was removed (or replaced) since the handle was opened.
    Removed,
}

impl fmt::Display for SimIoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Injected { op, device } => {
                write!(f, "injected {op:?} error on simulated device {device}")
            }
            Self::Crashed => f.write_str("simulated device used after a crash"),
            Self::Removed => f.write_str("simulated device was removed"),
        }
    }
}

impl core::error::Error for SimIoError {}

/// Counters for one simulation, for reports and for checking that a run
/// actually exercised the faults it was meant to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SimStats {
    /// Page reads.
    pub reads: u64,
    /// Page writes.
    pub writes: u64,
    /// Flushes, failed or not.
    pub flushes: u64,
    /// Injected errors, of every kind.
    pub injected: u64,
    /// Injected flush errors.
    pub injected_flush: u64,
    /// Crashes.
    pub crashes: u64,
    /// What the crashes did to unflushed operations.
    pub crash: CrashOutcome,
}

/// FNV-1a over 64-bit words.
fn fold(hash: &mut u64, words: &[u64]) {
    for word in words {
        for byte in word.to_le_bytes() {
            *hash ^= u64::from(byte);
            *hash = hash.wrapping_mul(0x0000_0100_0000_01B3);
        }
    }
}

#[derive(Debug)]
struct WorldState {
    rng: SimRng,
    config: FaultConfig,
    faults_enabled: bool,
    generation: u64,
    next_disk: u64,
    disks: BTreeMap<u64, (String, SimDisk)>,
    names: BTreeMap<String, u64>,
    stats: SimStats,
    trace: u64,
}

impl WorldState {
    /// Folds an event into the trace hash.
    fn trace(&mut self, words: &[u64]) {
        fold(&mut self.trace, words);
    }

    /// Draws whether the plan fails this operation now.
    fn inject(&mut self, op: IoOp) -> bool {
        if !self.faults_enabled {
            return false;
        }
        let bp = match op {
            IoOp::Read => self.config.read_error_bp,
            IoOp::Write | IoOp::Truncate => self.config.write_error_bp,
            IoOp::Flush => self.config.flush_error_bp,
            IoOp::Open => self.config.open_error_bp,
        };
        let fail = self.rng.chance_bp(bp);
        if fail {
            self.stats.injected += 1;
            if op == IoOp::Flush {
                self.stats.injected_flush += 1;
            }
        }
        fail
    }

    const fn fenced(&self, generation: u64) -> Result<(), SimIoError> {
        if generation == self.generation {
            Ok(())
        } else {
            Err(SimIoError::Crashed)
        }
    }

    fn disk(&mut self, generation: u64, id: u64) -> Result<&mut (String, SimDisk), SimIoError> {
        self.fenced(generation)?;
        self.disks.get_mut(&id).ok_or(SimIoError::Removed)
    }

    fn new_disk(&mut self, name: &str) -> u64 {
        let id = self.next_disk;
        self.next_disk += 1;
        self.disks
            .insert(id, (name.to_string(), SimDisk::default()));
        if let Some(old) = self.names.insert(name.to_string(), id) {
            self.disks.remove(&old);
        }
        id
    }
}

/// A simulated machine holding one database's devices.
///
/// Cheap to clone: clones share the machine. Everything random comes from
/// the seed, and the engine drives devices from one thread, so a run is
/// reproducible from its seed; [`trace_hash`](Self::trace_hash) proves it.
///
/// Device metadata (which devices exist) is durable at once, as on a file
/// system that journals metadata synchronously; page contents are durable
/// only after a flush.
#[derive(Debug, Clone)]
pub struct SimWorld {
    state: Arc<Mutex<WorldState>>,
}

impl SimWorld {
    /// A machine with no devices, drawing every fault from `seed`.
    #[must_use]
    pub fn new(seed: u64, config: FaultConfig) -> Self {
        Self {
            state: Arc::new(Mutex::new(WorldState {
                rng: SimRng::new(seed),
                config,
                faults_enabled: true,
                generation: 0,
                next_disk: 0,
                disks: BTreeMap::new(),
                names: BTreeMap::new(),
                stats: SimStats::default(),
                trace: 0xCBF2_9CE4_8422_2325,
            })),
        }
    }

    /// A provider for an engine running on this machine now. It and its
    /// devices stop working at the next [`crash`](Self::crash).
    #[must_use]
    pub fn provider(&self) -> SimProvider {
        SimProvider {
            world: self.clone(),
            generation: self.state.lock().generation,
        }
    }

    /// Cuts the power: every unflushed operation on every disk survives,
    /// is lost or tears, as the fault plan says, and every provider and
    /// device handed out so far is fenced off (its I/O fails with
    /// [`SimIoError::Crashed`]). Drop the old engine and open a new one on
    /// a fresh [`provider`](Self::provider) to restart.
    pub fn crash(&self) -> CrashOutcome {
        let mut state = self.state.lock();
        let state = &mut *state;
        state.generation += 1;
        state.stats.crashes += 1;
        let config = state.config;
        let mut total = CrashOutcome::default();
        for (id, (name, disk)) in &mut state.disks {
            let policy = CrashPolicy {
                keep_bp: config.crash_keep_bp,
                torn_bp: if config.tear_scope.covers(name) {
                    config.torn_write_bp
                } else {
                    0
                },
                sector_size: config.sector_size,
            };
            let outcome = disk.crash(&mut state.rng, policy);
            total.add(outcome);
            fold(
                &mut state.trace,
                &[7, *id, outcome.kept, outcome.lost, outcome.torn],
            );
        }
        state.stats.crash.add(total);
        total
    }

    /// Turns injected I/O errors on or off (crashes still follow the
    /// plan). Off is for checking a database without disturbing it.
    pub fn set_faults_enabled(&self, enabled: bool) {
        self.state.lock().faults_enabled = enabled;
    }

    /// Replaces the fault plan.
    pub fn set_config(&self, config: FaultConfig) {
        self.state.lock().config = config;
    }

    /// The fault plan.
    #[must_use]
    pub fn config(&self) -> FaultConfig {
        self.state.lock().config
    }

    /// Errors injected so far. Compare before and after an operation to
    /// learn whether a fault hit it.
    #[must_use]
    pub fn injected(&self) -> u64 {
        self.state.lock().stats.injected
    }

    /// The counters so far.
    #[must_use]
    pub fn stats(&self) -> SimStats {
        self.state.lock().stats
    }

    /// A hash of every I/O event and its outcome so far. Two runs from the
    /// same seed and workload must end with the same hash.
    #[must_use]
    pub fn trace_hash(&self) -> u64 {
        self.state.lock().trace
    }

    /// Unflushed operations on the device `name` (`0` if it does not
    /// exist).
    #[must_use]
    pub fn pending_ops(&self, name: &str) -> usize {
        let state = self.state.lock();
        state
            .names
            .get(name)
            .and_then(|id| state.disks.get(id))
            .map_or(0, |(_, disk)| disk.pending_len())
    }

    /// Names of the devices that exist, in order.
    #[must_use]
    pub fn device_names(&self) -> alloc::vec::Vec<String> {
        self.state.lock().names.keys().cloned().collect()
    }
}

/// [`DeviceProvider`] over a [`SimWorld`], valid until the machine's next
/// crash.
#[derive(Debug, Clone)]
pub struct SimProvider {
    world: SimWorld,
    generation: u64,
}

impl SimProvider {
    fn begin(&self, name: &str, tag: u64) -> Result<(), StorageError> {
        let mut state = self.world.state.lock();
        state.fenced(self.generation).map_err(to_storage)?;
        let fail = state.inject(IoOp::Open);
        state.trace(&[tag, u64::from(fail), name.len() as u64]);
        if fail {
            return Err(to_storage(SimIoError::Injected {
                op: IoOp::Open,
                device: name.to_string(),
            }));
        }
        Ok(())
    }

    fn handle(&self, id: u64, name: &str) -> SimDevice {
        SimDevice {
            world: self.world.clone(),
            generation: self.generation,
            id,
            name: name.to_string(),
        }
    }
}

fn to_storage(error: SimIoError) -> StorageError {
    StorageError::Other(error.to_string())
}

impl DeviceProvider for SimProvider {
    type Device = SimDevice;

    fn open_device(&mut self, name: &str) -> Result<Self::Device, StorageError> {
        self.begin(name, 1)?;
        let mut state = self.world.state.lock();
        let id = match state.names.get(name) {
            Some(id) => *id,
            None => state.new_disk(name),
        };
        drop(state);
        Ok(self.handle(id, name))
    }

    fn create_device(&mut self, name: &str) -> Result<Self::Device, StorageError> {
        self.begin(name, 2)?;
        let id = self.world.state.lock().new_disk(name);
        Ok(self.handle(id, name))
    }

    fn device_exists(&self, name: &str) -> bool {
        self.world.state.lock().names.contains_key(name)
    }

    fn remove_device(&mut self, name: &str) -> Result<(), StorageError> {
        self.begin(name, 3)?;
        let mut state = self.world.state.lock();
        if let Some(id) = state.names.remove(name) {
            state.disks.remove(&id);
        }
        Ok(())
    }
}

/// One simulated device, as an engine holds it.
#[derive(Debug, Clone)]
pub struct SimDevice {
    world: SimWorld,
    generation: u64,
    id: u64,
    name: String,
}

impl SimDevice {
    /// Runs `f` on the disk unless the plan injects an `op` error first.
    fn io<T>(
        &self,
        op: IoOp,
        page_id: PageId,
        f: impl FnOnce(&mut SimDisk, &mut SimRng) -> T,
    ) -> Result<T, SimIoError> {
        let mut guard = self.world.state.lock();
        let state = &mut *guard;
        state.disk(self.generation, self.id)?;
        let fail = state.inject(op);
        state.trace(&[10 + op as u64, self.id, page_id, u64::from(fail)]);
        match op {
            IoOp::Read => state.stats.reads += 1,
            IoOp::Write => state.stats.writes += 1,
            IoOp::Flush => state.stats.flushes += 1,
            IoOp::Truncate | IoOp::Open => {}
        }
        if fail {
            if op == IoOp::Flush
                && state.config.flush_failure == FlushFailure::DropDirty
                && let Some((_, disk)) = state.disks.get_mut(&self.id)
            {
                disk.fail_flush_dropping(&mut state.rng);
            }
            return Err(SimIoError::Injected {
                op,
                device: self.name.clone(),
            });
        }
        let (_, disk) = state.disks.get_mut(&self.id).ok_or(SimIoError::Removed)?;
        Ok(f(disk, &mut state.rng))
    }
}

impl BlockDevice for SimDevice {
    type Error = SimIoError;

    fn read_page(&mut self, page_id: PageId, buf: &mut [u8; PAGE_SIZE]) -> Result<(), Self::Error> {
        self.io(IoOp::Read, page_id, |disk, _| disk.read(page_id, buf))
    }

    fn write_page(&mut self, page_id: PageId, buf: &[u8; PAGE_SIZE]) -> Result<(), Self::Error> {
        self.io(IoOp::Write, page_id, |disk, _| disk.write(page_id, buf))
    }

    fn flush(&mut self) -> Result<(), Self::Error> {
        self.io(IoOp::Flush, 0, |disk, _| disk.flush())
    }

    fn page_count(&self) -> PageId {
        let state = self.world.state.lock();
        if state.generation != self.generation {
            return 0;
        }
        state
            .disks
            .get(&self.id)
            .map_or(0, |(_, disk)| disk.page_count())
    }

    fn truncate(&mut self, page_count: PageId) -> Result<(), Self::Error> {
        self.io(IoOp::Truncate, page_count, |disk, _| {
            disk.truncate(page_count);
        })
    }
}
