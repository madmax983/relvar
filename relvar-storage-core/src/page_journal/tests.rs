//! Tests of [`JournaledDevice`] on a disk that can crash.

use super::*;
use crate::page::frame_page_image;
use alloc::vec;

/// A disk with a medium and unflushed writes, like the DST `SimDisk`: a
/// crash gives each unflushed write a fate chosen by the test.
#[derive(Debug, Default, Clone)]
struct CrashDisk {
    durable: Vec<[u8; PAGE_SIZE]>,
    current: Vec<[u8; PAGE_SIZE]>,
    pending: Vec<Op>,
    fail_flush: bool,
    /// Linux `fsync`: a failed flush drops the dirty data from the medium's
    /// point of view, while reads still see it.
    drop_on_failure: bool,
    flushes: usize,
}

#[derive(Debug, Clone)]
enum Op {
    Write(PageId, Box<[u8; PAGE_SIZE]>),
    Truncate(PageId),
}

/// What a crash does to one unflushed write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fate {
    Keep,
    Lose,
    /// Tear: the sectors whose bit is set in the mask take the new bytes.
    Tear(u8),
}

fn apply(pages: &mut Vec<[u8; PAGE_SIZE]>, op: &Op) {
    match op {
        Op::Write(page_id, data) => {
            let index = *page_id as usize;
            if pages.len() <= index {
                pages.resize(index + 1, [0u8; PAGE_SIZE]);
            }
            pages[index] = **data;
        }
        Op::Truncate(count) => pages.truncate(*count as usize),
    }
}

impl CrashDisk {
    fn crash(&mut self, fates: &mut impl FnMut() -> Fate) {
        for op in core::mem::take(&mut self.pending) {
            match (&op, fates()) {
                (_, Fate::Lose) => {}
                (Op::Write(page_id, data), Fate::Tear(mask)) => {
                    let index = *page_id as usize;
                    let mut torn = self.durable.get(index).copied().unwrap_or([0u8; PAGE_SIZE]);
                    for sector in 0..8 {
                        if mask & (1 << sector) != 0 {
                            let range = sector * 512..(sector + 1) * 512;
                            torn[range.clone()].copy_from_slice(&data[range]);
                        }
                    }
                    apply(&mut self.durable, &Op::Write(*page_id, Box::new(torn)));
                }
                (op, _) => apply(&mut self.durable, op),
            }
        }
        self.current.clone_from(&self.durable);
    }

    fn durable_page(&self, page_id: PageId) -> [u8; PAGE_SIZE] {
        self.durable
            .get(page_id as usize)
            .copied()
            .unwrap_or([0u8; PAGE_SIZE])
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FlushFailed;

impl BlockDevice for CrashDisk {
    type Error = FlushFailed;

    fn read_page(&mut self, page_id: PageId, buf: &mut [u8; PAGE_SIZE]) -> Result<(), FlushFailed> {
        *buf = self
            .current
            .get(page_id as usize)
            .copied()
            .unwrap_or([0u8; PAGE_SIZE]);
        Ok(())
    }

    fn write_page(&mut self, page_id: PageId, buf: &[u8; PAGE_SIZE]) -> Result<(), FlushFailed> {
        let op = Op::Write(page_id, Box::new(*buf));
        apply(&mut self.current, &op);
        self.pending.push(op);
        Ok(())
    }

    fn flush(&mut self) -> Result<(), FlushFailed> {
        if self.fail_flush {
            if self.drop_on_failure {
                self.pending.clear();
            }
            return Err(FlushFailed);
        }
        for op in core::mem::take(&mut self.pending) {
            apply(&mut self.durable, &op);
        }
        self.flushes += 1;
        Ok(())
    }

    fn page_count(&self) -> PageId {
        self.current.len() as PageId
    }

    fn truncate(&mut self, page_count: PageId) -> Result<(), FlushFailed> {
        let op = Op::Truncate(page_count);
        apply(&mut self.current, &op);
        self.pending.push(op);
        Ok(())
    }
}

type Device = JournaledDevice<CrashDisk, CrashDisk>;

fn image(fill: u8) -> [u8; PAGE_SIZE] {
    frame_page_image(&vec![fill; MAX_DATA]).unwrap()
}

const MAX_DATA: usize = crate::page::MAX_PAGE_DATA;

fn open(inner: CrashDisk, journal: CrashDisk) -> Device {
    JournaledDevice::open(inner, journal).unwrap()
}

fn read(device: &mut Device, page_id: PageId) -> [u8; PAGE_SIZE] {
    let mut buf = [0u8; PAGE_SIZE];
    device.read_page(page_id, &mut buf).unwrap();
    buf
}

/// Crashes both disks with `fates` and reopens.
fn crash_and_reopen(device: Device, mut fates: impl FnMut() -> Fate) -> Device {
    let mut inner = device.inner;
    let mut journal = device.journal;
    inner.crash(&mut fates);
    journal.crash(&mut fates);
    open(inner, journal)
}

fn tear_all(mask: u8) -> impl FnMut() -> Fate {
    move || Fate::Tear(mask)
}

#[test]
fn reads_see_writes_before_any_flush() {
    let mut device = open(CrashDisk::default(), CrashDisk::default());
    device.write_page(3, &image(1)).unwrap();
    assert_eq!(read(&mut device, 3), image(1));
    assert_eq!(device.page_count(), 4);
    assert_eq!(device.dirty_pages(), 1);
    // Nothing reached either disk yet.
    assert!(device.inner().pending.is_empty());
    assert!(device.journal().pending.is_empty());
}

#[test]
fn flush_journals_the_before_image_before_writing_in_place() {
    let mut device = open(CrashDisk::default(), CrashDisk::default());
    device.write_page(0, &image(1)).unwrap();
    device.flush().unwrap();
    device.write_page(0, &image(2)).unwrap();
    device.write_back().unwrap();
    // The journal is durable and holds page 0's flushed image...
    let journal = device.journal();
    assert!(journal.pending.is_empty());
    let (header_page, image_page) = entry_pages(0);
    let header = journal.durable_page(header_page);
    let before = journal.durable_page(image_page);
    assert_eq!(decode_entry(&header, &before).map(|(_, p)| p), Some(0));
    assert_eq!(before, image(1));
    // ...while the new image is only pending on the inner disk.
    assert_eq!(device.inner().durable_page(0), image(1));
    assert_eq!(device.inner().pending.len(), 1);
}

#[test]
fn torn_page_is_put_back_to_its_flushed_image() {
    // Issue #1266: a crash mid-write must not lose what the page held.
    let mut device = open(CrashDisk::default(), CrashDisk::default());
    device.write_page(0, &image(1)).unwrap();
    device.flush().unwrap();
    device.write_page(0, &image(2)).unwrap();
    device.write_back().unwrap();

    let mut device = crash_and_reopen(device, tear_all(0b0000_1111));
    assert_eq!(device.repaired_pages(), 1);
    assert_eq!(read(&mut device, 0), image(1));
    // The repair is durable.
    assert_eq!(device.inner().durable_page(0), image(1));
}

#[test]
fn torn_first_write_of_a_page_is_put_back_to_zeros() {
    let mut device = open(CrashDisk::default(), CrashDisk::default());
    device.write_page(0, &image(1)).unwrap();
    device.flush().unwrap();
    device.write_page(1, &image(2)).unwrap();
    device.write_back().unwrap();

    let mut device = crash_and_reopen(device, tear_all(0b0000_0001));
    assert_eq!(device.repaired_pages(), 1);
    assert_eq!(read(&mut device, 1), [0u8; PAGE_SIZE]);
    assert_eq!(read(&mut device, 0), image(1));
}

#[test]
fn whole_newer_page_is_kept() {
    // An intact page newer than its before-image is left for the engine's
    // undo pass.
    let mut device = open(CrashDisk::default(), CrashDisk::default());
    device.write_page(0, &image(1)).unwrap();
    device.flush().unwrap();
    device.write_page(0, &image(2)).unwrap();
    device.write_back().unwrap();

    let mut device = crash_and_reopen(device, || Fate::Keep);
    assert_eq!(device.repaired_pages(), 0);
    assert_eq!(read(&mut device, 0), image(2));
}

#[test]
fn flushed_page_is_never_reverted_by_an_old_entry() {
    let mut device = open(CrashDisk::default(), CrashDisk::default());
    device.write_page(0, &image(1)).unwrap();
    device.flush().unwrap();
    device.write_page(0, &image(2)).unwrap();
    device.flush().unwrap();
    // The journal still holds page 0's entry (image 1), but the page is
    // intact, so reopening leaves image 2.
    let mut device = crash_and_reopen(device, tear_all(0xFF));
    assert_eq!(device.repaired_pages(), 0);
    assert_eq!(read(&mut device, 0), image(2));
}

#[test]
fn corruption_of_a_flushed_page_is_not_reverted() {
    // After a successful flush the journal is sealed, so a page that a
    // bad medium corrupts later fails loudly instead of silently going back
    // to a stale before-image (which would drop the commit that followed).
    let mut device = open(CrashDisk::default(), CrashDisk::default());
    device.write_page(0, &image(1)).unwrap();
    device.flush().unwrap();
    device.write_page(0, &image(2)).unwrap();
    device.flush().unwrap();
    // The seal is pending until the journal's next flush; make it durable
    // as an idle OS would.
    let mut journal = device.journal;
    journal.flush().unwrap();
    let mut inner = device.inner;
    let mut bad = image(2);
    bad[3000] ^= 0x10;
    inner.write_page(0, &bad).unwrap();
    inner.flush().unwrap();

    let mut device = open(inner, journal);
    assert_eq!(device.repaired_pages(), 0);
    assert_eq!(read(&mut device, 0), bad);
}

#[test]
fn reopening_seals_the_journal() {
    let mut device = open(CrashDisk::default(), CrashDisk::default());
    device.write_page(0, &image(1)).unwrap();
    device.flush().unwrap();
    device.write_page(0, &image(2)).unwrap();
    device.write_back().unwrap();
    let device = crash_and_reopen(device, tear_all(0b1000_0001));
    assert_eq!(device.repaired_pages(), 1);
    let mut journal = device.journal().clone();
    journal.flush().unwrap();
    assert_eq!(live_entries(&mut journal).unwrap(), 0);
}

#[test]
fn newest_epoch_wins_when_an_old_entry_survives() {
    // Epoch 1 journals page 0 (image 1 as before-image of image 2); epoch 2
    // journals it again (image 2). A torn write in epoch 2 must restore
    // image 2 even if the truncation that dropped epoch 1's entry is lost.
    let mut device = open(CrashDisk::default(), CrashDisk::default());
    device.write_page(0, &image(1)).unwrap();
    device.flush().unwrap();
    device.write_page(0, &image(2)).unwrap();
    device.write_page(1, &image(9)).unwrap();
    device.flush().unwrap();
    device.write_page(0, &image(3)).unwrap();
    device.write_back().unwrap();
    // Journal now: the seal of epoch 2 and one entry of epoch 3. Pretend
    // the seal was lost and an entry of epoch 1 survived after it.
    let stale_header = entry_header(1, 0, &image(1));
    let mut journal = device.journal.clone();
    // The seal and whole slots: the planted entry lands in the next slot.
    assert_eq!(journal.durable.len() % 2, 1);
    journal.durable[0] = [0u8; PAGE_SIZE];
    journal.durable.push(stale_header);
    journal.durable.push(image(1));
    journal.current.clone_from(&journal.durable);
    let device = JournaledDevice { journal, ..device };

    let mut device = crash_and_reopen(device, tear_all(0b1010_1010));
    assert_eq!(device.repaired_pages(), 1);
    assert_eq!(read(&mut device, 0), image(2));
}

#[test]
fn torn_journal_entry_is_ignored_and_its_page_was_not_written() {
    let mut device = open(CrashDisk::default(), CrashDisk::default());
    device.write_page(0, &image(1)).unwrap();
    device.flush().unwrap();
    device.write_page(0, &image(2)).unwrap();
    // The journal flush fails: the batch stops before the page goes out.
    device.journal.fail_flush = true;
    assert!(matches!(device.flush(), Err(JournalError::Journal(_))));
    assert!(device.inner().pending.is_empty());
    assert_eq!(read(&mut device, 0), image(2), "the write is still visible");

    let mut device = crash_and_reopen(device, tear_all(0b0000_0011));
    assert_eq!(device.repaired_pages(), 0);
    assert_eq!(read(&mut device, 0), image(1));
}

#[test]
fn failed_inner_flush_keeps_the_pages_protected() {
    let mut device = open(CrashDisk::default(), CrashDisk::default());
    device.write_page(0, &image(1)).unwrap();
    device.flush().unwrap();
    device.write_page(0, &image(2)).unwrap();
    device.inner.fail_flush = true;
    assert!(matches!(device.flush(), Err(JournalError::Inner(_))));
    // Still the same epoch: another write to the page is not re-journaled
    // (its before-image stays the flushed one), and a later batch does not
    // truncate the entry away.
    device.inner.fail_flush = false;
    device.write_page(0, &image(3)).unwrap();
    device.write_page(1, &image(4)).unwrap();
    device.write_back().unwrap();

    let mut device = crash_and_reopen(device, tear_all(0b0011_0000));
    assert_eq!(read(&mut device, 0), image(1));
    assert_eq!(read(&mut device, 1), [0u8; PAGE_SIZE]);
}

/// Issue #1274: the flush after a failed one must not report pages the
/// failure dropped as durable.
#[test]
fn a_flush_after_a_failed_one_writes_the_pages_again() {
    let mut device = open(CrashDisk::default(), CrashDisk::default());
    device.inner.drop_on_failure = true;
    device.write_page(0, &image(1)).unwrap();
    device.inner.fail_flush = true;
    assert!(device.flush().is_err());
    device.inner.fail_flush = false;
    assert!(!device.has_lost_writes(), "the page is still in memory");
    device.flush().unwrap();

    let mut device = crash_and_reopen(device, || Fate::Lose);
    assert_eq!(read(&mut device, 0), image(1));
}

#[test]
fn a_failed_flush_after_a_write_back_refuses_every_operation() {
    let mut device = open(CrashDisk::default(), CrashDisk::default());
    device.write_page(0, &image(1)).unwrap();
    device.write_back().unwrap();
    device.inner.fail_flush = true;
    assert!(matches!(device.flush(), Err(JournalError::Inner(_))));
    device.inner.fail_flush = false;

    assert!(device.has_lost_writes());
    let mut page = [0u8; PAGE_SIZE];
    assert_eq!(device.flush(), Err(JournalError::LostWrites));
    assert_eq!(device.write_back(), Err(JournalError::LostWrites));
    assert_eq!(
        device.read_page(0, &mut page),
        Err(JournalError::LostWrites)
    );
    assert_eq!(device.write_page(0, &page), Err(JournalError::LostWrites));
    assert_eq!(device.truncate(0), Err(JournalError::LostWrites));

    // Opening again works, with the page as of the last flush.
    let mut device = crash_and_reopen(device, || Fate::Lose);
    assert_eq!(read(&mut device, 0), [0u8; PAGE_SIZE]);
}

#[test]
fn a_flush_with_nothing_to_write_does_no_io() {
    let mut device = open(CrashDisk::default(), CrashDisk::default());
    device.write_page(0, &image(1)).unwrap();
    device.flush().unwrap();
    let flushes = device.inner().flushes;
    device.flush().unwrap();
    assert_eq!(device.inner().flushes, flushes);
    device.truncate(0).unwrap();
    device.flush().unwrap();
    assert_eq!(
        device.inner().flushes,
        flushes + 1,
        "a truncation is flushed"
    );
}

#[test]
fn spilled_pages_are_protected_before_the_flush() {
    let mut device =
        JournaledDevice::open_with_spill_threshold(CrashDisk::default(), CrashDisk::default(), 2)
            .unwrap();
    for page_id in 0..5 {
        device.write_page(page_id, &image(1)).unwrap();
    }
    device.flush().unwrap();
    for page_id in 0..5 {
        device.write_page(page_id, &image(2)).unwrap();
        assert!(device.dirty_pages() <= 2);
    }
    // Pages went to the inner disk without a flush.
    assert!(!device.inner().pending.is_empty());

    let mut device = crash_and_reopen(device, tear_all(0b0100_0001));
    for page_id in 0..5 {
        let page = read(&mut device, page_id);
        assert!(page_image_is_intact(&page));
        assert!(page == image(1) || page == image(2));
    }
}

#[test]
fn journal_is_sealed_after_each_flush() {
    let mut device = open(CrashDisk::default(), CrashDisk::default());
    for round in 0..50u8 {
        device
            .write_page(u64::from(round % 3), &image(round))
            .unwrap();
        device.write_page(7, &image(round)).unwrap();
        device.flush().unwrap();
        // The seal and two slots, reused every epoch.
        assert!(device.journal().page_count() <= 5, "round {round}");
        let mut journal = device.journal().clone();
        journal.flush().unwrap();
        assert_eq!(live_entries(&mut journal).unwrap(), 0, "round {round}");
    }
}

#[test]
fn a_huge_epoch_shrinks_the_journal_when_it_ends() {
    let mut device = open(CrashDisk::default(), CrashDisk::default());
    let pages = SHRINK_ENTRIES + 1;
    for page_id in 0..pages {
        device.write_page(page_id, &image(1)).unwrap();
    }
    device.flush().unwrap();
    // The seal and the first slot are left.
    assert_eq!(device.journal().page_count(), 3);
    device.write_page(0, &image(2)).unwrap();
    device.flush().unwrap();
    assert_eq!(device.journal().page_count(), 3);
}

#[test]
fn reopening_an_unrepairable_page_leaves_it_for_the_reader() {
    // Corruption with no journal entry is not a crash: the page stays
    // corrupt and the heap reports it.
    let mut inner = CrashDisk::default();
    let mut bad = image(1);
    bad[100] ^= 1;
    inner.write_page(0, &bad).unwrap();
    inner.flush().unwrap();
    let mut device = open(inner, CrashDisk::default());
    assert_eq!(device.repaired_pages(), 0);
    assert!(!page_image_is_intact(&read(&mut device, 0)));
}

#[test]
fn truncate_drops_dirty_pages_past_the_end() {
    let mut device = open(CrashDisk::default(), CrashDisk::default());
    device.write_page(0, &image(1)).unwrap();
    device.write_page(5, &image(2)).unwrap();
    device.truncate(1).unwrap();
    assert_eq!(device.page_count(), 1);
    assert_eq!(read(&mut device, 5), [0u8; PAGE_SIZE]);
}

#[test]
fn error_display_names_the_device() {
    let inner: JournalError<u8, u8> = JournalError::Inner(1);
    let journal: JournalError<u8, u8> = JournalError::Journal(2);
    assert_eq!(alloc::format!("{inner}"), "page device error: 1");
    assert_eq!(alloc::format!("{journal}"), "page journal error: 2");
    let lost: JournalError<u8, u8> = JournalError::LostWrites;
    assert!(alloc::format!("{lost}").contains("reopen"));
}

/// One step of a random history.
#[derive(Debug, Clone)]
enum Step {
    Write { page_id: PageId, fill: u8 },
    Flush,
    FailingFlush,
    Crash { fates: Vec<u8> },
}

fn step() -> impl proptest::strategy::Strategy<Value = Step> {
    use proptest::prelude::*;
    prop_oneof![
        6 => (0u64..6, any::<u8>()).prop_map(|(page_id, fill)| Step::Write { page_id, fill }),
        2 => Just(Step::Flush),
        1 => Just(Step::FailingFlush),
        1 => proptest::collection::vec(any::<u8>(), 64).prop_map(|fates| Step::Crash { fates }),
    ]
}

fn fate_of(byte: u8) -> Fate {
    match byte % 4 {
        0 => Fate::Keep,
        1 => Fate::Lose,
        // Never all-old or all-new: those are Keep and Lose.
        _ => Fate::Tear((byte | 1) & 0x7F),
    }
}

proptest::proptest! {
    /// The theorem of `verify/verus/page_journal.rs`, on the runtime code:
    /// after any crash and reopen, every page is whole and is either its
    /// image at the last successful flush or a whole image written since.
    /// A page not written since that flush is exactly its flushed image.
    #[test]
    fn prop_every_page_recovers_whole(
        steps in proptest::collection::vec(step(), 1..60),
        threshold in 1usize..4,
        drop_on_failure in proptest::bool::ANY,
    ) {
        let mut device = JournaledDevice::open_with_spill_threshold(
            CrashDisk { drop_on_failure, ..CrashDisk::default() },
            CrashDisk { drop_on_failure, ..CrashDisk::default() },
            threshold).unwrap();
        // Per page: the image at the last successful flush, and every image
        // written since.
        let mut flushed: BTreeMap<PageId, [u8; PAGE_SIZE]> = BTreeMap::new();
        let mut since: BTreeMap<PageId, Vec<[u8; PAGE_SIZE]>> = BTreeMap::new();
        for step in steps {
            // Lost writes leave only one way on: reopening.
            let step = if device.has_lost_writes() {
                Step::Crash { fates: vec![1] }
            } else {
                step
            };
            match step {
                Step::Write { page_id, fill } => {
                    let data = image(fill);
                    device.write_page(page_id, &data).unwrap();
                    since.entry(page_id).or_default().push(data);
                }
                Step::Flush => {
                    device.flush().unwrap();
                    for (page_id, images) in core::mem::take(&mut since) {
                        if let Some(last) = images.last() {
                            flushed.insert(page_id, *last);
                        }
                    }
                }
                Step::FailingFlush => {
                    let nothing_to_do = device.dirty.is_empty() && !device.unflushed;
                    device.inner.fail_flush = true;
                    proptest::prop_assert_eq!(device.flush().is_ok(), nothing_to_do);
                    device.inner.fail_flush = false;
                }
                Step::Crash { fates } => {
                    let mut fates = fates.into_iter().cycle().map(fate_of);
                    device = crash_and_reopen(device, || fates.next().unwrap_or(Fate::Keep));
                    for page_id in 0..6 {
                        let page = read(&mut device, page_id);
                        let last = flushed.get(&page_id).copied().unwrap_or([0u8; PAGE_SIZE]);
                        let written = since.get(&page_id).cloned().unwrap_or_default();
                        proptest::prop_assert!(page_image_is_intact(&page), "page {} torn", page_id);
                        proptest::prop_assert!(
                            page == last || written.contains(&page),
                            "page {} holds an image nobody wrote", page_id
                        );
                    }
                    // What survived is the new baseline.
                    flushed.clear();
                    since.clear();
                    for page_id in 0..6 {
                        flushed.insert(page_id, read(&mut device, page_id));
                    }
                }
            }
        }
    }
}
