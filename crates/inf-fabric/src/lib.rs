//! `inf-fabric` — the cross-cell plane (master plan §6, milestone M0-E3):
//! SPSC rings, the N×(N−1) mesh with doorbells and credit flow control, and
//! the fabric op codec v0.
//!
//! Layering: this crate sits directly on `inf-foundation` (the dependency
//! DAG forbids anything else). Reply *routing to futures* lives above — the
//! cell drains `Op::Reply` frames here and completes its
//! `inf_runtime::FabricGate`; this crate's job is moving frames under credit
//! flow control (a bounded count of frames in flight, not of bytes) and
//! returning credits.
//!
//! `unsafe` is confined to the [`ring`] module (milestone §3.3) and
//! inventoried in `SAFETY.md`; the rest of the crate is `#![deny(unsafe_code)]`.

#![deny(unsafe_code)]
// ADR-0144 D1: a production `match` names every variant of its enum.
#![cfg_attr(
    not(test),
    deny(clippy::wildcard_enum_match_arm, clippy::match_wildcard_for_single_variants)
)]
// One thread writes the node's lines: `inf_runtime::lines`.
#![cfg_attr(not(test), deny(clippy::print_stderr, clippy::print_stdout))]

mod codec;
pub mod limits;
#[cfg(not(loom))]
mod mesh;
mod msg;
#[allow(unsafe_code)]
mod ring;

pub use codec::{
    ApplyArgs, ArgsIter, ArgvTable, CODEC_VERSION, Chunk, CodecError, CountEnd, CountReply,
    ErrCode, HeadOverGap, IdxLeg, InlineRefused, ItemBody, ItemRefused, LANE_NUMBER_BITS,
    LaneNumber, LegEnd, LegPosition, LegRefusal, MAX_APPLY_ARGS, MAX_BATCH_OPS,
    MAX_INLINE_APPLY_ARGS, Op, Outcome, PageItem, PageReply, PageReplyWriter, ProgressToken,
    QueryLeg, QueryResume, QuerySeek, ReleaseCause, ScanBody, ScanCounts, ScanEnd, ScanItem,
    ScanItems, ScanPosition, ScanReply, ScanReplyWriter, StreamAction, StreamId, StreamLength,
    StreamResult, WriteFlags, count_reply_len, decode, decode_count_reply, decode_fetch_reply,
    decode_page_reply, decode_scan_count_reply, decode_scan_reply, encode, encode_count_reply,
    encode_page_reply, encode_scan_reply, encoded_len, page_item_len, page_reply_len,
    scan_reply_len,
};
#[cfg(not(loom))]
pub use mesh::{
    CellFabric, DRAIN_FRAMES_PAST_BUDGET_MAX, FabricStats, Mesh, MeshConfig, NoProgressCredit,
    SendError,
};
pub use msg::{FabricMsg, FabricToken, INLINE_MSG_CAP};
pub use ring::{
    Consumer, Permit, Producer, RETAINED_RING_SLOTS, Reservation, RetainedConsumer,
    RetainedProducer, RetainedRing, RetireCause, RingBlock, RingLayoutRefused, RingPhase,
    RingSteps, ring,
};

#[cfg(test)]
#[path = "../../../tests/build_profile.rs"]
mod build_profile;
