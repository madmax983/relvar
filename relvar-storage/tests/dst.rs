//! Deterministic simulation testing (DST) of the persistent engine
//! (ADR 0007).
//!
//! TTM: RM Prescription 17 (transactions are atomic and durable), RM
//! Proscription 2 (no duplicate tuples), RM Proscription 6 (no physical
//! identifiers reach the logical model).
//!
//! Each seed builds a simulated machine ([`relvar_storage::sim`]) and runs a
//! random workload on the real `PersistentEngine` against it: up to three
//! interleaved transactions, autocommit writes, relvar creation and
//! removal, manual and automatic checkpoints (including tiny automatic
//! thresholds, so the WAL is truncated all the time), clean restarts and
//! power failures. The machine loses or tears unflushed writes on a crash
//! and, depending on the seed's fault profile, fails reads, writes, flushes
//! and device opens.
//!
//! A seed also picks how the engine keeps relvar values in memory
//! (ADR 0013): not at all, or with every cached read checked against a heap
//! scan, or neither, so faults hit both ways of reading.
//!
//! A reference model tracks the committed database. After every step, and
//! after every recovery, the engine must agree with it:
//!
//! - a live transaction reads exactly its snapshot plus its own writes;
//! - outside a transaction, every relvar holds exactly its committed value;
//! - recovery after any crash succeeds, and keeps every commit that
//!   returned `Ok` and nothing of any transaction that did not commit;
//! - an operation that fails without an injected fault is a bug;
//! - a commit that fails because of a fault may or may not have committed
//!   (the engine says so), and recovery must pick one outcome;
//! - the same seed gives the same I/O history, bit for bit.
//!
//! Transactions write disjoint keys (transaction slot `s` only writes ids
//! with `id % 4 == s`, autocommits use `3`), so no write conflict can occur
//! and the model stays exact; conflicts and isolation are covered
//! exhaustively by `ttm_model_check.rs`. An injected fault that fails an
//! operation is followed by a crash: like a database that panics on an
//! I/O error, the harness does not trust in-memory state the disk has
//! diverged from. Faults that do not fail an operation (a failed automatic
//! checkpoint) are carried on from, and must do no harm, unless the engine
//! says it needs a reopen.
//!
//! Knobs (all optional):
//!
//! - `RELVAR_DST_SEEDS`: number of seeds (default 48; CI's `cargo xtask
//!   dst` runs thousands);
//! - `RELVAR_DST_FIRST_SEED`: the first seed (default 0);
//! - `RELVAR_DST_SEED`: run this one seed only, to replay a failure;
//! - `RELVAR_DST_STEPS`: workload steps per seed (default 250);
//! - `RELVAR_DST_REPORT`: on failure, also write a Markdown report of the
//!   failing seeds (message and replay command for each) to this path. The
//!   nightly workflow files it as a GitHub issue.
//!
//! A failure names its seed and the line that replays it.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU64;
use std::panic::{AssertUnwindSafe, catch_unwind};

use relvar_core::storage_engine::{IsolationLevel, StorageEngine};
use relvar_core::tuple;
use relvar_core::types::{RelationType, ScalarType, TupleType};
use relvar_core::values::{Relation, ScalarValue};
use relvar_storage::PersistentEngine;
use relvar_storage::persistent_engine::{AutoCheckpoint, PersistentSnapshot};
use relvar_storage::sim::{FaultConfig, FlushFailure, SimProvider, SimRng, SimWorld, TearScope};

type Engine = PersistentEngine<SimProvider>;

/// A relvar value in the model: its `id`s.
type Ids = BTreeSet<i64>;

/// The database in the model: relvar name to value.
type Db = BTreeMap<String, Ids>;

/// Interleaved explicit transactions.
const SLOTS: usize = 3;
/// Ids are partitioned by `id % OWNERS`: one class per slot, plus one for
/// autocommit writes.
const OWNERS: i64 = SLOTS as i64 + 1;
/// The class autocommit writes use.
const AUTOCOMMIT: usize = SLOTS;
/// Ids are drawn from `0..ID_RANGE`.
const ID_RANGE: i64 = 40;
/// Relvars that always exist.
const FIXED: [&str; 2] = ["R", "S"];
/// The relvar the workload creates and drops.
const DYNAMIC: &str = "T";
/// Reopen attempts under injected faults before recovery runs fault-free.
const RECOVERY_ATTEMPTS: usize = 8;

fn heading() -> RelationType {
    RelationType::new(TupleType::new().with_attribute("id", ScalarType::Int))
}

fn ids(relation: &Relation) -> Ids {
    relation
        .tuples()
        .map(|t| match t.get("id") {
            Some(ScalarValue::Int(id)) => *id,
            other => panic!("unexpected id {other:?}"),
        })
        .collect()
}

fn relation_of(values: &Ids) -> Relation {
    let mut relation = Relation::new(heading());
    for id in values {
        relation
            .insert(tuple! { id: *id })
            .expect("tuple matches heading");
    }
    relation
}

/// Deletes `id` from `relvar`, whose value after that is `after`: by
/// storing the new value, or by the change alone.
fn remove(
    engine: &mut Engine,
    relvar: &str,
    id: i64,
    after: &Relation,
    by_change: bool,
) -> Result<(), relvar_core::storage_engine::StorageError> {
    if by_change {
        engine.apply_changes(
            relvar,
            &relation_of(&Ids::from([id])),
            &relation_of(&Ids::new()),
        )
    } else {
        engine.store_relation(relvar, after)
    }
}

/// How one seed's machine misbehaves.
#[derive(Debug, Clone, Copy)]
enum Profile {
    /// Power failures only.
    Crashes,
    /// Plus read, write, flush and open errors; a failed flush keeps its
    /// dirty data for a retry.
    IoErrors,
    /// Plus Linux `fsync` semantics: a failed flush drops dirty data.
    FsyncDrops,
    /// Power failures that tear pages on every device: WAL, catalog,
    /// heaps and their page journals (ADR 0008, issue #1266).
    TornPages,
    /// Torn pages, and a failed flush drops dirty data as Linux `fsync`
    /// does.
    TornPagesFsyncDrops,
}

impl Profile {
    fn of(seed: u64) -> Self {
        match seed % 5 {
            0 => Self::Crashes,
            1 => Self::IoErrors,
            2 => Self::FsyncDrops,
            3 => Self::TornPages,
            _ => Self::TornPagesFsyncDrops,
        }
    }

    fn config(self) -> FaultConfig {
        let mut config = FaultConfig::crashes_only();
        match self {
            Self::Crashes => {}
            Self::IoErrors | Self::FsyncDrops => {
                config.read_error_bp = 20;
                config.write_error_bp = 40;
                config.flush_error_bp = 80;
                config.open_error_bp = 50;
                if matches!(self, Self::FsyncDrops) {
                    config.flush_failure = FlushFailure::DropDirty;
                }
            }
            Self::TornPages | Self::TornPagesFsyncDrops => {
                config.torn_write_bp = 5_000;
                config.tear_scope = TearScope::Every;
                // A failed flush, then the crash that follows any fault, is
                // a power failure in the middle of an fsync: what tears a
                // page the engine rewrites in place. Heap writes reach the
                // device only during a flush (their page journal batches
                // them), so without this no heap page is ever in flight.
                config.flush_error_bp = 300;
                if matches!(self, Self::TornPagesFsyncDrops) {
                    config.flush_failure = FlushFailure::DropDirty;
                }
            }
        }
        config
    }
}

/// How one seed's engine keeps relvar values in memory (ADR 0013).
#[derive(Debug, Clone, Copy)]
enum CacheMode {
    /// Not at all: every read scans the heap.
    Off,
    /// With the default capacity.
    On,
    /// With the default capacity, each cached read checked against a scan.
    Checked,
    /// Checked, and too small for every relvar at once.
    Small,
}

impl CacheMode {
    /// From the seed itself, not its random stream, so that seeds recorded
    /// before the cache existed still replay the same workload.
    fn of(seed: u64) -> Self {
        match seed / 5 % 4 {
            0 => Self::Off,
            1 => Self::On,
            2 => Self::Checked,
            _ => Self::Small,
        }
    }

    fn apply(self, engine: &mut Engine) {
        match self {
            Self::Off => engine.set_value_cache_capacity(0),
            Self::On | Self::Checked => {}
            Self::Small => engine.set_value_cache_capacity(ID_RANGE as usize / 2),
        }
        engine.set_value_cache_check(matches!(self, Self::Checked | Self::Small));
    }
}

/// A live transaction in the model.
struct Live {
    handle: PersistentSnapshot,
    /// What it sees: its snapshot plus its own writes.
    view: Db,
}

/// A transaction end whose outcome a fault left unknown.
struct Uncertain {
    /// The database if it committed.
    if_committed: Db,
}

/// One seed's run.
struct Sim {
    seed: u64,
    rng: SimRng,
    world: SimWorld,
    engine: Option<Engine>,
    policy: AutoCheckpoint,
    /// Whether heaps keep almost no changed page in memory, so that pages of
    /// live transactions reach the disk all the time.
    eager_write_back: bool,
    value_cache: CacheMode,
    /// The committed database.
    committed: Db,
    slots: [Option<Live>; SLOTS],
    uncertain: Option<Uncertain>,
    /// Whether `DYNAMIC`'s existence is unknown (its DDL hit a fault).
    dynamic_uncertain: bool,
    log: Vec<String>,
    steps: Stats,
}

/// What a run exercised, to check the workload reaches what it should.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Stats {
    commits: u64,
    crashes: u64,
    recoveries_under_faults: u64,
    faulted_ops: u64,
    uncertain_resolved_committed: u64,
    uncertain_resolved_aborted: u64,
}

/// The outcome of one engine call as the harness sees it.
enum Outcome<T> {
    Ok(T),
    /// Failed because of an injected fault.
    Faulted,
}

impl Sim {
    fn new(seed: u64) -> Self {
        let mut rng = SimRng::new(seed);
        let world = SimWorld::new(rng.fork().next_u64(), Profile::of(seed).config());
        let policy = match rng.below(3) {
            0 => AutoCheckpoint::Disabled,
            1 => AutoCheckpoint::default(),
            _ => AutoCheckpoint::AtWalBytes(
                NonZeroU64::new(1 + rng.below(64 * 1024)).expect("positive"),
            ),
        };
        let eager_write_back = rng.below(2) == 0;
        let mut sim = Self {
            seed,
            rng,
            world,
            engine: None,
            policy,
            eager_write_back,
            value_cache: CacheMode::of(seed),
            committed: Db::new(),
            slots: [None, None, None],
            uncertain: None,
            dynamic_uncertain: false,
            log: Vec::new(),
            steps: Stats::default(),
        };
        // Setup runs fault-free: the workload starts from a known database.
        sim.world.set_faults_enabled(false);
        let mut engine = PersistentEngine::open_on(sim.world.provider()).expect("open");
        engine.set_auto_checkpoint(policy);
        sim.value_cache.apply(&mut engine);
        if eager_write_back {
            engine.set_heap_write_back_threshold(1);
        }
        for name in FIXED {
            engine.create_relation(name, heading()).expect("create");
            sim.committed.insert(name.to_string(), Ids::new());
        }
        sim.engine = Some(engine);
        sim.world.set_faults_enabled(true);
        sim.note(format!(
            "profile {:?}, policy {policy:?}, eager write-back {eager_write_back}, \
             value cache {:?}",
            Profile::of(seed),
            sim.value_cache
        ));
        sim
    }

    fn note(&mut self, line: String) {
        self.log.push(line);
    }

    fn fail(&self, what: &str) -> ! {
        let tail: Vec<&String> = self.log.iter().rev().take(25).collect();
        let mut history = String::new();
        for line in tail.iter().rev() {
            history.push_str("\n  ");
            history.push_str(line);
        }
        panic!(
            "DST seed {} failed: {what}\nlast steps:{history}\nreplay: RELVAR_DST_SEED={} \
             cargo test --release -p relvar-storage --features sim --test dst",
            self.seed, self.seed
        );
    }

    fn engine(&mut self) -> &mut Engine {
        match self.engine.as_mut() {
            Some(engine) => engine,
            None => panic!("engine is open between steps"),
        }
    }

    /// Runs `f` on the engine and sorts its result: success, a failure an
    /// injected fault explains, or a bug.
    fn call<T>(
        &mut self,
        what: &str,
        f: impl FnOnce(&mut Engine) -> Result<T, relvar_core::storage_engine::StorageError>,
    ) -> Outcome<T> {
        let before = self.world.injected();
        let result = f(self.engine());
        match result {
            Ok(value) => Outcome::Ok(value),
            Err(error) if self.world.injected() > before => {
                self.note(format!("  {what}: faulted ({error})"));
                self.steps.faulted_ops += 1;
                Outcome::Faulted
            }
            Err(error) => self.fail(&format!("{what} failed with no fault injected: {error}")),
        }
    }

    /// Runs `f` with `slot`'s transaction ambient.
    fn in_txn<T>(
        &mut self,
        slot: usize,
        what: &str,
        f: impl FnOnce(&mut Engine) -> Result<T, relvar_core::storage_engine::StorageError>,
    ) -> Outcome<T> {
        let handle = match &self.slots[slot] {
            Some(live) => live.handle.clone(),
            None => panic!("slot {slot} is live"),
        };
        let engine = self.engine();
        let _ = engine.suspend_transaction();
        if let Err(error) = engine.resume_transaction(&handle) {
            self.fail(&format!("resume slot {slot}: {error}"));
        }
        let outcome = self.call(what, f);
        let _ = self.engine().suspend_transaction();
        outcome
    }

    fn pick_id(&mut self, owner: usize) -> i64 {
        let classes = ID_RANGE / OWNERS;
        self.rng.below(classes as u64) as i64 * OWNERS + owner as i64
    }

    fn pick_relvar(&mut self, view: &Db) -> String {
        let names: Vec<&String> = view.keys().collect();
        names[self.rng.below(names.len() as u64) as usize].clone()
    }

    fn live_count(&self) -> usize {
        self.slots.iter().filter(|s| s.is_some()).count()
    }

    fn run(&mut self, steps: usize) {
        for step in 0..steps {
            let choice = self.rng.below(100);
            self.note(format!("step {step}: choice {choice}"));
            match choice {
                0..=11 => self.begin(),
                12..=31 => self.txn_insert(),
                32..=41 => self.txn_delete(),
                42..=49 => self.txn_read(),
                50..=59 => self.commit(),
                60..=63 => self.rollback(),
                64..=73 => self.autocommit(),
                74..=76 => self.ddl(),
                77..=80 => self.checkpoint(),
                81..=83 => self.restart(),
                84..=88 => self.crash_and_recover("power failure"),
                _ => self.check_committed(),
            }
            self.check_auto_checkpoint();
        }
        self.crash_and_recover("final power failure");
    }

    fn begin(&mut self) {
        let Some(slot) = (0..SLOTS).find(|s| self.slots[*s].is_none()) else {
            return;
        };
        let _ = self.engine().suspend_transaction();
        let outcome = self.call("begin", |e| {
            let handle = e.begin_transaction_with_isolation(IsolationLevel::RepeatableRead)?;
            let _ = e.suspend_transaction();
            Ok(handle)
        });
        match outcome {
            Outcome::Ok(handle) => {
                self.note(format!("  begin slot {slot}"));
                self.slots[slot] = Some(Live {
                    handle,
                    view: self.committed.clone(),
                });
            }
            Outcome::Faulted => self.crash_and_recover("fault in begin"),
        }
    }

    fn live_slot(&mut self) -> Option<usize> {
        let live: Vec<usize> = (0..SLOTS).filter(|s| self.slots[*s].is_some()).collect();
        if live.is_empty() {
            None
        } else {
            Some(live[self.rng.below(live.len() as u64) as usize])
        }
    }

    fn view(&self, slot: usize) -> Db {
        self.slots[slot]
            .as_ref()
            .map(|live| live.view.clone())
            .unwrap_or_default()
    }

    fn txn_insert(&mut self) {
        let Some(slot) = self.live_slot() else {
            return;
        };
        let view = self.view(slot);
        let name = self.pick_relvar(&view);
        let id = self.pick_id(slot);
        self.note(format!("  slot {slot} insert {name} {id}"));
        let target = name.clone();
        match self.in_txn(slot, "insert", |e| {
            e.insert_tuple(&target, tuple! { id: id })
        }) {
            Outcome::Ok(()) => {
                if let Some(live) = &mut self.slots[slot] {
                    live.view.entry(name).or_default().insert(id);
                }
            }
            Outcome::Faulted => self.crash_and_recover("fault in insert"),
        }
    }

    fn txn_delete(&mut self) {
        let Some(slot) = self.live_slot() else {
            return;
        };
        let view = self.view(slot);
        let name = self.pick_relvar(&view);
        let mine: Vec<i64> = view[&name]
            .iter()
            .copied()
            .filter(|id| id % OWNERS == slot as i64)
            .collect();
        let Some(&id) = mine.get(self.rng.below(mine.len().max(1) as u64) as usize) else {
            return;
        };
        let mut kept = view[&name].clone();
        kept.remove(&id);
        self.note(format!("  slot {slot} delete {name} {id}"));
        let target = name.clone();
        let value = relation_of(&kept);
        let by_change = self.rng.below(2) == 0;
        match self.in_txn(slot, "delete", |e| {
            remove(e, &target, id, &value, by_change)
        }) {
            Outcome::Ok(()) => {
                if let Some(live) = &mut self.slots[slot] {
                    live.view.insert(name, kept);
                }
            }
            Outcome::Faulted => self.crash_and_recover("fault in delete"),
        }
    }

    fn txn_read(&mut self) {
        let Some(slot) = self.live_slot() else {
            return;
        };
        let view = self.view(slot);
        let name = self.pick_relvar(&view);
        let target = name.clone();
        match self.in_txn(slot, "read", |e| e.load_relation(&target)) {
            Outcome::Ok(relation) => {
                let seen = ids(&relation);
                if seen != view[&name] {
                    self.fail(&format!(
                        "slot {slot} reads {name} = {seen:?}, its snapshot plus its writes is {:?}",
                        view[&name]
                    ));
                }
            }
            // A failed read changes nothing.
            Outcome::Faulted => {}
        }
    }

    fn commit(&mut self) {
        let Some(slot) = self.live_slot() else {
            return;
        };
        let Some(live) = self.slots[slot].take() else {
            return;
        };
        let after = self.merge(slot, &live.view);
        let _ = self.engine().suspend_transaction();
        let handle = live.handle.clone();
        self.note(format!("  commit slot {slot}"));
        match self.call("commit", |e| e.commit_transaction(handle)) {
            Outcome::Ok(()) => {
                self.committed = after;
                self.steps.commits += 1;
            }
            Outcome::Faulted => {
                self.uncertain = Some(Uncertain {
                    if_committed: after,
                });
                self.crash_and_recover("fault in commit");
            }
        }
    }

    /// The committed database once `slot`'s writes (its own id class)
    /// are applied.
    fn merge(&self, slot: usize, view: &Db) -> Db {
        let owner = slot as i64;
        let mut after = self.committed.clone();
        for (name, value) in &mut after {
            value.retain(|id| id % OWNERS != owner);
            if let Some(mine) = view.get(name) {
                value.extend(mine.iter().filter(|id| *id % OWNERS == owner));
            }
        }
        after
    }

    fn rollback(&mut self) {
        let Some(slot) = self.live_slot() else {
            return;
        };
        let Some(live) = self.slots[slot].take() else {
            return;
        };
        let _ = self.engine().suspend_transaction();
        self.note(format!("  rollback slot {slot}"));
        match self.call("rollback", |e| e.rollback_transaction(live.handle)) {
            Outcome::Ok(()) => {}
            // Rolled back or not, an uncommitted transaction vanishes.
            Outcome::Faulted => self.crash_and_recover("fault in rollback"),
        }
    }

    fn autocommit(&mut self) {
        let committed = self.committed.clone();
        let name = self.pick_relvar(&committed);
        let id = self.pick_id(AUTOCOMMIT);
        let delete = committed[&name].contains(&id);
        let mut after = committed.clone();
        if let Some(value) = after.get_mut(&name) {
            if delete {
                value.remove(&id);
            } else {
                value.insert(id);
            }
        }
        self.note(format!(
            "  autocommit {} {name} {id}",
            if delete { "delete" } else { "insert" }
        ));
        let _ = self.engine().suspend_transaction();
        let target = name.clone();
        let value = relation_of(&after[&name]);
        let outcome = if delete {
            let by_change = self.rng.below(2) == 0;
            self.call("autocommit delete", |e| {
                remove(e, &target, id, &value, by_change)
            })
        } else {
            self.call("autocommit insert", |e| {
                e.insert_tuple(&target, tuple! { id: id })
            })
        };
        match outcome {
            Outcome::Ok(()) => {
                self.committed = after;
                self.steps.commits += 1;
            }
            Outcome::Faulted => {
                self.uncertain = Some(Uncertain {
                    if_committed: after,
                });
                self.crash_and_recover("fault in autocommit");
            }
        }
    }

    /// Creates or drops `DYNAMIC`, only while no transaction is live (DDL
    /// is not transactional).
    fn ddl(&mut self) {
        if self.live_count() > 0 {
            return;
        }
        let exists = self.committed.contains_key(DYNAMIC);
        let mut after = self.committed.clone();
        let outcome = if exists {
            self.note(format!("  drop {DYNAMIC}"));
            after.remove(DYNAMIC);
            self.call("drop", |e| e.drop_relation(DYNAMIC))
        } else {
            self.note(format!("  create {DYNAMIC}"));
            after.insert(DYNAMIC.to_string(), Ids::new());
            self.call("create", |e| e.create_relation(DYNAMIC, heading()))
        };
        match outcome {
            Outcome::Ok(()) => self.committed = after,
            Outcome::Faulted => {
                self.uncertain = Some(Uncertain {
                    if_committed: after,
                });
                self.dynamic_uncertain = true;
                self.crash_and_recover("fault in DDL");
            }
        }
    }

    fn checkpoint(&mut self) {
        self.note("  checkpoint".to_string());
        match self.call("checkpoint", Engine::checkpoint) {
            Outcome::Ok(()) => {}
            // The contract: a failed checkpoint leaves a database that
            // reopens correctly. Prove it.
            Outcome::Faulted => self.crash_and_recover("fault in checkpoint"),
        }
    }

    /// A failed automatic checkpoint does not fail the transaction end it
    /// follows: carry on, and let later checks find any harm. If it failed
    /// at the log switch, the engine refuses everything until a reopen
    /// (ADR 0003) and says so: crash, as after any fault that fails an
    /// operation.
    fn check_auto_checkpoint(&mut self) {
        if let Some(engine) = self.engine.as_mut()
            && let Some(error) = engine.take_auto_checkpoint_error()
        {
            let needs_reopen = engine.needs_reopen();
            self.note(format!("  automatic checkpoint failed: {error}"));
            if needs_reopen {
                self.crash_and_recover("automatic checkpoint left the log indeterminate");
            }
        }
    }

    /// A clean shutdown and restart: nothing is lost, live transactions
    /// end as aborted.
    fn restart(&mut self) {
        self.note("  restart".to_string());
        self.engine = None;
        self.end_live();
        self.reopen();
        self.verify_recovered();
    }

    fn end_live(&mut self) {
        for slot in &mut self.slots {
            *slot = None;
        }
    }

    fn crash_and_recover(&mut self, why: &str) {
        self.steps.crashes += 1;
        self.engine = None;
        let outcome = self.world.crash();
        self.note(format!("  crash ({why}): {outcome:?}"));
        self.end_live();
        self.reopen();
        self.verify_recovered();
    }

    /// Opens the engine, crashing again whenever recovery itself hits an
    /// injected fault (recovery must survive being interrupted), and
    /// finally recovering fault-free.
    fn reopen(&mut self) {
        for attempt in 0..=RECOVERY_ATTEMPTS {
            if attempt == RECOVERY_ATTEMPTS {
                self.world.set_faults_enabled(false);
            }
            let before = self.world.injected();
            match PersistentEngine::open_on(self.world.provider()) {
                Ok(mut engine) => {
                    engine.set_auto_checkpoint(self.policy);
                    self.value_cache.apply(&mut engine);
                    if self.eager_write_back {
                        engine.set_heap_write_back_threshold(1);
                    }
                    self.engine = Some(engine);
                    if attempt > 0 {
                        self.steps.recoveries_under_faults += 1;
                    }
                    self.world.set_faults_enabled(true);
                    return;
                }
                Err(error) if self.world.injected() > before => {
                    let outcome = self.world.crash();
                    self.note(format!(
                        "  recovery faulted ({error}); crash again: {outcome:?}"
                    ));
                }
                Err(error) => self.fail(&format!("recovery failed: {error}")),
            }
        }
    }

    /// After a recovery: the database is the committed one, or, for an
    /// operation a fault interrupted, the one it would have committed.
    fn verify_recovered(&mut self) {
        let recovered = self.read_database();
        if let Some(uncertain) = self.uncertain.take() {
            if recovered == uncertain.if_committed {
                self.note("  uncertain end: committed".to_string());
                self.committed = uncertain.if_committed;
                self.steps.uncertain_resolved_committed += 1;
            } else {
                self.note("  uncertain end: not committed".to_string());
                self.steps.uncertain_resolved_aborted += 1;
            }
        }
        self.dynamic_uncertain = false;
        if recovered != self.committed {
            self.fail(&format!(
                "recovered database {recovered:?} is not the committed one {:?}",
                self.committed
            ));
        }
    }

    /// Every relvar's value outside any transaction, read fault-free.
    fn read_database(&mut self) -> Db {
        self.world.set_faults_enabled(false);
        let engine = self.engine();
        let _ = engine.suspend_transaction();
        let mut names = engine.list_relations();
        names.sort();
        let mut db = Db::new();
        let mut errors = Vec::new();
        for name in names {
            match engine.load_relation(&name) {
                Ok(relation) => {
                    let values = ids(&relation);
                    if values.len() != relation.cardinality() {
                        errors.push(format!("{name} has duplicate tuples"));
                    }
                    db.insert(name, values);
                }
                Err(error) => errors.push(format!("load {name}: {error}")),
            }
        }
        self.world.set_faults_enabled(true);
        if !errors.is_empty() {
            self.fail(&errors.join("; "));
        }
        db
    }

    fn check_committed(&mut self) {
        let db = self.read_database();
        if db != self.committed {
            self.fail(&format!(
                "committed state {db:?} is not the model's {:?}",
                self.committed
            ));
        }
    }
}

/// Runs one seed; returns its I/O fingerprint and what it exercised.
fn run_seed(seed: u64, steps: usize) -> (u64, Stats, relvar_storage::sim::SimStats) {
    let mut sim = Sim::new(seed);
    sim.run(steps);
    (sim.world.trace_hash(), sim.steps, sim.world.stats())
}

fn env_u64(name: &str) -> Option<u64> {
    std::env::var(name).ok().map(|value| match value.parse() {
        Ok(n) => n,
        Err(error) => panic!("{name}={value}: {error}"),
    })
}

fn steps() -> usize {
    env_u64("RELVAR_DST_STEPS").map_or(250, |n| n as usize)
}

/// The text of a caught panic.
fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| payload.downcast_ref::<&str>().map(|s| (*s).to_string()))
        .unwrap_or_else(|| "(non-string panic)".to_string())
}

/// Failures longer than this many lines are cut in the report.
const REPORT_LINES: usize = 40;

/// A Markdown report of a sweep's failures: which seeds failed, why, and
/// how to replay each one.
fn failure_report(seeds: &[u64], steps: usize, failures: &[(u64, String)]) -> String {
    let first = seeds.first().copied().unwrap_or(0);
    let last = seeds.last().copied().unwrap_or(0);
    let mut report = format!(
        "Deterministic simulation testing (ADR 0007) failed for {} of {} seeds \
         (seeds {first}..={last}, {steps} steps each).\n\n",
        failures.len(),
        seeds.len()
    );
    for (seed, message) in failures.iter().take(10) {
        let lines: Vec<&str> = message.lines().collect();
        let shown = lines.len().min(REPORT_LINES);
        report.push_str(&format!(
            "## Seed {seed}\n\n```text\n{}{}\n```\n\nReplay:\n\n```bash\n\
             RELVAR_DST_SEED={seed} RELVAR_DST_STEPS={steps} \
             cargo test --release -p relvar-storage --features sim --test dst\n```\n\n",
            lines[..shown].join("\n"),
            if lines.len() > shown { "\n…" } else { "" },
        ));
    }
    if failures.len() > 10 {
        let rest: Vec<String> = failures[10..].iter().map(|(s, _)| s.to_string()).collect();
        report.push_str(&format!("Also failed: seeds {}.\n", rest.join(", ")));
    }
    report
}

#[test]
fn failure_report_names_each_seed_and_its_replay() {
    let long = (0..50)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut failures = vec![(7, "boom".to_string()), (9, long)];
    failures.extend((100..110).map(|s| (s, "x".to_string())));
    let report = failure_report(&[5, 6, 7, 8, 9], 250, &failures);
    assert!(report.contains("failed for 12 of 5 seeds (seeds 5..=9, 250 steps each)"));
    assert!(report.contains("## Seed 7"));
    assert!(report.contains("RELVAR_DST_SEED=9 RELVAR_DST_STEPS=250 cargo test"));
    assert!(report.contains("line 39\n…"));
    assert!(!report.contains("line 40"));
    assert!(report.contains("Also failed: seeds 108, 109."));
    let message = panic_message(&String::from("owned"));
    assert_eq!(message, "owned");
    assert_eq!(panic_message(&"static"), "static");
    assert_eq!(panic_message(&3_u8), "(non-string panic)");
}

/// The main sweep: many seeds, every profile.
#[test]
fn dst_engine_survives_crashes_and_io_faults() {
    let seeds: Vec<u64> = match env_u64("RELVAR_DST_SEED") {
        Some(seed) => vec![seed],
        None => {
            let first = env_u64("RELVAR_DST_FIRST_SEED").unwrap_or(0);
            let count = env_u64("RELVAR_DST_SEEDS").unwrap_or(48);
            (first..first + count).collect()
        }
    };
    let steps = steps();
    let mut total = Stats::default();
    let mut io = relvar_storage::sim::SimStats::default();
    let mut failures = Vec::new();
    for &seed in &seeds {
        match catch_unwind(AssertUnwindSafe(|| run_seed(seed, steps))) {
            Ok((_, stats, sim)) => {
                total.commits += stats.commits;
                total.crashes += stats.crashes;
                total.recoveries_under_faults += stats.recoveries_under_faults;
                total.faulted_ops += stats.faulted_ops;
                total.uncertain_resolved_committed += stats.uncertain_resolved_committed;
                total.uncertain_resolved_aborted += stats.uncertain_resolved_aborted;
                io.injected += sim.injected;
                io.crash.lost += sim.crash.lost;
                io.crash.torn += sim.crash.torn;
            }
            Err(payload) => failures.push((seed, panic_message(payload.as_ref()))),
        }
    }
    println!(
        "DST: {} seeds x {steps} steps: {total:?}; injected {} faults, lost {} and tore {} \
         unflushed writes",
        seeds.len(),
        io.injected,
        io.crash.lost,
        io.crash.torn
    );
    let failed: Vec<u64> = failures.iter().map(|(seed, _)| *seed).collect();
    if !failures.is_empty()
        && let Some(path) = std::env::var_os("RELVAR_DST_REPORT")
    {
        // Tests run in the package directory; a relative path is taken
        // from the workspace root, where the xtask and the workflow look.
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join(path);
        let report = failure_report(&seeds, steps, &failures);
        if let Err(error) = std::fs::write(&path, report) {
            eprintln!(
                "could not write the DST report to {}: {error}",
                path.display()
            );
        }
    }
    assert!(
        failures.is_empty(),
        "DST failed for seeds {failed:?}; replay one with RELVAR_DST_SEED=<seed>"
    );
    if seeds.len() >= 8 {
        // The sweep must reach what it is for.
        assert!(total.commits > 0 && total.crashes > 0, "{total:?}");
        assert!(
            io.injected > 0 && io.crash.lost > 0 && io.crash.torn > 0,
            "{io:?}"
        );
        assert!(total.faulted_ops > 0, "{total:?}");
    }
}

/// A seed replays exactly: the same I/O history, fault for fault.
#[test]
fn dst_is_deterministic() {
    for seed in [1, 2, 3] {
        let (first, stats, _) = run_seed(seed, 120);
        let (second, again, _) = run_seed(seed, 120);
        assert_eq!(first, second, "seed {seed} replayed differently");
        assert_eq!(stats, again);
    }
    assert_ne!(run_seed(5, 60).0, run_seed(9, 60).0);
}
