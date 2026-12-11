//! One simulated disk: what the OS shows, what the medium holds, and what
//! a crash can do to the difference.
//!
//! The formal model is `verify/verus/sim_disk.rs`; this is its runtime
//! twin, and `sim::tests` checks the two agree on random histories.

use alloc::boxed::Box;
use alloc::vec::Vec;
use relvar_storage_core::page::{PAGE_SIZE, PageId};

use super::rng::SimRng;

/// A page image.
pub(crate) type Page = Box<[u8; PAGE_SIZE]>;

fn zero_page() -> Page {
    Box::new([0u8; PAGE_SIZE])
}

/// A write the OS accepted but the medium may not hold yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PendingOp {
    /// `write_page`.
    Write { page_id: PageId, data: Page },
    /// `truncate` to this many pages.
    Truncate(PageId),
}

/// What a crash did to one disk's unflushed operations.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CrashOutcome {
    /// Operations that reached the medium whole.
    pub kept: u64,
    /// Operations that never reached it.
    pub lost: u64,
    /// Writes that reached it in part: some sectors new, the rest old.
    pub torn: u64,
}

impl CrashOutcome {
    pub(crate) const fn add(&mut self, other: Self) {
        self.kept += other.kept;
        self.lost += other.lost;
        self.torn += other.torn;
    }
}

/// How a crash treats one unflushed operation.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CrashPolicy {
    /// Chance (basis points) that an unflushed operation survives.
    pub keep_bp: u32,
    /// Chance (basis points) that a surviving write is torn instead.
    /// `0` for media that write a page atomically.
    pub torn_bp: u32,
    /// Bytes written atomically when a write tears.
    pub sector_size: usize,
}

/// A disk as two layers: `durable` is the medium, `current` is what reads
/// see (the medium plus the OS's unflushed `pending` operations, in order).
///
/// Invariant: `current == apply(durable, pending)`.
#[derive(Debug, Clone, Default)]
pub(crate) struct SimDisk {
    durable: Vec<Page>,
    current: Vec<Page>,
    pending: Vec<PendingOp>,
}

/// Applies one operation to a page vector, with `MemBlockDevice`'s
/// semantics: writes grow the vector (gaps read as zeros), truncation
/// only shrinks.
fn apply(pages: &mut Vec<Page>, op: &PendingOp) {
    match op {
        PendingOp::Write { page_id, data } => write_into(pages, *page_id, data),
        PendingOp::Truncate(count) => pages.truncate(*count as usize),
    }
}

fn write_into(pages: &mut Vec<Page>, page_id: PageId, data: &[u8; PAGE_SIZE]) {
    let index = page_id as usize;
    while pages.len() <= index {
        pages.push(zero_page());
    }
    pages[index].copy_from_slice(data);
}

fn read_from(pages: &[Page], page_id: PageId, buf: &mut [u8; PAGE_SIZE]) {
    match pages.get(page_id as usize) {
        Some(page) => buf.copy_from_slice(&page[..]),
        None => buf.fill(0),
    }
}

impl SimDisk {
    /// Reads what the OS shows (unflushed writes included).
    pub(crate) fn read(&self, page_id: PageId, buf: &mut [u8; PAGE_SIZE]) {
        read_from(&self.current, page_id, buf);
    }

    /// Reads what the medium holds.
    #[cfg(test)]
    pub(crate) fn read_durable(&self, page_id: PageId, buf: &mut [u8; PAGE_SIZE]) {
        read_from(&self.durable, page_id, buf);
    }

    /// Accepts a write: visible to reads at once, durable after a flush.
    pub(crate) fn write(&mut self, page_id: PageId, data: &[u8; PAGE_SIZE]) {
        let op = PendingOp::Write {
            page_id,
            data: Box::new(*data),
        };
        apply(&mut self.current, &op);
        self.pending.push(op);
    }

    /// Accepts a truncation: visible at once, durable after a flush.
    pub(crate) fn truncate(&mut self, page_count: PageId) {
        let op = PendingOp::Truncate(page_count);
        apply(&mut self.current, &op);
        self.pending.push(op);
    }

    /// Pages the OS shows.
    pub(crate) const fn page_count(&self) -> PageId {
        self.current.len() as PageId
    }

    /// Unflushed operations.
    pub(crate) const fn pending_len(&self) -> usize {
        self.pending.len()
    }

    /// A successful flush: every accepted operation reaches the medium.
    pub(crate) fn flush(&mut self) {
        for op in &self.pending {
            apply(&mut self.durable, op);
        }
        self.pending.clear();
    }

    /// A failed flush that drops the dirty data, as Linux does on an
    /// `fsync` error: each pending operation reaches the medium or not, at
    /// random, and none is retried by a later flush. Reads keep showing all
    /// of them until the next crash, so the OS's view and the medium
    /// disagree — what made `fsync` errors unrecoverable in practice.
    pub(crate) fn fail_flush_dropping(&mut self, rng: &mut SimRng) {
        for op in core::mem::take(&mut self.pending) {
            if rng.chance_bp(5_000) {
                apply(&mut self.durable, &op);
            }
        }
    }

    /// Loses power: each unflushed operation survives, is lost or (a
    /// write) tears, then the OS's view restarts from the medium.
    pub(crate) fn crash(&mut self, rng: &mut SimRng, policy: CrashPolicy) -> CrashOutcome {
        let mut outcome = CrashOutcome::default();
        for op in core::mem::take(&mut self.pending) {
            if !rng.chance_bp(policy.keep_bp) {
                outcome.lost += 1;
                continue;
            }
            match op {
                PendingOp::Write { page_id, data } if rng.chance_bp(policy.torn_bp) => {
                    let mut torn = [0u8; PAGE_SIZE];
                    read_from(&self.durable, page_id, &mut torn);
                    let sector = policy.sector_size.clamp(1, PAGE_SIZE);
                    for start in (0..PAGE_SIZE).step_by(sector) {
                        if rng.chance_bp(5_000) {
                            let end = (start + sector).min(PAGE_SIZE);
                            torn[start..end].copy_from_slice(&data[start..end]);
                        }
                    }
                    write_into(&mut self.durable, page_id, &torn);
                    outcome.torn += 1;
                }
                op => {
                    apply(&mut self.durable, &op);
                    outcome.kept += 1;
                }
            }
        }
        self.current.clone_from(&self.durable);
        outcome
    }
}
