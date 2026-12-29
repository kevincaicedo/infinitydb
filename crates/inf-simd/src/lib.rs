//! `inf-simd` — vectorized primitives for the data plane (master plan §20):
//! SIMD CRLF scanning, SWAR ASCII-integer parsing (both salvaged from
//! `vortex-proto`, §24), 16-way Swiss-table group probes (M0-S14), and the
//! hardware CRC32C kernel for the log spine (M2-S01).
//!
//! `unsafe` is platform intrinsics and, in `json.rs`, raw-pointer stores into
//! a `Vec`'s reserved spare capacity that `set_len` then exposes; both are
//! inventoried in `SAFETY.md`. Each vectorized module is property-tested
//! against its scalar oracle.

#![deny(unsafe_code)]
// ADR-0144 D1: a production `match` names every variant of its enum.
#![cfg_attr(
    not(test),
    deny(clippy::wildcard_enum_match_arm, clippy::match_wildcard_for_single_variants)
)]
// One thread writes the node's lines: `inf_runtime::lines`.
#![cfg_attr(not(test), deny(clippy::print_stderr, clippy::print_stdout))]

#[allow(unsafe_code)]
mod crc32c;
#[allow(unsafe_code)]
mod crlf;
mod group16;
#[allow(unsafe_code)]
mod json;
mod lower_bound;
mod swar;
#[allow(unsafe_code)]
mod utf8;

pub use crc32c::{crc32c, crc32c_update, scalar_crc32c_update};
pub use crlf::{CrlfPositions, find_crlf, scalar_scan_crlf, scan_crlf};
pub use group16::{
    eq_mask16, high_bit_mask16, prefetch_read, prefetch_write, scalar_eq_mask16,
    scalar_high_bit_mask16,
};
pub use json::{
    BlockMasks, JsonTokenCursor, json_classify_blocks, json_copy_unescaped,
    json_copy_unescaped_fixstr, json_copy_unescaped_short, json_scan_structurals,
    scalar_json_copy_unescaped, scalar_json_copy_unescaped_fixstr,
    scalar_json_copy_unescaped_short, scalar_json_scan_structurals,
};
pub use lower_bound::{lower_bound_u64, scalar_lower_bound_u64};
pub use swar::swar_parse_int;
pub use utf8::utf8_is_valid;

#[cfg(test)]
#[path = "../../../tests/build_profile.rs"]
mod build_profile;
