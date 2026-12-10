//! The replay oracle's adapter for a reply its owner answers as a stream
//! (ADR-0229 D2): the owner's observer hears the stream's begin, each chunk
//! and its end or abort, never the whole reply. The model and the shadow
//! answer the command at its begin, where the owner executed it, so their
//! replies are taken in the cell's execution order; the chunks are
//! reassembled under a fixture bound and judged whole at the end. An
//! aborted stream's reply is its consumer's, a refusal or a close, which
//! no replay predicts: it is counted and dropped.

use std::collections::BTreeMap;

use inf_fabric::StreamId;
use inf_foundation::CellId;
use inf_server::ExecScope;

use crate::driver::{Clause, Violations};

/// The reassembly bound, a fixture bound of the simulator: the largest
/// frame a streamed reply of its scenarios carries, a 16 MiB value with its
/// header and trailer, with room. A stream past it is a violation, never a
/// truncation.
pub(super) const STREAM_REASSEMBLY_BYTES_MAX: usize = 17 << 20;

/// The streams open on any cell a scenario's oracle observes: one entry a
/// stream between its begin and its end or abort.
#[derive(Default)]
pub(super) struct Streams {
    open: BTreeMap<StreamKey, Pending>,
    /// Streams judged whole at their end.
    pub(super) ended: u64,
    /// Streams aborted before their end.
    pub(super) aborted: u64,
}

/// A stream's key: its owner cell and its id's two words.
type StreamKey = (u16, u64, u64);

fn key(cell: CellId, stream: StreamId) -> StreamKey {
    (cell.0, stream.request_token.0, stream.owner_generation.get())
}

/// The replies the model and the shadow give a command.
pub(super) struct Expected {
    pub(super) model: Vec<u8>,
    pub(super) shadow: Option<Vec<u8>>,
}

/// What a stream's begin names.
pub(super) struct Begun<'a> {
    pub(super) scope: ExecScope,
    pub(super) argv: &'a [&'a [u8]],
    pub(super) length_bytes: u64,
    pub(super) expected: Expected,
}

/// A stream between its begin and its end.
struct Pending {
    scope: ExecScope,
    argv: Vec<Vec<u8>>,
    length_bytes: u64,
    expected: Expected,
    received: Vec<u8>,
}

/// A stream reassembled whole, for the replay's judgement.
pub(super) struct Whole {
    pub(super) scope: ExecScope,
    pub(super) argv: Vec<Vec<u8>>,
    pub(super) reply: Vec<u8>,
    pub(super) expected: Expected,
}

impl Streams {
    pub(super) fn begin(
        &mut self,
        cell: CellId,
        stream: StreamId,
        begun: Begun<'_>,
        violations: &mut Violations,
    ) {
        let pending = Pending {
            scope: begun.scope,
            argv: begun.argv.iter().map(|arg| arg.to_vec()).collect(),
            length_bytes: begun.length_bytes,
            expected: begun.expected,
            received: Vec::new(),
        };
        if self.open.insert(key(cell, stream), pending).is_some() {
            violations
                .push(Clause::here(), format!("stream {stream:?} on cell {cell} began twice"));
        }
    }

    pub(super) fn chunk(
        &mut self,
        cell: CellId,
        stream: StreamId,
        bytes: &[u8],
        violations: &mut Violations,
    ) {
        let Some(pending) = self.open.get_mut(&key(cell, stream)) else {
            violations.push(
                Clause::here(),
                format!("a chunk of stream {stream:?} on cell {cell}, never begun"),
            );
            return;
        };
        if pending.received.len() + bytes.len() > STREAM_REASSEMBLY_BYTES_MAX {
            violations.push(
                Clause::here(),
                format!(
                    "stream {stream:?} on cell {cell} passed its reassembly bound of \
                 {STREAM_REASSEMBLY_BYTES_MAX} B"
                ),
            );
            self.open.remove(&key(cell, stream));
            return;
        }
        pending.received.extend_from_slice(bytes);
    }

    /// The stream's frame whole, or `None` for a stream never begun.
    pub(super) fn end(
        &mut self,
        cell: CellId,
        stream: StreamId,
        violations: &mut Violations,
    ) -> Option<Whole> {
        let Some(pending) = self.open.remove(&key(cell, stream)) else {
            violations.push(
                Clause::here(),
                format!("stream {stream:?} on cell {cell} ended, never begun"),
            );
            return None;
        };
        self.ended += 1;
        if pending.received.len() as u64 != pending.length_bytes {
            violations.push(
                Clause::here(),
                format!(
                    "stream {stream:?} on cell {cell} ended at {} B of its measured {} B",
                    pending.received.len(),
                    pending.length_bytes,
                ),
            );
        }
        Some(Whole {
            scope: pending.scope,
            argv: pending.argv,
            reply: pending.received,
            expected: pending.expected,
        })
    }

    pub(super) fn abort(&mut self, cell: CellId, stream: StreamId, violations: &mut Violations) {
        if self.open.remove(&key(cell, stream)).is_none() {
            violations.push(
                Clause::here(),
                format!("stream {stream:?} on cell {cell} aborted, never begun"),
            );
            return;
        }
        self.aborted += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::num::NonZeroU64;
    use inf_fabric::FabricToken;

    fn stream(word: u64) -> StreamId {
        StreamId {
            request_token: FabricToken(7),
            owner_generation: NonZeroU64::new(word).expect("nonzero"),
        }
    }

    fn begun<'a>(argv: &'a [&'a [u8]], length_bytes: u64) -> Begun<'a> {
        let expected = Expected { model: b"$3\r\nabc\r\n".to_vec(), shadow: None };
        Begun { scope: ExecScope::Db(0), argv, length_bytes, expected }
    }

    /// A stream's chunks reassemble into its frame, in order, and its end
    /// hands the whole to the judgement; an abort drops it, counted.
    #[test]
    fn a_streams_chunks_reassemble_into_its_frame() {
        let mut streams = Streams::default();
        let mut violations = Violations::new();
        let argv: [&[u8]; 2] = [b"JSON.GET", b"k"];
        let cell = CellId(1);
        streams.begin(cell, stream(1 << 16), begun(&argv, 9), &mut violations);
        streams.begin(cell, stream(2 << 16), begun(&argv, 9), &mut violations);
        streams.chunk(cell, stream(1 << 16), b"$3\r\na", &mut violations);
        streams.chunk(cell, stream(1 << 16), b"bc\r\n", &mut violations);
        let whole = streams.end(cell, stream(1 << 16), &mut violations).expect("begun");
        assert_eq!(whole.reply, b"$3\r\nabc\r\n");
        assert_eq!(whole.expected.model, whole.reply);
        streams.abort(cell, stream(2 << 16), &mut violations);
        assert_eq!((streams.ended, streams.aborted), (1, 1));
        assert!(violations.is_empty(), "{}", violations.join("; "));
    }

    /// A chunk, end or abort of a stream never begun, a short frame, and a
    /// frame past the bound are each a violation.
    #[test]
    fn a_stream_out_of_its_order_is_a_violation() {
        let mut streams = Streams::default();
        let mut violations = Violations::new();
        let argv: [&[u8]; 2] = [b"JSON.GET", b"k"];
        let cell = CellId(0);
        streams.chunk(cell, stream(1 << 16), b"x", &mut violations);
        streams.abort(cell, stream(1 << 16), &mut violations);
        streams.begin(cell, stream(1 << 16), begun(&argv, 9), &mut violations);
        streams.chunk(cell, stream(1 << 16), b"$3\r\n", &mut violations);
        let _ = streams.end(cell, stream(1 << 16), &mut violations);
        streams.begin(cell, stream(2 << 16), begun(&argv, 9), &mut violations);
        let past = vec![0u8; STREAM_REASSEMBLY_BYTES_MAX + 1];
        streams.chunk(cell, stream(2 << 16), &past, &mut violations);
        let texts = violations.join("; ");
        assert!(texts.contains("never begun"), "{texts}");
        assert!(texts.contains("of its measured 9 B"), "{texts}");
        assert!(texts.contains("reassembly bound"), "{texts}");
    }
}
