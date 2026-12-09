//! The apply-point hook (the simulator's oracle seam): a command's whole
//! reply, or the events of a reply that leaves its owner as a stream.
//!
//! A streamed reply is never whole in one place: its owner emits it a chunk
//! a step (ADR-0229 D2, D3), so the hook hears its begin, each chunk and its
//! end or abort, and an oracle reassembles the chunks under its own bound.
//! The begin fires where a whole reply's `on_execute` would, so an oracle
//! that replays commands meets it in the cell's execution order.

use inf_fabric::StreamId;
use inf_foundation::CellId;
use inf_foundation::time::Nanos;

use super::{ExecOrigin, ExecScope};

/// Apply-point hook (sim oracle seam).
pub trait PlaneObserver {
    /// One command applied on this cell: `argv` and the RESP reply bytes it
    /// produced, against the store `scope` names, at injected time `now`.
    fn on_execute(
        &mut self,
        cell: CellId,
        origin: ExecOrigin,
        scope: ExecScope,
        argv: &[&[u8]],
        reply: &[u8],
        now: Nanos,
    );

    /// One event of a reply this cell answers as a stream: its `Begin` in
    /// place of the command's `on_execute`, then its chunks in order, then
    /// its `End` or `Abort`. Every event of one stream names its id.
    fn on_stream(&mut self, cell: CellId, event: StreamEvent<'_>);
}

/// One event of a streamed reply at its owner (ADR-0229 D2), with its
/// bytes: the frame's measured length at its begin, each chunk's bytes.
#[derive(Clone, Copy, Debug)]
pub enum StreamEvent<'a> {
    /// The command opened its stream: its origin, store, argv and time as
    /// `on_execute` would name them, and its whole frame's length.
    Begin {
        stream: StreamId,
        origin: ExecOrigin,
        scope: ExecScope,
        argv: &'a [&'a [u8]],
        length_bytes: u64,
        now: Nanos,
    },
    /// The frame's next bytes, one step's chunk.
    Chunk { stream: StreamId, bytes: &'a [u8] },
    /// The last chunk was served: the frame is whole.
    End { stream: StreamId },
    /// The stream ended before its last chunk: its consumer's Cancel, its
    /// source lost at a step, or a cap that took its slot for another open.
    Abort { stream: StreamId },
}

/// Observer that observes nothing (the production default).
#[derive(Default, Debug)]
pub struct NoopObserver;

impl PlaneObserver for NoopObserver {
    #[inline]
    fn on_execute(
        &mut self,
        _: CellId,
        _: ExecOrigin,
        _: ExecScope,
        _: &[&[u8]],
        _: &[u8],
        _: Nanos,
    ) {
    }

    #[inline]
    fn on_stream(&mut self, _: CellId, _: StreamEvent<'_>) {}
}
