//! Inserting many versions with one write per page.

use super::common::*;
use crate::mvcc::{MvccError, VersionMetadata, VersionPool};
use crate::storage::heap::*;
use crate::wal::TransactionId;
use proptest::prelude::*;
use relvar_core::tuple;
use relvar_storage_core::device::MemBlockDevice;

type MemHeap = HeapFile<MemBlockDevice>;

fn mem_heap() -> MemHeap {
    HeapFile::create_on_device(MemBlockDevice::new(), create_test_relation_type())
}

fn person(id: i64, name_len: usize) -> Tuple {
    tuple! { id: id, name: "n".repeat(name_len) }
}

/// Every version in the heap, sorted by address.
fn versions(heap: &mut MemHeap, pool: &mut VersionPool) -> Vec<(TupleId, VersionMetadata, Tuple)> {
    let mut all = Vec::new();
    heap.for_each_live_version(pool, &mut |tuple_id, version, tuple| {
        all.push((tuple_id, version, tuple));
    })
    .unwrap();
    all.sort_by_key(|(tuple_id, _, _)| (tuple_id.page_id, tuple_id.slot));
    all
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// A batch inserts exactly its tuples, at the addresses it reports,
    /// next to what the heap held and into holes GC left, and every version
    /// on every page can still be marked deleted.
    #[test]
    fn a_batch_inserts_every_tuple_where_it_says(
        first in prop::collection::vec(0usize..900, 0..60),
        gone in prop::collection::vec(any::<bool>(), 60),
        second in prop::collection::vec(0usize..900, 0..120),
        big_ids: bool,
    ) {
        let mut heap = mem_heap();
        let mut pool = test_version_pool();
        let xid = |id: u64| test_txn(if big_ids { u64::MAX / 2 + id } else { id });
        let first: Vec<Tuple> = first.iter().zip(0..).map(|(len, id)| person(id, *len)).collect();
        for (tuple, gone) in first.iter().zip(&gone) {
            // Versions of transaction 1 never commit: undo frees their slots.
            let creator = if *gone { xid(1) } else { xid(2) };
            heap.insert_tuple_versioned(tuple, creator, &mut pool).unwrap();
        }
        let mut committed = crate::mvcc::CommittedTxns::new();
        committed.insert(xid(2));
        heap.undo_uncommitted_versions(&committed, &mut pool).unwrap();

        let second: Vec<Tuple> =
            second.iter().zip(1000..).map(|(len, id)| person(id, *len)).collect();
        let items: Vec<(&Tuple, TransactionId)> =
            second.iter().zip(0..).map(|(tuple, i)| (tuple, xid(3 + i % 2))).collect();
        let mut inserted = Vec::new();
        heap.insert_tuples_versioned(&items, &mut pool, &mut inserted).unwrap();

        prop_assert_eq!(inserted.len(), items.len());
        let stored = versions(&mut heap, &mut pool);
        let kept = first.iter().zip(&gone).filter(|(_, gone)| !**gone).count();
        prop_assert_eq!(stored.len(), kept + items.len());
        for (tuple_id, (tuple, creator)) in inserted.iter().zip(&items) {
            let found = stored.iter().find(|(at, _, _)| at == tuple_id).unwrap();
            prop_assert_eq!(&found.2, *tuple);
            prop_assert_eq!(found.1.xmin, *creator);
        }
        heap.versions_of(&person(0, 0), &mut pool).unwrap();
        prop_assert!(heap.check_key_index(&mut pool).is_ok());
        for (tuple_id, _, _) in &stored {
            heap.mark_version_deleted(*tuple_id, test_txn(u64::MAX), &mut pool).unwrap();
        }
    }
}

#[test]
fn a_batch_keeps_a_built_index_in_step() {
    let (mut heap, mut pool) = (mem_heap(), test_version_pool());
    heap.versions_of(&person(0, 0), &mut pool).unwrap();
    let tuples: Vec<Tuple> = (0..200).map(|id| person(id, 10)).collect();
    let items: Vec<_> = tuples.iter().map(|tuple| (tuple, test_txn(1))).collect();
    heap.insert_tuples_versioned(&items, &mut pool, &mut Vec::new())
        .unwrap();
    heap.check_key_index(&mut pool).unwrap();
    assert_eq!(heap.versions_of(&tuples[150], &mut pool).unwrap().len(), 1);
}

#[test]
fn a_batch_that_runs_out_of_version_records_reports_what_it_inserted() {
    let mut heap = mem_heap();
    let mut pool = VersionPool::new(10);
    let tuples: Vec<Tuple> = (0..15).map(|id| person(id, 10)).collect();
    let items: Vec<_> = tuples.iter().map(|tuple| (tuple, test_txn(1))).collect();
    let mut inserted = Vec::new();
    let result = heap.insert_tuples_versioned(&items, &mut pool, &mut inserted);
    assert!(matches!(
        result,
        Err(HeapError::Mvcc(MvccError::VersionPoolExhausted { .. }))
    ));
    assert_eq!(inserted.len(), 10);
    assert_eq!(pool.used_versions(), 10);
    assert_eq!(versions(&mut heap, &mut pool).len(), 10);
}

#[test]
fn a_failed_page_write_releases_its_version_records() {
    let (device, faults) = FailAfterDevice::new();
    let mut heap = HeapFile::create_on_device(device, create_test_relation_type());
    let mut pool = test_version_pool();
    let tuples: Vec<Tuple> = (0..10).map(|id| person(id, 10)).collect();
    let items: Vec<_> = tuples.iter().map(|tuple| (tuple, test_txn(1))).collect();
    // The first tuple's page write succeeds, the write for the rest fails.
    faults.skip_then_fail_next(1, 1);
    let mut inserted = Vec::new();
    let result = heap.insert_tuples_versioned(&items, &mut pool, &mut inserted);
    assert!(matches!(result, Err(HeapError::Device(_))));
    assert_eq!(inserted.len(), 1);
    assert_eq!(pool.used_versions(), 1);
}

#[test]
fn filling_fresh_pages_does_not_probe_the_full_ones_again() {
    let mut heap = mem_heap();
    heap.write_page_bytes(5, &[]).unwrap();
    let probe_all = |heap: &mut MemHeap, tuple_len: usize| {
        let mut probed = Vec::new();
        let last = heap.device.page_count();
        heap.find_page_for_insertion(tuple_len, |heap, page_id| {
            probed.push(page_id);
            if page_id < last {
                return Err(HeapError::PageFull);
            }
            heap.write_page_bytes(page_id, &[])
        })
        .unwrap();
        probed
    };
    assert_eq!(probe_all(&mut heap, 100), [0, 1, 2, 3, 4, 5, 6]);
    assert_eq!(probe_all(&mut heap, 100), [6, 7], "only the hint page");
    assert_eq!(probe_all(&mut heap, 200), [7, 8], "a longer tuple neither");
    assert_eq!(
        probe_all(&mut heap, 50),
        [8, 0, 1, 2, 3, 4, 5, 6, 7, 9],
        "a shorter one may fit"
    );
}

#[test]
fn freed_space_is_found_again() {
    let (mut heap, mut pool) = (mem_heap(), test_version_pool());
    let tuples: Vec<Tuple> = (0..200).map(|id| person(id, 100)).collect();
    // The first page belongs to a transaction that never commits.
    let creator = |i: usize| test_txn(if i < 10 { 1 } else { 2 });
    for (i, tuple) in tuples.iter().enumerate() {
        heap.insert_tuple_versioned(tuple, creator(i), &mut pool)
            .unwrap();
    }
    let pages = heap.device.page_count();
    let mut committed = crate::mvcc::CommittedTxns::new();
    committed.insert(test_txn(2));
    heap.undo_uncommitted_versions(&committed, &mut pool)
        .unwrap();
    let again: Vec<_> = tuples[..10].iter().map(|t| (t, test_txn(3))).collect();
    heap.insert_tuples_versioned(&again, &mut pool, &mut Vec::new())
        .unwrap();
    assert_eq!(heap.device.page_count(), pages);
}
