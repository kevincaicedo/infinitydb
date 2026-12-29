//! `inf-foundation` — shared vocabulary for InfinityDB (master plan §20).
//!
//! Types, ids, time/randomness injection seams (L7), stable hashing, CRC16
//! slot math, varints, the always-on latency histogram, the frozen tripwire
//! counter names, lifetime identity issuance, the tiered namespace grant
//! directory and its receipts (`grants`), the capped containers cell code
//! grows through (`bounded`), and the cell executor's wake bridge (`wake`).
//! This crate is dependency-free (Loom replaces `issue`'s, `grants`'s and
//! `wake`'s atomics under `--cfg loom` only) and fully safe.
#![forbid(unsafe_code)]
// ADR-0144 D1: a production `match` names every variant of its enum.
#![cfg_attr(
    not(test),
    deny(clippy::wildcard_enum_match_arm, clippy::match_wildcard_for_single_variants)
)]
// One thread writes the node's lines: `inf_runtime::lines`.
#![cfg_attr(not(test), deny(clippy::print_stderr, clippy::print_stdout))]

// The supported targets are 64-bit (io_uring / kqueue hosts). `bound:`
// proofs across the workspace (ADR-0144 D2/D3) rest on it: a sum of a
// `Vec` length (<= isize::MAX) and u32-ranged on-disk lengths fits `usize`.
const _: () = assert!(usize::BITS >= 64, "InfinityDB targets 64-bit hosts");

mod addr;
pub mod bounded;
mod crc;
mod device;
mod dir_fd;
pub mod fault;
mod file_offset;
mod footprint;
pub mod grants;
mod hash;
mod hist;
mod ids;
pub mod issue;
pub mod limits;
mod local;
pub mod rng;
mod tier_mode;
pub mod time;
pub mod tripwire;
pub mod varint;
pub mod wake;

pub use addr::LogicalAddr;
pub use crc::{crc16, hashtag};
pub use device::{DeviceIdentity, IdentityVerdict};
pub use dir_fd::DirFd;
pub use file_offset::{FileOffset, FileOffsetRefused};
pub use footprint::rc_allocation_bytes;
#[cfg(feature = "collision-oracle")]
pub use hash::keys_hashed;
pub use hash::{
    BuildIntHasher, COLLISION_KEY_PREFIX, COLLISION_ORACLE, HashedKey, IntHasher, KeyHash,
    KeyHashId, KeyHasher, hash64, siphash13,
};
pub use hist::LogHistogram;
pub use ids::{CellCount, CellCountError, CellId, KeySlot, SLOT_COUNT};
pub use local::{CachePadded, LocalCounter};
pub use tier_mode::TierIoMode;

#[cfg(test)]
#[path = "../../../tests/build_profile.rs"]
mod build_profile;
