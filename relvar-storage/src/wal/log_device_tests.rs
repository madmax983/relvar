//! The WAL over a non-file [`LogDevice`]: what bare-metal targets use.
//!
//! The same frames, torn-write handling and recovery as the file-backed WAL,
//! checked over [`MemLogDevice`].

use super::*;
use relvar_storage_core::log_device::{LogDevice, MemLogDevice};

fn begin(id: u64) -> WalRecord {
    WalRecord::Begin {
        txn_id: TransactionId::new(id),
    }
}

fn commit(id: u64) -> WalRecord {
    WalRecord::Commit {
        txn_id: TransactionId::new(id),
    }
}

#[test]
fn create_writes_v2_magic() {
    let wal = WalManager::create_on(MemLogDevice::new()).unwrap();
    assert_eq!(wal.into_log_device().as_bytes(), WAL_MAGIC_V2);
}

#[test]
fn flushed_records_survive_reopen() {
    let mut wal = WalManager::create_on(MemLogDevice::new()).unwrap();
    wal.log(begin(1)).unwrap();
    wal.log(commit(1)).unwrap();
    wal.flush().unwrap();

    let mut reopened = WalManager::open_on(wal.into_log_device()).unwrap();
    let records = reopened.scan().unwrap();
    assert_eq!(records.len(), 2);
    assert_eq!(records[1].1, commit(1));
    assert_eq!(reopened.current_lsn(), Lsn::new(3));
}

#[test]
fn unflushed_records_are_lost_like_a_crash() {
    let mut wal = WalManager::create_on(MemLogDevice::new()).unwrap();
    wal.log(begin(1)).unwrap();
    wal.flush().unwrap();
    wal.log(commit(1)).unwrap();

    let mut reopened = WalManager::open_on(wal.into_log_device()).unwrap();
    assert_eq!(reopened.scan().unwrap().len(), 1);
}

#[test]
fn torn_final_frame_is_truncated_and_appends_follow() {
    let mut wal = WalManager::create_on(MemLogDevice::new()).unwrap();
    wal.log(begin(1)).unwrap();
    wal.flush().unwrap();
    let good_len = wal.into_log_device().as_bytes().len();

    let mut wal = WalManager::create_on(MemLogDevice::new()).unwrap();
    wal.log(begin(1)).unwrap();
    wal.log(commit(1)).unwrap();
    wal.flush().unwrap();
    let mut device = wal.into_log_device();
    let mut bytes = device.as_bytes().to_vec();
    bytes.truncate(bytes.len() - 3); // tear the commit frame
    device.set_bytes(bytes);

    let mut wal = WalManager::open_on(device).unwrap();
    wal.log(commit(1)).unwrap();
    wal.flush().unwrap();
    let mut device = wal.into_log_device();
    assert!(device.len().unwrap() > good_len as u64);

    let mut reopened = WalManager::open_on(device).unwrap();
    let records = reopened.scan().unwrap();
    assert_eq!(records.len(), 2);
    assert_eq!(records[1], (Lsn::new(2), commit(1)));
}

#[test]
fn corrupt_frame_with_valid_frames_after_is_rejected() {
    let mut wal = WalManager::create_on(MemLogDevice::new()).unwrap();
    wal.log(begin(1)).unwrap();
    wal.log(begin(2)).unwrap();
    wal.log(commit(1)).unwrap();
    wal.flush().unwrap();
    let mut device = wal.into_log_device();
    let mut bytes = device.as_bytes().to_vec();
    bytes[8 + 16] ^= 0xFF; // first frame's payload
    device.set_bytes(bytes.clone());

    match WalManager::open_on(device) {
        Err(WalError::Corrupted(..)) => {}
        Err(e) => panic!("expected Corrupted, got {e:?}"),
        Ok(_) => panic!("expected Corrupted, got Ok"),
    }
}

#[test]
fn torn_magic_reinitializes_empty_log() {
    let mut device = MemLogDevice::new();
    device.append(&WAL_MAGIC_V2[..3]).unwrap();
    let wal = WalManager::open_on(device).unwrap();
    assert_eq!(wal.into_log_device().as_bytes(), WAL_MAGIC_V2);
}

#[test]
fn invalid_magic_is_rejected() {
    let mut device = MemLogDevice::new();
    device.append(b"INVALID_").unwrap();
    assert!(matches!(
        WalManager::open_on(device),
        Err(WalError::Corrupted(..))
    ));
}

#[test]
fn recovery_over_memory_log_finds_committed_and_crashed() {
    let mut wal = WalManager::create_on(MemLogDevice::new()).unwrap();
    wal.log(begin(1)).unwrap();
    wal.log(commit(1)).unwrap();
    wal.log(begin(2)).unwrap();
    wal.flush().unwrap();

    let mut reopened = WalManager::open_on(wal.into_log_device()).unwrap();
    let result = recover(&mut reopened).unwrap();
    assert!(result.committed_txns.contains(&TransactionId::new(1)));
    assert!(result.crashed_txns.contains(&TransactionId::new(2)));
}
