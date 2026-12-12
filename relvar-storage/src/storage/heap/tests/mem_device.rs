//! Heap file over a non-file [`BlockDevice`]: the in-memory device from the
//! storage core. Proves the heap file is generic over the HAL, not tied to
//! [`FileBlockDevice`].

use super::common::*;
use crate::storage::heap::*;
use relvar_core::tuple;
use relvar_storage_core::device::MemBlockDevice;
use std::collections::HashSet;

#[test]
fn test_heap_on_mem_device_insert_scan_roundtrip() {
    let device = MemBlockDevice::new();
    let mut heap = HeapFile::create_on_device(device, create_test_relation_type());

    let tuples = vec![
        tuple! { id: 1i64, name: "Alice" },
        tuple! { id: 2i64, name: "Bob" },
        tuple! { id: 3i64, name: "Carol" },
    ];
    for tuple in &tuples {
        heap.insert_tuple(tuple).unwrap();
    }

    let scanned = heap.scan().unwrap();
    assert_eq!(scanned.len(), tuples.len());
    for tuple in &tuples {
        assert!(
            scanned.contains(tuple),
            "inserted tuple missing from scan: {tuple:?}"
        );
    }
}

#[test]
fn test_heap_on_mem_device_versioned_roundtrip() {
    let mut vpool = test_version_pool();
    // The MVCC path also works on a non-file device.
    let device = MemBlockDevice::new();
    let mut heap = HeapFile::create_on_device(device, create_test_relation_type());

    let txn_id = test_txn(1);
    heap.insert_tuple_versioned(&tuple! { id: 1i64, name: "Alice" }, txn_id, &mut vpool)
        .unwrap();

    let mut fx = MvccFixture::new();
    let snapshot = fx.begin(txn_id, 1);
    fx.commit(txn_id, 2);
    let visible = fx.scan_visible(&mut heap, &snapshot).unwrap();
    assert_eq!(visible.len(), 1);
}

/// A crash can lose a page's write (or torn-page repair can put a fresh
/// page back to zeros) while a later page of the same heap survives. An
/// empty page must not end the heap: scans, recovery's undo pass and GC
/// all have to reach the pages after it, or a dead version there could
/// come back to life once the committed watermark passes its creator.
#[test]
fn test_empty_page_in_the_middle_does_not_end_the_heap() {
    use relvar_core::types::{RelationType, ScalarType, TupleType};
    let heading = TupleType::new()
        .with_attribute("id", ScalarType::Int)
        .with_attribute("data", ScalarType::Bytes);
    let mut heap = HeapFile::create_on_device(MemBlockDevice::new(), RelationType::new(heading));
    let mut vpool = test_version_pool();
    for id in 0..3i64 {
        // One tuple per page.
        let tuple = tuple! { id: id, data: vec![7u8; 3000] };
        heap.insert_tuple_versioned(&tuple, test_txn(1), &mut vpool)
            .unwrap();
    }
    assert_eq!(heap.device.page_count(), 3);
    heap.device
        .write_page(1, &[0u8; crate::storage::PAGE_SIZE])
        .unwrap();

    assert_eq!(heap.scan().unwrap().len(), 2);
    // Transaction 1 never committed: undo must find both survivors.
    let committed = crate::mvcc::CommittedTxns::new();
    assert_eq!(
        heap.undo_uncommitted_versions(&committed, &mut vpool)
            .unwrap(),
        2
    );
    assert!(heap.scan().unwrap().is_empty());
}
