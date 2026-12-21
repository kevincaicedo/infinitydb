//! `inf-doc` — the InfinityDB document engine's format layer (M3-S01/S02;
//! master plan §10.1; format authority **ADR-0036**, frozen at M3 exit).
//!
//! What lives here:
//! - **Tape form** ([`TapeDoc`], [`TapeBuilder`]): the durable, canonical
//!   `idoc` byte encoding — compact byte tags + u24 skip lengths, one
//!   value one encoding (L7). This is what records, `DocFull` payloads,
//!   checkpoints, tier files, and replicas carry.
//! - **Arena form** ([`ArenaDoc`]): the RAM node projection for
//!   large/edit-hot documents; `freeze()` re-derives canonical tape bytes
//!   (`freeze(morph(t)) == t`, the M4 demotion contract).
//! - **Read layer** ([`MatchValue`] and its views): form-agnostic reads,
//!   each loop of them charged to the command's meter (ADR-0217 D8), over
//!   raw cursors the crate keeps to itself.
//! - **JSON text boundary** ([`JsonParser`] in, [`ser`] out — M3-S05/S06):
//!   SIMD-assisted parse to canonical tape; cursor-driven serialization to
//!   wire buffers with RedisJSON formatting options and the canonical
//!   (comparator) mode.
//! - **Path mutation** ([`apply`] — M3-S11/S12): two-phase plan/apply
//!   over plain canonical tape bytes (§3.4 R4/R5); the shape S16's fast
//!   path optimizes under and S17's `DocDelta` replay reuses. Its output,
//!   like the parser's, is a [`CanonicalDoc`]: the receipt every store
//!   sink takes (ADR-0169 D4).
//! - **Program cache** ([`path::ProgramCache`] — M3-S10): one bounded,
//!   counted, deterministic LRU per cell.
//! - **Reference model** (`model`, under `test-support`): an owned tree for
//!   tests, differential oracles, and goldens — never on the data plane.
//!
//! Boundary rules (milestone §3.3): depends only on `inf-foundation`,
//! `inf-simd` (from S05), `inf-alloc`; never sees RESP, sockets, records,
//! or log files; `deny(unsafe_code)` with exactly one audited exception —
//! the [`emit`] region (ADR-0049, the ADR-0047 D3 escalation), inventoried
//! in `SAFETY.md` and Miri-covered; every decoder is iterative,
//! depth/size-bounded, and fuzzed (`fuzz/fuzz_targets/idoc_decode.rs`).

#![deny(unsafe_code)]
// ADR-0144 D1: a production `match` names every variant of its enum.
#![cfg_attr(
    not(test),
    deny(clippy::wildcard_enum_match_arm, clippy::match_wildcard_for_single_variants)
)]
// One thread writes the node's lines: `inf_runtime::lines`.
#![cfg_attr(not(test), deny(clippy::print_stderr, clippy::print_stdout))]

pub mod apply;
#[allow(clippy::disallowed_methods, reason = "raw: the tier itself")]
pub mod arena;
mod build;
#[allow(clippy::disallowed_methods, reason = "raw: the tier itself")]
pub mod cursor;
pub mod delta;
// The ADR-0049 audited unsafe region: reserve-once/write-unchecked emit
// primitives. SAFETY.md carries the block inventory; everything else in
// this crate stays deny(unsafe_code).
#[allow(unsafe_code)]
mod emit;
mod error;
mod header;
#[cfg(feature = "doc-intern-keys")]
#[allow(clippy::disallowed_methods, reason = "raw: one pass over one body a transform")]
pub mod intern;
pub mod json;
pub mod limits;
mod merge;
// The merge as it stood before it became linear: the linear one's oracle.
#[allow(clippy::disallowed_methods, reason = "test-only: the oracle walks raw values")]
#[cfg(test)]
mod merge_frozen;
#[cfg(any(test, fuzzing, feature = "test-support"))]
#[allow(clippy::disallowed_methods, reason = "raw: the test model decodes a whole value")]
pub mod model;
pub mod path;
#[allow(
    clippy::disallowed_methods,
    reason = "raw: whole documents, or bytes charged as they are written"
)]
pub mod ser;
// The serializer as it stood before the resumable walk, and the tests that
// hold the walk to it: test-only files, declared here so every gate that
// reads production code leaves them out.
#[allow(clippy::disallowed_methods, reason = "test-only: the oracle walks raw values")]
#[cfg(test)]
mod ser_frozen;
#[allow(clippy::disallowed_methods, reason = "test-only: raw values and their own meter")]
#[cfg(test)]
mod ser_tests;
#[allow(clippy::disallowed_methods, reason = "raw: the tier itself")]
pub mod tape;

pub use apply::{
    ApplyError, ApplyOp, ApplyOutcome, MatchResult, Number, PoppedAt, ScalarLane, ScalarPatch,
    Unapplied, Written, array_operand, merge_absent_document, patch_scalar_in_place,
};
pub use arena::{ArenaDoc, DocMemReport, DocRef, FreezeScratch};
pub use build::TapeBuilder;
pub use cursor::{MatchArr, MatchArrIter, MatchObj, MatchObjIter, MatchStr, MatchValue, StrSink};
pub use delta::{DeltaDecodeError, DeltaOpcode, decode_apply_op, encode_apply_op};
pub use error::DocError;
pub use header::{FLAG_INTERNED, HEADER_LEN, MAGIC, VERSION};
pub use json::{JsonErrorKind, JsonParseError, JsonParser, ParseLimits, parse_number_token};
pub use limits::DocLimits;
#[cfg(any(test, fuzzing, feature = "test-support"))]
pub use path::Matches;
pub use path::{
    DOC_PATH_CACHE_DOMAIN, PathError, PathErrorKind, PathProgram, PathStep, PathSteps, ProgramCache,
};
pub use ser::{
    Check, CheckStep, Emit, EmitError, EmitSink, EmitStep, LentEmit, LentMeasureStep, Measure,
    MeasureStep, OwnedEmit, Reply, ReplyTooLarge, SerializeOpts, SerializeStop, StepBudget,
    serialize_canonical_into, serialize_into, serialize_into_bounded, serialize_number_text,
    serialize_reply_into_bounded,
};
#[cfg(any(test, fuzzing))]
pub use ser::{SlicedStep, measure_sliced, serialize_sliced};
pub use tape::{CanonicalDoc, TapeDoc};

/// The build profile keeps what this crate's tests check. The workspace
/// manifest builds inf-doc at opt-level 1 in its dev and test profiles, and
/// rustc drops debug assertions and overflow checks above opt-level 0 unless
/// cargo asks for them; every `debug_assert!` here and every arithmetic step
/// the tests reach would then pass unchecked. These two tests are red in any
/// build of inf-doc without either, whatever key turned it off.
#[cfg(test)]
mod build_profile {
    #[test]
    #[allow(
        clippy::assertions_on_constants,
        reason = "the constant is the build's setting, and it is what this test judges"
    )]
    fn keeps_debug_assertions() {
        assert!(cfg!(debug_assertions), "inf-doc was built without debug assertions");
    }

    /// Both operands pass through `black_box`, so the compiler can neither
    /// fold the sum nor prove it overflows: only the run-time check panics.
    #[test]
    #[should_panic(expected = "attempt to add with overflow")]
    fn keeps_overflow_checks() {
        let sum = std::hint::black_box(u8::MAX) + std::hint::black_box(1);
        std::hint::black_box(sum);
    }
}
