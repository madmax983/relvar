//! Heap pages and their page journals at the engine level (ADR 0008,
//! issue #1266). Torn writes during real crashes are exercised by DST
//! (`tests/dst.rs`, the torn-page profiles); these pin the engine's wiring.

use super::common::*;
use crate::persistent_engine::*;
use crate::provider::{DeviceProvider, MemProvider, heap_journal_device};
use relvar_core::tuple;
use relvar_storage_core::device::BlockDevice;
use relvar_storage_core::page::{PAGE_SIZE, page_image_is_intact};
use relvar_storage_core::page_journal::live_entries;

fn engine_on(provider: &MemProvider) -> PersistentEngine<MemProvider> {
    PersistentEngine::open_on(provider.clone()).unwrap()
}

#[test]
fn every_heap_has_a_page_journal_for_its_lifetime() {
    let provider = MemProvider::new();
    let mut engine = engine_on(&provider);
    engine.create_relation("TEST", test_rel_type()).unwrap();
    assert!(provider.device_exists(&heap_journal_device("TEST.heap")));

    engine.drop_relation("TEST").unwrap();
    assert!(!provider.device_exists("TEST.heap"));
    assert!(!provider.device_exists(&heap_journal_device("TEST.heap")));
}

#[test]
fn checkpointed_heap_pages_are_checksummed_and_the_journal_is_sealed() {
    let mut provider = MemProvider::new();
    let mut engine = engine_on(&provider);
    engine.create_relation("TEST", test_rel_type()).unwrap();
    for id in 0..50i64 {
        engine
            .insert_tuple("TEST", tuple! { id: id, name: format!("n{id}") })
            .unwrap();
    }
    engine.checkpoint().unwrap();
    drop(engine);

    let mut heap = provider.open_device("TEST.heap").unwrap();
    let mut page = [0u8; PAGE_SIZE];
    for page_id in 0..heap.page_count() {
        heap.read_page(page_id, &mut page).unwrap();
        assert!(page_image_is_intact(&page), "page {page_id}");
    }
    // The checkpoint flushed the heap, so no before-image is still live.
    let mut journal = provider
        .open_device(&heap_journal_device("TEST.heap"))
        .unwrap();
    assert_eq!(live_entries(&mut journal).unwrap(), 0);
}

/// Corruption that no crash explains (a bad medium) is reported, never
/// read as wrong data and never "repaired" to an older image.
#[test]
fn a_corrupt_heap_page_fails_loudly() {
    let mut provider = MemProvider::new();
    let mut engine = engine_on(&provider);
    engine.create_relation("TEST", test_rel_type()).unwrap();
    engine
        .insert_tuple("TEST", tuple! { id: 1i64, name: "Alice" })
        .unwrap();
    engine
        .insert_tuple("TEST", tuple! { id: 2i64, name: "Bob" })
        .unwrap();
    engine.checkpoint().unwrap();
    drop(engine);

    let mut heap = provider.open_device("TEST.heap").unwrap();
    let mut page = [0u8; PAGE_SIZE];
    heap.read_page(0, &mut page).unwrap();
    page[PAGE_SIZE - 1] ^= 0x40;
    heap.write_page(0, &page).unwrap();

    let engine = engine_on(&provider);
    let error = engine.load_relation("TEST").unwrap_err();
    assert!(error.to_string().contains("checksum"), "{error}");
}
