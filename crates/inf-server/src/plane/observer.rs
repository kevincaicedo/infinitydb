//! The apply-point hook (the simulator's oracle seam): a command's whole
//! reply, or the events of a reply that leaves its owner as a stream.
//!
//! A streamed reply is never whole in one place: its owner emits it a chunk
//! a step (ADR-0229 D2, D3), so the hook hears its begin, each chunk and its
//! end or abort, and an oracle reassembles the chunks under its own bound.
//! The begin fires where a whole reply's `on_execute` would, so an oracle
//! that replays commands meets it in the cell's execution order.

use core::cell::RefCell;

use inf_fabric::StreamId;
use inf_foundation::CellId;
use inf_foundation::time::Nanos;
use inf_store::Keyspace;
#[cfg(feature = "test-support")]
use inf_store::{RetainedEffect, RetainedRead};

use super::{ExecOrigin, ExecScope};

/// Apply-point hook (sim oracle seam).
pub trait PlaneObserver {
    /// Whether [`PlaneObserver::on_retained`] reads its batches; no default,
    /// so each observer says it. `false` drains nothing, as a shipped build
    /// does: every bench of this crate is built with `test-support`, and
    /// counts the bodies it adds to a command's path.
    const READS_RETAINED: bool;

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

    /// One engine step's batch of the cell's retained account and the
    /// account read at its drain (ADR-0229 A2 rule 1). Under
    /// `test-support` alone, and heard only by an observer whose
    /// [`PlaneObserver::READS_RETAINED`] is `true`.
    #[cfg(feature = "test-support")]
    fn on_retained(
        &mut self,
        _cell: CellId,
        _step: RetainedStep,
        _batch: &[RetainedEffect],
        _read: &RetainedRead,
    ) {
    }
}

/// The engine step a drained batch of the retained account belongs to,
/// as its variants list them (ADR-0229 A2 rule 2). It
/// exists in every build, since each call site names it; a shipped build
/// ignores it (rule 3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RetainedStep {
    /// A command executed on its owner cell, its Prepared included: the
    /// port's `read_open` when the batch opens or refuses, else `write`.
    Command,
    /// FABRIC-IN's step of a stream's `Cancel`.
    Cancel,
    /// FABRIC-IN's step of a `Next` marked, drained after its answer is
    /// staged.
    Ask,
    /// The serve at the send: a chunk, or a lost source's `Released`.
    Pull,
    /// The last chunk's `End`, the second batch of the serve's step.
    Last,
    /// MAINTAIN's expiry slice: writer sub-steps, one a `Retired`.
    ExpirySlice,
    /// MAINTAIN's eviction slice: writer sub-steps, one a `Retired`.
    EvictionSlice,
    /// MAINTAIN's release turn.
    ReleaseTurn,
    /// The loop iteration's end: what no step drained, counted
    /// unattributed.
    Iteration,
}

/// The plane's observer, reached through the drain alone (ADR-0229 A2
/// rule 3): each method drains the cell's effect
/// log before the event it forwards. It has no `Deref`, `DerefMut` or
/// `&mut O` accessor and implements no `PlaneObserver`, so an event that
/// skips the drain does not compile. Without `test-support` its
/// `#[inline]` methods forward with no drain: no field, log, push, drain
/// or branch.
///
/// The observer is named, not reached:
/// ```
/// use inf_server::{NoopObserver, Observed};
/// fn named(observed: &Observed<NoopObserver>) -> &Observed<NoopObserver> {
///     observed
/// }
/// ```
/// and no path leads to `O` past the drain:
/// ```compile_fail,E0614
/// use inf_server::{NoopObserver, Observed};
/// fn reached(observed: &Observed<NoopObserver>) -> &NoopObserver {
///     &**observed
/// }
/// ```
#[derive(Debug)]
pub struct Observed<O> {
    observer: RefCell<O>,
}

impl<O: PlaneObserver> Observed<O> {
    pub(crate) fn new(observer: O) -> Observed<O> {
        Observed { observer: RefCell::new(observer) }
    }

    /// `on_execute`, the step's batch drained first.
    #[inline]
    pub(crate) fn execute(
        &self,
        keyspace: &RefCell<Keyspace>,
        step: RetainedStep,
        cell: CellId,
        (origin, scope): (ExecOrigin, ExecScope),
        (argv, reply): (&[&[u8]], &[u8]),
        now: Nanos,
    ) {
        self.drain(keyspace, step, cell, now, false);
        self.observer.borrow_mut().on_execute(cell, origin, scope, argv, reply, now);
    }

    /// `on_stream`, the step's batch drained first: a stream is a document
    /// read's, so the method is the `doc` feature's.
    #[cfg(feature = "doc")]
    #[inline]
    pub(crate) fn stream(
        &self,
        keyspace: &RefCell<Keyspace>,
        step: RetainedStep,
        cell: CellId,
        now: Nanos,
        event: StreamEvent<'_>,
    ) {
        // The plant (I36): a serve's drains skipped, its `Pulled` merged
        // into the next step's batch.
        let merged = cfg!(inf_canary_reply_step_merged)
            && matches!(step, RetainedStep::Pull | RetainedStep::Last);
        if !merged {
            self.drain(keyspace, step, cell, now, false);
        }
        self.observer.borrow_mut().on_stream(cell, event);
    }

    /// A drain with no event: a `Next`'s step, a MAINTAIN slice's, a turn's
    /// (handed even empty when `always`, A2 rule 4), the iteration's.
    #[inline]
    pub(crate) fn retained(
        &self,
        keyspace: &RefCell<Keyspace>,
        step: RetainedStep,
        cell: CellId,
        now: Nanos,
        always: bool,
    ) {
        self.drain(keyspace, step, cell, now, always);
    }

    #[cfg(feature = "test-support")]
    #[inline]
    fn drain(
        &self,
        keyspace: &RefCell<Keyspace>,
        step: RetainedStep,
        cell: CellId,
        now: Nanos,
        always: bool,
    ) {
        if !O::READS_RETAINED {
            return;
        }
        let mut observer = self.observer.borrow_mut();
        keyspace.borrow_mut().drain_retained(now.0 / 1_000_000, always, |batch, read| {
            observer.on_retained(cell, step, batch, read);
        });
    }

    #[cfg(not(feature = "test-support"))]
    #[inline(always)]
    fn drain(&self, _: &RefCell<Keyspace>, _: RetainedStep, _: CellId, _: Nanos, _: bool) {}

    /// A test's read of the observer.
    #[cfg(test)]
    pub(crate) fn get(&self) -> core::cell::Ref<'_, O> {
        self.observer.borrow()
    }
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
    const READS_RETAINED: bool = false;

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
