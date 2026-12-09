//! Regression tests: a torn final WAL flush (crash mid-flush) ends the log
//! instead of making the database unopenable, while corruption in the
//! middle of the log is still rejected. The WAL is CRC-checked pages on a
//! block device (ADR 0002): page 0 is the header, pages 1 and 2 are the
//! tail slots, and full pages follow from page 3.

use super::common::*;
use crate::persistent_engine::*;
use relvar_core::storage_engine::StorageEngine;
use relvar_core::tuple;
use relvar_core::values::ScalarValue;
use std::path::Path;
use tempfile::TempDir;

const PAGE: usize = relvar_storage_core::page::PAGE_SIZE;
const HEADER: usize = relvar_storage_core::wal_page::DATA_PAGE_HEADER;

/// Payload length recorded in a WAL data page (low 31 bits of `used`).
fn payload_len(page: &[u8]) -> usize {
    let used = u32::from_le_bytes(page[32..36].try_into().unwrap());
    (used & !(1 << 31)) as usize
}

/// Byte offset of the page the last flush wrote (the highest `seq`).
fn latest_page(wal: &[u8]) -> usize {
    let seq = |page: &[u8]| u64::from_le_bytes(page[20..28].try_into().unwrap());
    let (index, _) = wal
        .chunks(PAGE)
        .enumerate()
        .skip(1)
        .max_by_key(|(_, page)| seq(page))
        .unwrap();
    index * PAGE
}

/// Copies every file of `from` into `to`.
fn copy_dir(from: &Path, to: &Path) {
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_file() {
            std::fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
        }
    }
}

fn names(engine: &PersistentEngine) -> Vec<String> {
    let relation = engine.load_relation("TEST").unwrap();
    let mut names: Vec<String> = relation
        .tuples()
        .filter_map(|t| match t.get("name") {
            Some(ScalarValue::String(name)) => Some(name.clone()),
            _ => None,
        })
        .collect();
    names.sort();
    names
}

/// A database whose WAL ends with Bob's transaction's Commit frame.
fn committed_alice_and_bob() -> TempDir {
    let dir = TempDir::new().unwrap();
    let mut engine = PersistentEngine::open(dir.path()).unwrap();
    engine.create_relation("TEST", test_rel_type()).unwrap();
    engine
        .insert_tuple("TEST", tuple! { id: 1i64, name: "Alice" })
        .unwrap();
    engine
        .insert_tuple("TEST", tuple! { id: 2i64, name: "Bob" })
        .unwrap();
    drop(engine);
    dir
}

/// Opens a copy of `source` whose WAL was replaced by `wal`, and checks that
/// Bob's torn commit is gone and that the log accepts new commits.
fn assert_recovers_without_bob(source: &Path, wal: &[u8], label: &str) {
    let dir = TempDir::new().unwrap();
    copy_dir(source, dir.path());
    std::fs::write(dir.path().join("wal.log"), wal).unwrap();

    let mut engine =
        PersistentEngine::open(dir.path()).unwrap_or_else(|e| panic!("open failed ({label}): {e}"));
    // Bob's last flush is torn: his transaction never committed.
    assert_eq!(names(&engine), vec!["Alice"], "{label}");

    // The torn pages were discarded: appending and reopening works.
    engine
        .insert_tuple("TEST", tuple! { id: 3i64, name: "Carol" })
        .unwrap();
    drop(engine);
    let engine = PersistentEngine::open(dir.path())
        .unwrap_or_else(|e| panic!("reopen failed ({label}): {e}"));
    assert_eq!(names(&engine), vec!["Alice", "Carol"], "{label}");
}

#[test]
fn test_open_tolerates_torn_final_page_at_every_byte() {
    let source = committed_alice_and_bob();
    let wal = std::fs::read(source.path().join("wal.log")).unwrap();
    assert_eq!(wal.len() % PAGE, 0);
    // Bob's commit is a small flush: one tail slot copy.
    let last = latest_page(&wal);
    let covered = HEADER + payload_len(&wal[last..last + PAGE]);

    for byte in 0..covered {
        let mut torn = wal.clone();
        torn[last + byte] ^= 0xFF;
        assert_recovers_without_bob(source.path(), &torn, &format!("byte {byte} flipped"));
    }
}

#[test]
fn test_open_tolerates_wal_cut_inside_final_page() {
    let source = committed_alice_and_bob();
    let wal = std::fs::read(source.path().join("wal.log")).unwrap();
    let last = wal.len() - PAGE;
    assert_eq!(
        latest_page(&wal),
        last,
        "Bob's commit is the file's last page"
    );
    for cut in [last, last + 1, last + PAGE / 2, wal.len() - 1] {
        assert_recovers_without_bob(source.path(), &wal[..cut], &format!("cut at {cut}"));
    }
}

#[test]
fn test_open_tolerates_torn_wal_header() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("wal.log"), b"REL").unwrap();

    let mut engine = PersistentEngine::open(dir.path()).unwrap();
    engine.create_relation("TEST", test_rel_type()).unwrap();
    engine
        .insert_tuple("TEST", tuple! { id: 1i64, name: "Alice" })
        .unwrap();
    drop(engine);
    let engine = PersistentEngine::open(dir.path()).unwrap();
    assert_eq!(names(&engine), vec!["Alice"]);
}

#[test]
fn test_open_rejects_corruption_followed_by_valid_flushes() {
    let dir = TempDir::new().unwrap();
    let mut engine = PersistentEngine::open(dir.path()).unwrap();
    engine.create_relation("TEST", test_rel_type()).unwrap();
    let long_name = "x".repeat(300);
    for id in 0..40i64 {
        engine
            .insert_tuple("TEST", tuple! { id: id, name: long_name.as_str() })
            .unwrap();
    }
    drop(engine);
    let path = dir.path().join("wal.log");
    let mut wal = std::fs::read(&path).unwrap();
    let first_home = relvar_storage_core::wal_page::FIRST_HOME_PAGE as usize;
    assert!(
        wal.len() / PAGE > first_home + 1,
        "expected full pages after the slots"
    );
    // Flip a payload byte of the first full page: later flushes follow it.
    wal[first_home * PAGE + HEADER + 1] ^= 0xFF;
    std::fs::write(&path, &wal).unwrap();

    let result = PersistentEngine::open(dir.path());
    assert!(
        result.is_err(),
        "mid-log corruption must be rejected, not discarded"
    );
    // Nothing was discarded: the file is untouched.
    assert_eq!(std::fs::read(&path).unwrap(), wal);
}
