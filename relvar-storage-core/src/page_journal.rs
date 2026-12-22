//! Torn-write protection for pages rewritten in place (ADR 0008).
//!
//! A heap page is rewritten in place. If power fails while the device is
//! writing it, the page can tear: some sectors hold the new image, the rest
//! the old one, and the committed tuples it held are gone (issue #1266).
//! The page's checksum ([`page_image_is_intact`]) detects that; this module
//! repairs it.
//!
//! [`JournaledDevice`] wraps the device a heap lives on (`inner`) with a
//! second device, the journal. Before a page is overwritten for the first
//! time since `inner`'s last successful flush, the page's current image
//! (its *before-image*, which is exactly what the medium holds) goes to
//! the journal, and the journal is flushed. Only then does the new image go
//! to `inner`. When the device is opened again after a crash, every page
//! that fails its checksum is put back to its before-image.
//!
//! # Why the before-image is the right one
//!
//! An *epoch* runs from one successful flush of `inner` to the next. Only a
//! write since the last successful flush can tear a page, and the first such
//! write to a page was preceded by a durable journal entry, tagged with the
//! current epoch, holding the page as of that flush. Epochs only grow, so the
//! entry with the highest epoch for a torn page is that one. The engine
//! flushes every heap before it truncates the WAL, so a before-image holds
//! every version older than the log. What it lacks is redone from the WAL, which holds every change since
//! that flush, and versions of transactions that never committed are undone
//! (ADR 0011).
//!
//! The proof is `verify/verus/page_journal.rs`.
//!
//! # Batching
//!
//! Journaling one page at a time would cost a journal flush per page.
//! Writes therefore stay in memory (`dirty`) until [`flush`](BlockDevice::flush),
//! or until more than the spill threshold of pages are dirty. Then every
//! dirty page not journaled yet this epoch is journaled in one batch with
//! one journal flush, and the pages go to `inner`. The engine flushes heaps
//! only at a checkpoint (ADR 0011), so a commit costs neither flush.
//! A caller that must make something durable before pages reach `inner`
//! (the engine's WAL) watches [`dirty_pages`](JournaledDevice::dirty_pages)
//! and calls [`write_back`](JournaledDevice::write_back) itself before the
//! threshold is hit.
//!
//! # A failed flush
//!
//! After a failed `fsync` an OS may drop the dirty data and still show it to
//! readers, so a later flush that succeeds proves nothing about pages
//! written before the failure (issue #1274). The pages a flush writes
//! therefore stay in memory until it succeeds, and the next flush writes
//! them again. Pages written back earlier in the epoch are no longer in
//! memory: if a flush fails after a write-back, the device refuses every
//! operation with [`JournalError::LostWrites`] until it is opened again.
//!
//! # Journal layout
//!
//! ```text
//! page 0          : seal  [magic "RELVPJS1"][sealed epoch u64][crc32 u32][zeros…]
//! page 1 + 2k     : entry [magic "RELVPJ01"][epoch u64][page_id u64][crc32 u32][zeros…]
//! page 1 + 2k + 1 : the entry's before-image, as `inner` held it
//! ```
//!
//! An entry's CRC covers its header and its image, so a torn entry is
//! ignored. That is safe: a batch writes no page to `inner` until all its
//! entries are durable, so a torn entry's page cannot be torn.
//!
//! When an epoch ends, the seal is overwritten with that epoch (without a
//! flush of its own: the next batch's journal flush makes it durable), and
//! the next epoch's entries reuse the slots from the start. Entries at or
//! below the seal are stale and never used. The journal file keeps its size,
//! so a commit changes no file metadata; only after an epoch that
//! journaled more than [`SHRINK_ENTRIES`] pages is it truncated back.
//!
//! # What it does not repair
//!
//! A page that fails its checksum while no live journal entry names it was
//! corrupted by something other than a crash (the medium, another writer).
//! It is left alone, and reading it fails with
//! [`PageError::ChecksumMismatch`](crate::page::PageError::ChecksumMismatch):
//! a loud error, never wrong data. A crash that loses a seal write leaves
//! the last epoch's entries live; they hold images older than the pages,
//! but are only ever used for a page that fails its checksum.

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;

use crate::crc::Crc32;
use crate::device::BlockDevice;
use crate::page::{PAGE_SIZE, PageId, page_image_is_intact};

/// Magic at the start of every journal entry header.
pub const ENTRY_MAGIC: [u8; 8] = *b"RELVPJ01";

/// Magic at the start of the journal's seal page.
pub const SEAL_MAGIC: [u8; 8] = *b"RELVPJS1";

/// Dirty pages a [`JournaledDevice`] keeps in memory before it journals and
/// writes them without waiting for a flush (4 MiB of pages).
pub const DEFAULT_SPILL_THRESHOLD: usize = 1024;

/// An epoch that journaled more entries than this truncates the journal
/// when it ends (8 MiB of journal), so one huge transaction does not leave a
/// huge journal behind.
pub const SHRINK_ENTRIES: u64 = 1024;

/// The seal's page.
const SEAL_PAGE: PageId = 0;

/// Bytes of an entry header the CRC covers: magic, epoch, page id.
const ENTRY_CRC_SPAN: usize = 24;

/// Bytes of the seal the CRC covers: magic, epoch.
const SEAL_CRC_SPAN: usize = 16;

/// An error of a [`JournaledDevice`]: which of its two devices failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JournalError<D, J> {
    /// The device the pages live on failed.
    Inner(D),
    /// The journal device failed.
    Journal(J),
    /// An earlier flush failed after pages had already been written back, so
    /// the device may have lost them. Only opening the device again helps.
    LostWrites,
}

impl<D: core::fmt::Debug, J: core::fmt::Debug> core::fmt::Display for JournalError<D, J> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Inner(error) => write!(f, "page device error: {error:?}"),
            Self::Journal(error) => write!(f, "page journal error: {error:?}"),
            Self::LostWrites => f.write_str(
                "an earlier flush failed and may have lost written pages; reopen the database",
            ),
        }
    }
}

type Image = Box<[u8; PAGE_SIZE]>;

fn zero_image() -> Image {
    Box::new([0u8; PAGE_SIZE])
}

fn read_u32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

fn read_u64(bytes: &[u8], at: usize) -> u64 {
    let mut word = [0u8; 8];
    word.copy_from_slice(&bytes[at..at + 8]);
    u64::from_le_bytes(word)
}

/// The journal pages of entry slot `k`: its header and its image.
const fn entry_pages(k: u64) -> (PageId, PageId) {
    (1 + 2 * k, 2 + 2 * k)
}

/// Encodes entry `(epoch, page_id, image)` as its header page.
fn entry_header(epoch: u64, page_id: PageId, image: &[u8; PAGE_SIZE]) -> [u8; PAGE_SIZE] {
    let mut header = [0u8; PAGE_SIZE];
    header[..8].copy_from_slice(&ENTRY_MAGIC);
    header[8..16].copy_from_slice(&epoch.to_le_bytes());
    header[16..24].copy_from_slice(&page_id.to_le_bytes());
    let crc = Crc32::new()
        .update(&header[..ENTRY_CRC_SPAN])
        .update(image)
        .finish();
    header[ENTRY_CRC_SPAN..ENTRY_CRC_SPAN + 4].copy_from_slice(&crc.to_le_bytes());
    header
}

/// Decodes a header page and its image page: `(epoch, page_id)` if the
/// entry is whole.
fn decode_entry(header: &[u8; PAGE_SIZE], image: &[u8; PAGE_SIZE]) -> Option<(u64, PageId)> {
    if header[..8] != ENTRY_MAGIC {
        return None;
    }
    let crc = Crc32::new()
        .update(&header[..ENTRY_CRC_SPAN])
        .update(image)
        .finish();
    (crc == read_u32(header, ENTRY_CRC_SPAN)).then(|| (read_u64(header, 8), read_u64(header, 16)))
}

/// Encodes the seal: every entry at or below `epoch` is stale.
fn seal_page(epoch: u64) -> [u8; PAGE_SIZE] {
    let mut seal = [0u8; PAGE_SIZE];
    seal[..8].copy_from_slice(&SEAL_MAGIC);
    seal[8..16].copy_from_slice(&epoch.to_le_bytes());
    let crc = Crc32::new().update(&seal[..SEAL_CRC_SPAN]).finish();
    seal[SEAL_CRC_SPAN..SEAL_CRC_SPAN + 4].copy_from_slice(&crc.to_le_bytes());
    seal
}

/// Decodes the seal: its epoch, or 0 (nothing sealed) if it is missing or
/// torn.
fn decode_seal(seal: &[u8; PAGE_SIZE]) -> u64 {
    let crc = Crc32::new().update(&seal[..SEAL_CRC_SPAN]).finish();
    if seal[..8] == SEAL_MAGIC && crc == read_u32(seal, SEAL_CRC_SPAN) {
        read_u64(seal, 8)
    } else {
        0
    }
}

/// What a journal holds: the newest live entry for each page, and the
/// highest epoch anywhere in it (seal included).
struct JournalContents {
    newest: BTreeMap<PageId, (u64, Image)>,
    max_epoch: u64,
}

/// Reads a journal: the newest live (above the seal) whole entry for each
/// page.
fn read_journal<J: BlockDevice>(journal: &mut J) -> Result<JournalContents, J::Error> {
    let mut page = [0u8; PAGE_SIZE];
    journal.read_page(SEAL_PAGE, &mut page)?;
    let sealed = decode_seal(&page);
    let mut newest: BTreeMap<PageId, (u64, Image)> = BTreeMap::new();
    let mut max_epoch = sealed;
    let mut image = zero_image();
    let slots = journal.page_count().saturating_sub(1) / 2;
    for slot in 0..slots {
        let (header_page, image_page) = entry_pages(slot);
        journal.read_page(header_page, &mut page)?;
        if page[..8] != ENTRY_MAGIC {
            continue;
        }
        journal.read_page(image_page, &mut image)?;
        let Some((epoch, page_id)) = decode_entry(&page, &image) else {
            continue;
        };
        max_epoch = max_epoch.max(epoch);
        if epoch <= sealed {
            continue;
        }
        if newest
            .get(&page_id)
            .is_none_or(|(known, _)| epoch >= *known)
        {
            newest.insert(
                page_id,
                (epoch, core::mem::replace(&mut image, zero_image())),
            );
        }
    }
    Ok(JournalContents { newest, max_epoch })
}

/// The live entries of a journal: those a reopen would use to repair a
/// page. For tools and tests; after a successful flush there are none.
///
/// # Errors
///
/// Returns the journal device's error if a read fails.
pub fn live_entries<J: BlockDevice>(journal: &mut J) -> Result<usize, J::Error> {
    Ok(read_journal(journal)?.newest.len())
}

/// A [`BlockDevice`] whose pages survive a power failure in the middle of a
/// write: a torn page is put back to its last flushed image when the device
/// is opened again. See the [module docs](self).
///
/// # Examples
///
/// ```
/// use relvar_storage_core::device::{BlockDevice, MemBlockDevice};
/// use relvar_storage_core::page::{frame_page_image, PAGE_SIZE};
/// use relvar_storage_core::page_journal::JournaledDevice;
///
/// let mut device = JournaledDevice::open(MemBlockDevice::new(), MemBlockDevice::new()).unwrap();
/// device.write_page(0, &frame_page_image(b"tuples").unwrap()).unwrap();
/// device.flush().unwrap();
///
/// let mut page = [0u8; PAGE_SIZE];
/// device.read_page(0, &mut page).unwrap();
/// assert_eq!(&page[8..14], b"tuples");
/// ```
#[derive(Debug)]
pub struct JournaledDevice<D, J> {
    inner: D,
    journal: J,
    /// Writes not handed to `inner` yet.
    dirty: BTreeMap<PageId, Image>,
    /// Pages whose before-image is durable in the journal this epoch.
    journaled: BTreeSet<PageId>,
    /// The current epoch: entries written now carry it.
    epoch: u64,
    /// The slot the next entry goes to.
    next_entry: u64,
    spill_threshold: usize,
    repaired: usize,
    /// Whether `inner` holds changes made since its last successful flush
    /// that `dirty` does not (pages written back, a truncation).
    unflushed: bool,
    /// Whether a flush failed while `unflushed` was set.
    lost_writes: bool,
}

impl<D: BlockDevice, J: BlockDevice> JournaledDevice<D, J> {
    /// Opens a journaled device and repairs it: every page of `inner` that
    /// fails its checksum and has a live journal entry is put back to the
    /// entry's image (the newest one), and `inner` is flushed.
    ///
    /// A page with a live entry that looks whole is written again too: after
    /// a failed flush the OS may show an image the medium does not hold, and
    /// the entry is about to be sealed.
    ///
    /// A page that fails its checksum with no live entry is left alone:
    /// reading it fails loudly in the heap. With pages written only through
    /// this device, that takes corruption from outside, not a crash.
    ///
    /// # Errors
    ///
    /// Returns the device's error if a read, the repair writes or the flush
    /// fail. Nothing is lost: the journal is untouched, so opening again
    /// repairs again.
    pub fn open(inner: D, journal: J) -> Result<Self, JournalError<D::Error, J::Error>> {
        Self::open_with_spill_threshold(inner, journal, DEFAULT_SPILL_THRESHOLD)
    }

    /// [`open`](Self::open) with at most `spill_threshold` dirty pages kept in
    /// memory (at least one).
    ///
    /// # Errors
    ///
    /// As [`open`](Self::open).
    pub fn open_with_spill_threshold(
        mut inner: D,
        mut journal: J,
        spill_threshold: usize,
    ) -> Result<Self, JournalError<D::Error, J::Error>> {
        let contents = read_journal(&mut journal).map_err(JournalError::Journal)?;

        let mut repaired = 0;
        let mut current = [0u8; PAGE_SIZE];
        for (page_id, (_, image)) in &contents.newest {
            inner
                .read_page(*page_id, &mut current)
                .map_err(JournalError::Inner)?;
            let whole = page_image_is_intact(&current);
            inner
                .write_page(*page_id, if whole { &current } else { image })
                .map_err(JournalError::Inner)?;
            repaired += usize::from(!whole);
        }
        if !contents.newest.is_empty() {
            inner.flush().map_err(JournalError::Inner)?;
        }

        let mut device = Self {
            inner,
            journal,
            dirty: BTreeMap::new(),
            journaled: BTreeSet::new(),
            epoch: contents.max_epoch,
            next_entry: 0,
            spill_threshold: spill_threshold.max(1),
            repaired,
            unflushed: false,
            lost_writes: false,
        };
        // Those pages are durable now, so every live entry has done its job:
        // seal them all. New entries start above every epoch in the journal.
        if !contents.newest.is_empty() {
            device.seal_epoch();
        }
        device.epoch += 1;
        Ok(device)
    }

    /// Pages the last [`open`](Self::open) put back to their before-image.
    #[must_use]
    pub const fn repaired_pages(&self) -> usize {
        self.repaired
    }

    /// Dirty pages held in memory.
    #[must_use]
    pub fn dirty_pages(&self) -> usize {
        self.dirty.len()
    }

    /// The device the pages live on.
    pub const fn inner(&self) -> &D {
        &self.inner
    }

    /// The journal device.
    pub const fn journal(&self) -> &J {
        &self.journal
    }

    /// Marks every entry up to the current epoch stale, without a flush of
    /// its own (the next batch's journal flush makes it durable), and
    /// starts the next epoch's entries at the first slot.
    ///
    /// Best effort: a page that fails its checksum with no crash to blame
    /// then fails loudly instead of going back to a stale before-image. If
    /// the seal cannot be written or a crash loses it, the stale entries
    /// stay live, and newer epochs' entries still win over them, so a
    /// failure here does not fail the flush whose pages are already durable.
    /// Slots are reused only once the seal is written.
    fn seal_epoch(&mut self) {
        let sealed = self
            .journal
            .write_page(SEAL_PAGE, &seal_page(self.epoch))
            .is_ok();
        if sealed {
            if self.next_entry > SHRINK_ENTRIES {
                // Keep the seal and the first slot.
                let (_, first_image) = entry_pages(0);
                let _ = self.journal.truncate(first_image + 1);
            }
            self.next_entry = 0;
        }
    }

    /// Whether an earlier flush failure may have lost pages, so that every
    /// operation fails until the device is opened again.
    #[must_use]
    pub const fn has_lost_writes(&self) -> bool {
        self.lost_writes
    }

    fn ensure_no_lost_writes(&self) -> Result<(), JournalError<D::Error, J::Error>> {
        if self.lost_writes {
            Err(JournalError::LostWrites)
        } else {
            Ok(())
        }
    }

    /// Frees the memory dirty pages take without flushing `inner`: journals
    /// every dirty page not journaled yet this epoch (one journal flush),
    /// then hands every dirty page to `inner`.
    ///
    /// # Errors
    ///
    /// Returns the device's error if a journal or page write fails. The pages
    /// not handed over stay dirty.
    pub fn write_back(&mut self) -> Result<(), JournalError<D::Error, J::Error>> {
        self.ensure_no_lost_writes()?;
        if self.dirty.is_empty() {
            return Ok(());
        }
        self.journal_dirty_pages()?;
        self.unflushed = true;
        while let Some((page_id, image)) = self.dirty.pop_first() {
            if let Err(error) = self.inner.write_page(page_id, &image) {
                // Keep it: reads must still see it, and a retry writes it.
                self.dirty.insert(page_id, image);
                return Err(JournalError::Inner(error));
            }
        }
        Ok(())
    }

    fn journal_dirty_pages(&mut self) -> Result<(), JournalError<D::Error, J::Error>> {
        let pending: Vec<PageId> = self
            .dirty
            .keys()
            .copied()
            .filter(|page_id| !self.journaled.contains(page_id))
            .collect();
        if pending.is_empty() {
            return Ok(());
        }
        let mut before = [0u8; PAGE_SIZE];
        for page_id in &pending {
            // Not written to `inner` this epoch, so `inner` shows what the
            // medium holds.
            self.inner
                .read_page(*page_id, &mut before)
                .map_err(JournalError::Inner)?;
            let header = entry_header(self.epoch, *page_id, &before);
            let (header_page, image_page) = entry_pages(self.next_entry);
            self.journal
                .write_page(header_page, &header)
                .map_err(JournalError::Journal)?;
            self.journal
                .write_page(image_page, &before)
                .map_err(JournalError::Journal)?;
            self.next_entry += 1;
        }
        self.journal.flush().map_err(JournalError::Journal)?;
        self.journaled.extend(pending);
        Ok(())
    }
}

impl<D: BlockDevice, J: BlockDevice> BlockDevice for JournaledDevice<D, J> {
    type Error = JournalError<D::Error, J::Error>;

    fn read_page(&mut self, page_id: PageId, buf: &mut [u8; PAGE_SIZE]) -> Result<(), Self::Error> {
        self.ensure_no_lost_writes()?;
        if let Some(image) = self.dirty.get(&page_id) {
            buf.copy_from_slice(&image[..]);
            return Ok(());
        }
        self.inner
            .read_page(page_id, buf)
            .map_err(JournalError::Inner)
    }

    fn write_page(&mut self, page_id: PageId, buf: &[u8; PAGE_SIZE]) -> Result<(), Self::Error> {
        self.ensure_no_lost_writes()?;
        match self.dirty.get_mut(&page_id) {
            Some(image) => image.copy_from_slice(buf),
            None => {
                self.dirty.insert(page_id, Box::new(*buf));
            }
        }
        if self.dirty.len() > self.spill_threshold {
            self.write_back()?;
        }
        Ok(())
    }

    /// Journals the dirty pages, writes them and flushes `inner`. On success
    /// the epoch ends: its entries are sealed and a new epoch starts.
    ///
    /// The pages stay in memory until the flush succeeds: a failed one may
    /// have dropped them, so the next flush must write them again. With
    /// nothing to make durable this does no I/O.
    fn flush(&mut self) -> Result<(), Self::Error> {
        self.ensure_no_lost_writes()?;
        if self.dirty.is_empty() && !self.unflushed {
            return Ok(());
        }
        self.journal_dirty_pages()?;
        for (page_id, image) in &self.dirty {
            self.inner
                .write_page(*page_id, image)
                .map_err(JournalError::Inner)?;
        }
        if let Err(error) = self.inner.flush() {
            self.lost_writes = self.unflushed;
            return Err(JournalError::Inner(error));
        }
        // Every page is durable: no entry is needed any more.
        self.dirty.clear();
        self.unflushed = false;
        if !self.journaled.is_empty() {
            self.journaled.clear();
            self.seal_epoch();
        }
        self.epoch += 1;
        Ok(())
    }

    fn page_count(&self) -> PageId {
        let dirty_end = self
            .dirty
            .last_key_value()
            .map_or(0, |(page_id, _)| page_id + 1);
        self.inner.page_count().max(dirty_end)
    }

    fn truncate(&mut self, page_count: PageId) -> Result<(), Self::Error> {
        self.ensure_no_lost_writes()?;
        self.dirty.retain(|page_id, _| *page_id < page_count);
        self.unflushed = true;
        self.inner.truncate(page_count).map_err(JournalError::Inner)
    }
}

#[cfg(test)]
mod tests;
