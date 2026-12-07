use super::*;
use alloc::vec;
use proptest::prelude::*;

#[test]
fn new_log_is_empty() {
    let mut log = MemLogDevice::new();
    assert_eq!(log.len().unwrap(), 0);
    assert!(log.is_empty().unwrap());
}

#[test]
fn append_then_read_back() {
    let mut log = MemLogDevice::new();
    log.append(b"RELVAR02").unwrap();
    log.append(b"abc").unwrap();
    let mut buf = [0u8; 5];
    log.read_at(6, &mut buf).unwrap();
    assert_eq!(&buf, b"02abc");
    assert_eq!(log.len().unwrap(), 11);
}

#[test]
fn read_past_end_is_an_error_not_zero_fill() {
    let mut log = MemLogDevice::new();
    log.append(b"abc").unwrap();
    let mut buf = [0u8; 2];
    assert_eq!(
        log.read_at(2, &mut buf),
        Err(MemLogError::OutOfBounds {
            offset: 2,
            len: 2,
            log_len: 3
        })
    );
}

#[test]
fn read_at_huge_offset_does_not_overflow() {
    let mut log = MemLogDevice::new();
    let mut buf = [0u8; 1];
    assert!(log.read_at(u64::MAX, &mut buf).is_err());
}

#[test]
fn empty_read_at_end_succeeds() {
    let mut log = MemLogDevice::new();
    log.append(b"abc").unwrap();
    log.read_at(3, &mut []).unwrap();
}

#[test]
fn truncate_cuts_and_never_grows() {
    let mut log = MemLogDevice::new();
    log.append(b"abcdef").unwrap();
    log.truncate(10).unwrap();
    assert_eq!(log.len().unwrap(), 6);
    log.truncate(2).unwrap();
    assert_eq!(log.as_bytes(), b"ab");
    log.append(b"Z").unwrap();
    assert_eq!(log.as_bytes(), b"abZ");
}

#[test]
fn sync_keeps_contents() {
    let mut log = MemLogDevice::new();
    log.append(b"abc").unwrap();
    log.sync().unwrap();
    assert_eq!(log.as_bytes(), b"abc");
}

#[derive(Debug, Clone)]
enum Op {
    Append(Vec<u8>),
    Truncate(u64),
    Read(u64, usize),
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        proptest::collection::vec(any::<u8>(), 0..16).prop_map(Op::Append),
        (0u64..64).prop_map(Op::Truncate),
        ((0u64..64), (0usize..16)).prop_map(|(o, l)| Op::Read(o, l)),
    ]
}

proptest! {
    /// `MemLogDevice` refines the contract's model: a `Vec<u8>` that grows by
    /// append, shrinks by truncate, and reads only inside its bounds.
    #[test]
    fn refines_vec_model(ops in proptest::collection::vec(op(), 0..40)) {
        let mut log = MemLogDevice::new();
        let mut model: Vec<u8> = Vec::new();
        for op in ops {
            match op {
                Op::Append(data) => {
                    log.append(&data).unwrap();
                    model.extend_from_slice(&data);
                }
                Op::Truncate(len) => {
                    log.truncate(len).unwrap();
                    model.truncate(len as usize);
                }
                Op::Read(offset, len) => {
                    let mut buf = vec![0u8; len];
                    let got = log.read_at(offset, &mut buf);
                    let start = offset as usize;
                    match model.get(start..start + len) {
                        Some(expected) => {
                            prop_assert!(got.is_ok());
                            prop_assert_eq!(&buf[..], expected);
                        }
                        None => prop_assert!(got.is_err()),
                    }
                }
            }
            prop_assert_eq!(log.len().unwrap(), model.len() as u64);
        }
    }
}
