use super::*;
use crate::device::MemBlockDevice;
use proptest::prelude::*;

const LIMIT: u64 = 1 << 20;

fn read(device: &mut MemBlockDevice) -> Option<Vec<u8>> {
    read_blob(device, LIMIT).unwrap()
}

fn page(device: &mut MemBlockDevice, page_id: PageId) -> [u8; PAGE_SIZE] {
    let mut buf = [0u8; PAGE_SIZE];
    device.read_page(page_id, &mut buf).unwrap();
    buf
}

#[test]
fn blank_device_has_no_blob() {
    assert_eq!(read(&mut MemBlockDevice::new()), None);
}

#[test]
fn saved_blob_reads_back() {
    let mut device = MemBlockDevice::new();
    write_blob(&mut device, b"{\"relations\":{}}").unwrap();
    assert_eq!(
        read(&mut device).as_deref(),
        Some(&b"{\"relations\":{}}"[..])
    );
}

#[test]
fn empty_blob_reads_back_as_empty() {
    let mut device = MemBlockDevice::new();
    write_blob(&mut device, b"").unwrap();
    assert_eq!(read(&mut device), Some(Vec::new()));
}

#[test]
fn multi_page_blob_reads_back() {
    let mut device = MemBlockDevice::new();
    let blob: Vec<u8> = (0..3 * PAGE_SIZE + 17).map(|i| i as u8).collect();
    write_blob(&mut device, &blob).unwrap();
    assert_eq!(read(&mut device), Some(blob));
}

#[test]
fn later_save_wins_and_alternates_superblocks() {
    let mut device = MemBlockDevice::new();
    write_blob(&mut device, b"one").unwrap();
    write_blob(&mut device, b"two").unwrap();
    write_blob(&mut device, b"three").unwrap();
    assert_eq!(read(&mut device).as_deref(), Some(&b"three"[..]));
    let first = Superblock::decode(&page(&mut device, 0)).unwrap();
    let second = Superblock::decode(&page(&mut device, 1)).unwrap();
    assert_ne!(first.generation, second.generation);
}

#[test]
fn new_extent_never_overlaps_the_live_one() {
    let mut device = MemBlockDevice::new();
    let big = vec![1u8; 2 * PAGE_SIZE];
    write_blob(&mut device, &big).unwrap();
    let (_, live) = live_superblock(&mut device).unwrap().unwrap();
    write_blob(&mut device, &big).unwrap();
    let (_, next) = live_superblock(&mut device).unwrap().unwrap();
    let live_pages = live.start..live.start + live.pages();
    let next_pages = next.start..next.start + next.pages();
    assert!(live_pages.end <= next_pages.start || next_pages.end <= live_pages.start);
}

#[test]
fn torn_newest_superblock_falls_back_to_the_previous_blob() {
    let mut device = MemBlockDevice::new();
    write_blob(&mut device, b"old").unwrap();
    write_blob(&mut device, b"new").unwrap();
    let (slot, _) = live_superblock(&mut device).unwrap().unwrap();
    let mut torn = page(&mut device, SUPERBLOCKS[slot]);
    torn[20] ^= 0xFF;
    device.write_page(SUPERBLOCKS[slot], &torn).unwrap();
    assert_eq!(read(&mut device).as_deref(), Some(&b"old"[..]));
}

#[test]
fn torn_first_save_superblock_holds_no_blob() {
    let mut device = MemBlockDevice::new();
    let mut torn = Superblock {
        generation: 1,
        start: 2,
        len: 0,
        crc: 0,
    }
    .encode();
    torn[9] ^= 0xFF;
    device.write_page(0, &torn).unwrap();
    assert_eq!(read(&mut device), None);
}

#[test]
fn data_without_a_valid_superblock_is_corruption() {
    let mut device = MemBlockDevice::new();
    write_blob(&mut device, b"blob").unwrap();
    device.write_page(0, &[0xEE; PAGE_SIZE]).unwrap();
    device.write_page(1, &[0xEE; PAGE_SIZE]).unwrap();
    assert!(matches!(
        read_blob(&mut device, LIMIT),
        Err(BlobError::Corrupted(_))
    ));
}

#[test]
fn damaged_blob_is_corruption() {
    let mut device = MemBlockDevice::new();
    write_blob(&mut device, b"blob").unwrap();
    let (_, live) = live_superblock(&mut device).unwrap().unwrap();
    let mut data = page(&mut device, live.start);
    data[0] ^= 0xFF;
    device.write_page(live.start, &data).unwrap();
    assert!(matches!(
        read_blob(&mut device, LIMIT),
        Err(BlobError::Corrupted(_))
    ));
}

#[test]
fn blob_over_the_limit_is_too_large() {
    let mut device = MemBlockDevice::new();
    write_blob(&mut device, &[0u8; 100]).unwrap();
    assert!(matches!(
        read_blob(&mut device, 99),
        Err(BlobError::TooLarge {
            found: 100,
            limit: 99
        })
    ));
}

/// A device that records every write and sync, to replay a crash.
#[derive(Default)]
struct Recorder {
    inner: MemBlockDevice,
    /// Writes, grouped by the sync that ended them; the last group has not
    /// been synced.
    epochs: Vec<Vec<(PageId, [u8; PAGE_SIZE])>>,
}

impl BlockDevice for Recorder {
    type Error = core::convert::Infallible;
    fn read_page(&mut self, page_id: PageId, buf: &mut [u8; PAGE_SIZE]) -> Result<(), Self::Error> {
        self.inner.read_page(page_id, buf)
    }
    fn write_page(&mut self, page_id: PageId, buf: &[u8; PAGE_SIZE]) -> Result<(), Self::Error> {
        if self.epochs.is_empty() {
            self.epochs.push(Vec::new());
        }
        self.epochs.last_mut().unwrap().push((page_id, *buf));
        self.inner.write_page(page_id, buf)
    }
    fn flush(&mut self) -> Result<(), Self::Error> {
        self.epochs.push(Vec::new());
        self.inner.flush()
    }
    fn page_count(&self) -> PageId {
        self.inner.page_count()
    }
}

proptest! {
    /// A crash during a save leaves the old blob or the new one. Writes
    /// before a completed sync are durable; of the writes after the last
    /// one, any subset lands and one may be torn.
    #[test]
    fn crash_mid_save_leaves_old_or_new(
        old_len in 0usize..(3 * PAGE_SIZE),
        new_len in 0usize..(3 * PAGE_SIZE),
        synced in 0usize..4,
        landed in proptest::collection::vec(any::<bool>(), 4),
        tear in proptest::option::of(0usize..4),
    ) {
        let old: Vec<u8> = (0..old_len).map(|i| (i % 251) as u8).collect();
        let new: Vec<u8> = (0..new_len).map(|i| (i % 241) as u8 ^ 0x5A).collect();
        let mut before = MemBlockDevice::new();
        write_blob(&mut before, &old).unwrap();
        let mut recorder = Recorder { inner: before.clone(), epochs: Vec::new() };
        write_blob(&mut recorder, &new).unwrap();

        let mut crashed = before;
        let synced = synced.min(recorder.epochs.len() - 1);
        for (page_id, data) in recorder.epochs[..synced].iter().flatten() {
            crashed.write_page(*page_id, data).unwrap();
        }
        for (n, (page_id, data)) in recorder.epochs[synced].iter().enumerate() {
            if tear == Some(n) {
                let mut torn = page(&mut crashed, *page_id);
                torn[..PAGE_SIZE / 2].copy_from_slice(&data[..PAGE_SIZE / 2]);
                crashed.write_page(*page_id, &torn).unwrap();
            } else if landed.get(n).copied().unwrap_or(true) {
                crashed.write_page(*page_id, data).unwrap();
            }
        }
        let found = read(&mut crashed).unwrap();
        prop_assert!(found == old || found == new);
    }

    /// The same from a blank device: the first save leaves no blob or the
    /// new one.
    #[test]
    fn crash_mid_first_save_leaves_nothing_or_new(
        new_len in 0usize..(3 * PAGE_SIZE),
        synced in 0usize..4,
        landed in proptest::collection::vec(any::<bool>(), 4),
        tear in proptest::option::of(0usize..4),
    ) {
        let new: Vec<u8> = (0..new_len).map(|i| (i % 241) as u8).collect();
        let mut recorder = Recorder::default();
        write_blob(&mut recorder, &new).unwrap();

        let mut crashed = MemBlockDevice::new();
        let synced = synced.min(recorder.epochs.len() - 1);
        for (page_id, data) in recorder.epochs[..synced].iter().flatten() {
            crashed.write_page(*page_id, data).unwrap();
        }
        for (n, (page_id, data)) in recorder.epochs[synced].iter().enumerate() {
            if tear == Some(n) {
                let mut torn = page(&mut crashed, *page_id);
                torn[..PAGE_SIZE / 2].copy_from_slice(&data[..PAGE_SIZE / 2]);
                crashed.write_page(*page_id, &torn).unwrap();
            } else if landed.get(n).copied().unwrap_or(true) {
                crashed.write_page(*page_id, data).unwrap();
            }
        }
        let found = read(&mut crashed);
        prop_assert!(found.is_none() || found == Some(Vec::new()) || found == Some(new));
    }
}
