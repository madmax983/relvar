//! # Relvar Storage Core — the storage hardware-abstraction boundary
//!
//! `relvar-storage-core` is the `no_std`+`alloc` foundation of Relvar's v0.7
//! storage HAL (hardware abstraction layer). It owns everything about the
//! **on-disk format** that must be identical on every target — server, laptop,
//! or microcontroller — while knowing nothing about files, sockets, or any
//! other OS service.
//!
//! ## The HAL boundary
//!
//! ```text
//! ┌─────────────────────────────────────────────────────────┐
//! │ relvar-storage        │ host side: File-backed devices, │
//! │                       │ page cache, WAL manager, heap   │
//! │                       │ files, recovery (needs std)     │
//! ├───────────────────────┼─────────────────────────────────┤
//! │ relvar-storage-core   │ ★ THIS CRATE ★                  │
//! │ (no_std + alloc)      │ on-disk formats + HAL traits:   │
//! │                       │                                 │
//! │  page    │ 4 KiB page layout: length + CRC-32 header,   │
//! │          │ zero-padded to PAGE_SIZE                     │
//! │ page_    │ torn-write repair for pages rewritten in     │
//! │ journal  │ place: before-images in a journal device     │
//! │  slotted │ slotted-page layouts (v1 legacy + v2 MVCC    │
//! │          │ length-prefixed), exact current framing      │
//! │  wal     │ LSN / TransactionId types, WalRecord enum    │
//! │          │ (postcard repr frozen), CRC-32 frames        │
//! │ wal_page │ the WAL's CRC-checked pages on a BlockDevice │
//! │  crc     │ IEEE CRC-32 (pure core, const table)         │
//! │  device  │ BlockDevice trait + MemBlockDevice: the     │
//! │          │ single seam between formats and hardware    │
//! └─────────────────────────────────────────────────────────┘
//! ```
//!
//! ## Portability contract
//!
//! * **Byte-compatibility is mandatory.** The structs, the postcard version,
//!   and therefore the bytes on disk are identical with and without the
//!   `std` feature. A WAL or heap file written on a server must decode on
//!   a `thumbv8m` target and vice versa.
//! * **No I/O here.** The only way bytes enter or leave this crate is
//!   through [`device::BlockDevice`] (page-sized reads/writes/flush) or
//!   through pure encode/decode functions over caller-supplied buffers.
//!   A host implements `BlockDevice` over a file; an embedded target
//!   implements it over flash.
//! * **No panics on corrupt input.** Every decode path returns a `Result`;
//!   `.unwrap()`/`.expect()` never appear in non-test code.
//!
//! ## TTM terminology
//!
//! Following the house rules: *relation* (not table), *tuple* (not row),
//! *attribute* (not column), *relvar* (not table variable), *heading*
//! (not schema). Physical identifiers such as [`slotted::TupleId`] are
//! storage-internal and never cross into the logical layer
//! (TTM Proscription 6).

// `#![no_std]` + `alloc` when the `std` feature is off (mirrors relvar-core).
// Test builds keep `std` linked so unit tests can use std conveniences while
// still compiling the `#[cfg(not(feature = "std"))]` no_std code paths.
// (`cargo build --target thumbv8m…` is the true no_std proof; it has no `test` cfg.)
#![cfg_attr(not(any(feature = "std", test)), no_std)]
#![warn(missing_docs)]

extern crate alloc;

// Modules land one per commit; each owns one on-disk format plus its tests.
// (Module docs live in each file's `//!` header: `///` comments here would
// merge with them and break intra-doc link resolution scope.)

pub mod page;

pub mod crc;

pub mod wal;

pub mod slotted;

pub mod device;

pub mod wal_page;

pub mod blob;

pub mod page_journal;
