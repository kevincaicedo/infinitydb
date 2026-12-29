//! `inf-wire` — RESP2/RESP3 protocol engine (master plan §20, milestone
//! M0-E4): the command parser (`inf-simd`'s SWAR integer parse and its scalar
//! CRLF scan; a received buffer parsed in place while the connection's
//! accumulator is empty, a frame that spans reads copied into the accumulator,
//! bounded state), the reply serializer, and perfect-hash command dispatch
//! with key specs.
//!
//! Boundary law (§3.3): this crate never sees a socket or a record — it
//! transforms byte slices. Fully safe; the SIMD lives in `inf-simd`.
#![forbid(unsafe_code)]
// ADR-0144 D1: a production `match` names every variant of its enum.
#![cfg_attr(
    not(test),
    deny(clippy::wildcard_enum_match_arm, clippy::match_wildcard_for_single_variants)
)]
// One thread writes the node's lines: `inf_runtime::lines`.
#![cfg_attr(not(test), deny(clippy::print_stderr, clippy::print_stdout))]

mod command;
pub mod limits;
mod parser;
mod refusal;
#[cfg(test)]
mod reply_outcome;
mod writer;

#[cfg(any(test, fuzzing))]
pub use command::table::model as table_model;
pub use command::table::{
    CommandRow, Echo, Fan, Form, FormName, Forms, InSubscriberMode, ListedRow, Origin,
    ResolveError, Resolved, RowIndex, SubId, SubRow, TABLE, TableId, TableIndex, TypedError,
    WhenUnavailable, check_rows, resolve, resolve_name, rows,
};
pub use command::{
    COMMANDS, Carried, CmdFlags, CommandId, CommandMeta, FixedShape, KeyIter, KeySpec,
    KeyspaceScope, ReadSpec, ReplyClass, ValueSpec, arity_ok, check_legacy_rows, extract_keys,
    key_spec, keyspace_scope, lookup,
};
#[cfg(fuzzing)]
pub use parser::fuzz_count_line;
pub use parser::{
    ArgvRef, ConnParser, DEFAULT_MAX_BULK_BYTES, FRAME_HEADROOM_BYTES, FrameIter, INLINE_ARGS,
    Parsed, ParserLimits, WireError,
};
pub use refusal::{Domain, Refusal};
pub use writer::{
    Columns, ErrorPassthrough, F64_DISPLAY_MAX, InlineText, OpenReply, OwnedReply, Protocol,
    REPLY_BLOCK_BYTES, ReplyBlocks, ReplyBuf, ReplyMark, ReplyOutcome, ReplyStream, RespWriter,
    SuccessView, ZeroByteReply,
};

#[cfg(test)]
#[path = "../../../tests/build_profile.rs"]
mod build_profile;
