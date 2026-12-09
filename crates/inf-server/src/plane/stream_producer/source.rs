//! A producer stream's source and its two arms (ADR-0229 D2, D4, D9): the
//! open, which `JSON.GET`'s whole form takes at a fabric origin, and the
//! step FABRIC-IN answers.
//!
//! The stream's bytes are the reply's whole RESP frame: the bulk header
//! `$<length>\r\n` leads sequence 0's chunk, the document's text follows in
//! steps, and the trailer `\r\n` ends the last chunk. Each step's budget
//! leaves room for the header, the trailer and the emitter's overshoot, so
//! no chunk passes [`REPLY_CHUNK_BYTES_MAX`]. `StreamReady` carries the
//! frame's length, measured before the open.

use core::cell::{Cell, RefCell, RefMut};
use core::num::NonZeroU32;
use std::rc::Rc;

use inf_doc::limits::EMIT_OVERSHOOT_BYTES_MAX;
use inf_doc::{Emit, EmitStep, LentEmit, LentMeasureStep, SerializeOpts, StepBudget};
use inf_fabric::limits::REPLY_CHUNK_BYTES_MAX;
use inf_fabric::{
    Chunk, FabricToken, Op, ProgressToken, ReleaseCause, StreamAction, StreamId, StreamResult,
};
use inf_foundation::bounded::CapError;
use inf_foundation::time::Nanos;
use inf_store::{Lent, OpenAsk, Pulled, StoreMut, StreamKind, VersionKey};

use super::super::{CellId, PlaneFabric, PlaneObserver, SegmentFs, Shared, StreamEvent};
use super::{OwnerGeneration, ProducerStreams};

/// The values a step may visit before it yields (ADR-0229 D3,
/// `REPLY_STEP_WORK_MAX`): its work, beside its bytes.
const STEP_NODES_MAX: u32 = 4_096;

/// The bulk header's widest form: `$`, twenty digits of a `u64`, `\r\n`.
const HEADER_BYTES_MAX: usize = 1 + 20 + 2;

/// The trailer a bulk's text is followed by.
const TRAILER: &[u8] = b"\r\n";

/// A step's bytes: one chunk less the header, the trailer and the
/// emitter's overshoot past its budget, so a chunk never passes the bound.
const STEP_BYTES_MAX: u32 =
    (REPLY_CHUNK_BYTES_MAX - HEADER_BYTES_MAX - TRAILER.len() - EMIT_OVERSHOOT_BYTES_MAX) as u32;

const _: () = assert!(STEP_BYTES_MAX > 0);

const STEP_BUDGET: StepBudget = StepBudget {
    bytes_max: NonZeroU32::new(STEP_BYTES_MAX).expect("a step's budget is positive"),
    nodes_max: NonZeroU32::new(STEP_NODES_MAX).expect("a step's work is positive"),
};

/// What a stream reads and owns: its held version, the store its version
/// is of (a numbered database or a named namespace), its measured emitter
/// and its format options, which it keeps for its life as its own bytes
/// (ADR-0229 D9), and its frame's header. The request's token is the first
/// half of its `StreamId`.
#[derive(Debug)]
pub(crate) struct StreamSource {
    request_token: FabricToken,
    lent: Lent,
    version: VersionKey,
    emit: LentEmit<Emit>,
    options: OwnedOptions,
    header: BulkHeader,
}

/// A stream's format options, owned: the three back to back, one
/// allocation, none when every option is empty.
#[derive(Debug)]
struct OwnedOptions {
    bytes: Box<[u8]>,
    indent_end: usize,
    newline_end: usize,
}

impl OwnedOptions {
    fn of(opts: &SerializeOpts<'_>) -> OwnedOptions {
        let bytes = [opts.indent, opts.newline, opts.space].concat().into_boxed_slice();
        let indent_end = opts.indent.len();
        let newline_end = indent_end + opts.newline.len();
        OwnedOptions { bytes, indent_end, newline_end }
    }

    fn get(&self) -> SerializeOpts<'_> {
        SerializeOpts {
            indent: &self.bytes[..self.indent_end],
            newline: &self.bytes[self.indent_end..self.newline_end],
            space: &self.bytes[self.newline_end..],
        }
    }
}

/// The bulk header `$<length>\r\n`.
#[derive(Debug)]
struct BulkHeader {
    bytes: [u8; HEADER_BYTES_MAX],
    len: usize,
}

impl BulkHeader {
    fn of(length: u64) -> BulkHeader {
        let mut bytes = [0u8; HEADER_BYTES_MAX];
        let mut digits = [0u8; 20];
        let mut at = digits.len();
        let mut rest = length;
        loop {
            at -= 1;
            digits[at] = b'0' + (rest % 10) as u8;
            rest /= 10;
            if rest == 0 {
                break;
            }
        }
        let text = &digits[at..];
        bytes[0] = b'$';
        bytes[1..=text.len()].copy_from_slice(text);
        bytes[1 + text.len()..3 + text.len()].copy_from_slice(TRAILER);
        BulkHeader { bytes, len: text.len() + 3 }
    }

    fn get(&self) -> &[u8] {
        &self.bytes[..self.len]
    }

    /// The frame's bytes: header, text and trailer.
    fn frame_bytes(&self, length: u64) -> u64 {
        self.len as u64 + length + TRAILER.len() as u64
    }
}

impl StreamSource {
    /// The stream's id on the wire: its request's token over `generation`.
    fn stream(&self, generation: OwnerGeneration) -> StreamId {
        StreamId { request_token: self.request_token, owner_generation: generation.word() }
    }

    /// One step's chunk into `chunks`: the header at sequence 0, the text
    /// under one step's budget, the trailer after the text's last byte.
    /// `None` when the held bytes are no longer the document the open
    /// measured, which a hold makes impossible; the step then answers
    /// `Released`.
    fn emit_chunk(
        &mut self,
        store: &StoreMut<'_>,
        first: bool,
        chunks: &mut Vec<u8>,
    ) -> Option<(usize, usize, bool)> {
        let doc = store.doc_bytes(self.version)?;
        let begin = chunks.len();
        if first {
            chunks.extend_from_slice(self.header.get());
        }
        let opts = self.options.get();
        let step = self.emit.step(doc, &opts, chunks, STEP_BUDGET);
        debug_assert!(step.is_ok(), "a held document emits what its open measured");
        let last = step.ok()? == EmitStep::Done;
        if last {
            chunks.extend_from_slice(TRAILER);
        }
        debug_assert!(chunks.len() - begin <= REPLY_CHUNK_BYTES_MAX, "a step fits one chunk");
        Some((begin, chunks.len(), last))
    }
}

/// The cell's producer streams and the fabric-origin mark a client's
/// remote apply executes under (ADR-0229 D5): one a cell, armed with the
/// apply's token and database before it executes, and holding the stream
/// its open took, which FABRIC-IN answers as `StreamReady`. A connection's
/// context holds a pointer to it, set only for that apply.
#[derive(Debug)]
pub(crate) struct StreamMark {
    producer: RefCell<ProducerStreams<StreamSource>>,
    request_token: Cell<FabricToken>,
    lent: Cell<Lent>,
    /// Armed for the next owned execution alone, which takes it.
    armed: Cell<bool>,
    opened: Cell<Option<(OwnerGeneration, u64)>>,
    /// The streams a cap ended in the armed apply's open, for the apply's
    /// observer: at most the cell's S, taken when the apply's events fire.
    capped: RefCell<Vec<StreamId>>,
}

/// [`StreamMark::open_whole`]'s answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WholeOpen {
    /// No stream: the key is absent or no document, or its reply fits one
    /// chunk or passes the reply limit; the reply is answered whole.
    Inline,
    /// The stream is open; the reply is its `StreamReady`.
    Opened,
    /// The producer's caps refused it: `-TRYAGAIN reply capacity in use`.
    Refused,
}

impl StreamMark {
    /// The cell's S slots, built before it serves (ADR-0229 D3, D9).
    ///
    /// # Errors
    /// [`ProducerStreams::new`]'s, before the cell serves.
    pub(in crate::plane) fn build(streams_max: u32) -> Result<Rc<StreamMark>, CapError> {
        let producer = ProducerStreams::new(streams_max)?;
        Ok(Rc::new(StreamMark {
            producer: RefCell::new(producer),
            request_token: Cell::new(FabricToken(0)),
            lent: Cell::new(Lent::Db(0)),
            armed: Cell::new(false),
            opened: Cell::new(None),
            capped: RefCell::new(Vec::new()),
        }))
    }

    /// The producer's slots, for a step or a read.
    pub(in crate::plane) fn streams(&self) -> RefMut<'_, ProducerStreams<StreamSource>> {
        self.producer.borrow_mut()
    }

    /// A client's remote apply, `Apply` or `ApplyNs`, executed under the
    /// mark: armed with its request's token and its store for `execute`
    /// alone, disarmed after it whether or not it ran, and the stream its
    /// open took handed back with its frame's bytes. The one arm both ops
    /// take, so a named namespace's `JSON.GET` opens no second way.
    pub(in crate::plane) fn under_mark<R>(
        &self,
        request_token: FabricToken,
        lent: Lent,
        execute: impl FnOnce() -> R,
    ) -> (R, Option<(StreamId, u64)>) {
        debug_assert!(self.opened.get().is_none(), "an apply's stream was taken by its answer");
        self.request_token.set(request_token);
        self.lent.set(lent);
        self.armed.set(true);
        let executed = execute();
        self.armed.set(false);
        (executed, self.take_opened())
    }

    /// Whether the execution about to run is the armed apply's: the arm
    /// is taken, so no later execution finds it.
    pub(in crate::plane) fn take_armed(&self) -> bool {
        self.armed.take()
    }

    /// Whether the armed apply opened a stream not yet taken: its reply is
    /// that stream's `StreamReady`, not a frame.
    pub(in crate::plane) fn opened_pending(&self) -> bool {
        self.opened.get().is_some()
    }

    /// The stream the armed apply's open took and its frame's bytes, not
    /// taken: the apply's observer reads it before its answer takes it.
    pub(in crate::plane) fn opened_stream(&self) -> Option<(StreamId, u64)> {
        let (generation, length) = self.opened.get()?;
        let request_token = self.request_token.get();
        Some((StreamId { request_token, owner_generation: generation.word() }, length))
    }

    /// The streams a cap ended in the armed apply's open, taken.
    pub(in crate::plane) fn take_capped(&self) -> Vec<StreamId> {
        core::mem::take(&mut *self.capped.borrow_mut())
    }

    /// The stream the armed apply's open took and its frame's bytes, taken.
    fn take_opened(&self) -> Option<(StreamId, u64)> {
        let opened = self.opened_stream();
        self.opened.set(None);
        opened
    }

    /// The whole document of `key` as a stream, in the op's Prepared: its
    /// frame measured, then, over one chunk and within the reply limit, its
    /// version captured and its slot taken in one capacity test (ADR-0229
    /// D9). Every other case is answered whole, as a local reply is.
    pub(crate) fn open_whole(
        &self,
        store: &mut StoreMut<'_>,
        key: &[u8],
        opts: &SerializeOpts<'_>,
        now: Nanos,
    ) -> WholeOpen {
        let Some(version) = store.live_version(key, now) else { return WholeOpen::Inline };
        let Some(emit) = measure(store, version, opts) else { return WholeOpen::Inline };
        let header = BulkHeader::of(emit.length());
        let frame = header.frame_bytes(emit.length());
        let within = usize::try_from(frame).is_ok_and(|bytes| {
            bytes > REPLY_CHUNK_BYTES_MAX && store.doc_reply_limit().admits(bytes).is_ok()
        });
        if !within {
            return WholeOpen::Inline;
        }
        let options = OwnedOptions::of(opts);
        let own_bytes = emit.owned_bytes() + options.bytes.len() as u64;
        let versions = [version];
        let ask = OpenAsk { kind: StreamKind::Read, versions: &versions, own_bytes };
        let source = StreamSource {
            request_token: self.request_token.get(),
            lent: self.lent.get(),
            version,
            emit,
            options,
            header,
        };
        let mut producer = self.producer.borrow_mut();
        let mut capped = |generation: OwnerGeneration, source: StreamSource| {
            let stream = source.stream(generation);
            self.capped.borrow_mut().push(stream);
        };
        match producer.open(|mut ended| store.open_stream(&ask, &mut ended), source, &mut capped) {
            Ok(generation) => {
                self.opened.set(Some((generation, frame)));
                WholeOpen::Opened
            }
            Err(_) => WholeOpen::Refused,
        }
    }
}

/// The measure pass over the held document, to its end: the open's
/// Prepared walks the whole document once, as the reply answered whole
/// does. `None` for a key that holds no stored document.
fn measure(
    store: &StoreMut<'_>,
    version: VersionKey,
    opts: &SerializeOpts<'_>,
) -> Option<LentEmit<Emit>> {
    let doc = store.doc_bytes(version)?;
    let mut walk = LentEmit::new(doc).ok()?;
    // Bounded: each step visits at least one value and the document is
    // finite, so the walk ends in at most its values ÷ one step's.
    loop {
        match walk.step(doc, opts, STEP_BUDGET) {
            LentMeasureStep::Yield(next) => walk = next,
            LentMeasureStep::Measured(emit) => return Some(emit),
            LentMeasureStep::Refused(..) => return None,
        }
    }
}

/// One step's answer as FABRIC-IN stages it, sent once the drain gives the
/// fabric back: a chunk's bytes are in [`ProducerOut`]'s scratch.
#[derive(Debug)]
struct StepAnswer {
    to: CellId,
    progress: ProgressToken,
    stream: StreamId,
    sequence: u64,
    result: Answered,
}

#[derive(Clone, Copy, Debug)]
enum Answered {
    Chunk { begin: usize, end: usize, last: bool },
    Cancelled,
    Stale,
    Released(ReleaseCause),
}

/// The producer's answers of one FABRIC-IN, and their chunks' bytes: at
/// most one chunk a step out toward this cell, which the pairs' progress
/// credits bound (ADR-0229 D3).
#[derive(Debug, Default)]
pub(in crate::plane) struct ProducerOut {
    chunks: Vec<u8>,
    answers: Vec<StepAnswer>,
}

impl ProducerOut {
    /// Room for one pass's answers, before the cell serves; the chunks'
    /// scratch grows by the first steps and keeps one chunk.
    pub(in crate::plane) fn with_capacity(frames: usize) -> ProducerOut {
        ProducerOut { chunks: Vec::new(), answers: Vec::with_capacity(frames) }
    }

    /// The bytes it keeps between rounds, the cell's `wire_buffers_bytes`
    /// domain: the chunks' scratch, about one chunk once a stream stepped,
    /// and the answers' room.
    pub(in crate::plane) fn bytes(&self) -> usize {
        self.chunks.capacity() + self.answers.capacity() * size_of::<StepAnswer>()
    }

    /// Stages every answer toward its consumer, in the order the steps
    /// were read; whether any was staged.
    pub(in crate::plane) fn send(&mut self, fabric: &mut PlaneFabric) -> bool {
        let any = !self.answers.is_empty();
        for answer in self.answers.drain(..) {
            let result = match answer.result {
                Answered::Chunk { begin, end, last } => {
                    let chunk = Chunk::new(last, &self.chunks[begin..end]);
                    debug_assert!(chunk.is_ok(), "a step's chunk is one the codec carries");
                    let Ok(chunk) = chunk else { continue };
                    StreamResult::Chunk(chunk)
                }
                Answered::Cancelled => StreamResult::Cancelled,
                Answered::Stale => StreamResult::Stale,
                Answered::Released(cause) => StreamResult::Released(cause),
            };
            fabric.stream_result(
                answer.to,
                answer.progress,
                answer.stream,
                answer.sequence,
                result,
            );
        }
        self.chunks.clear();
        self.chunks.shrink_to(REPLY_CHUNK_BYTES_MAX);
        any
    }
}

/// FABRIC-IN's split of a drained op: a `StreamStep` goes to the
/// producer's arm, and every other op is handed back to be handled.
pub(in crate::plane) fn route_stream_step<
    'o,
    O: PlaneObserver + 'static,
    F: SegmentFs + Clone + 'static,
>(
    shared: &Shared<O, F>,
    from: CellId,
    op: Op<'o>,
    out: &mut ProducerOut,
) -> Option<Op<'o>> {
    match op {
        Op::StreamStep { progress, stream, sequence, action } => {
            step_arm(shared, from, progress, stream, sequence, action, out);
            None
        }
        other @ (Op::Read { .. }
        | Op::Write { .. }
        | Op::Apply { .. }
        | Op::ApplyNs { .. }
        | Op::Batch { .. }
        | Op::Reply { .. }
        | Op::AdoptConn { .. }
        | Op::StreamResult { .. }) => Some(other),
    }
}

/// FABRIC-IN's arm for a `StreamStep` from `from` (ADR-0229 D4): the
/// identity read against its slot, both halves of the `StreamId`, before
/// the source; a Cancel ends the stream; a Next of the slot's sequence
/// serves one chunk, and the step that sends the last ends it; a Next of
/// another sequence is diagnosed and answered nothing (I10).
#[allow(
    clippy::too_many_arguments,
    reason = "one drained step's fields, as the codec decodes them"
)]
fn step_arm<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    from: CellId,
    progress: ProgressToken,
    stream: StreamId,
    sequence: u64,
    action: StreamAction,
    out: &mut ProducerOut,
) {
    let generation = OwnerGeneration::named(stream.owner_generation);
    let mut producer = shared.producer.streams();
    let named = producer
        .step(generation)
        .is_some_and(|slot| slot.source.request_token == stream.request_token);
    let result = if !named {
        Some(Answered::Stale)
    } else {
        match action {
            StreamAction::Cancel => {
                end(shared, &mut producer, generation);
                shared.observer.borrow_mut().on_stream(shared.cell, StreamEvent::Abort { stream });
                Some(Answered::Cancelled)
            }
            StreamAction::Next => serve(shared, &mut producer, stream, sequence, &mut out.chunks),
        }
    };
    if let Some(result) = result {
        out.answers.push(StepAnswer { to: from, progress, stream, sequence, result });
    }
}

/// A Next at its slot: one chunk when the sources are whole, else
/// `Released`; `None` for another sequence, diagnosed. The chunk, and the
/// stream's end or abort, are the observer's events.
fn serve<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    producer: &mut ProducerStreams<StreamSource>,
    stream: StreamId,
    sequence: u64,
    chunks: &mut Vec<u8>,
) -> Option<Answered> {
    let generation = OwnerGeneration::named(stream.owner_generation);
    let slot = producer.step(generation)?;
    if slot.sequence() != sequence {
        producer.note_diagnosed();
        return None;
    }
    let emitted = {
        let mut keyspace = shared.store.borrow_mut();
        let lent = slot.source.lent;
        let whole = keyspace.pull(lent, slot.owner()) == Pulled::Sources;
        let first = sequence == 0;
        match lent_store(&mut keyspace, lent) {
            Some(store) if whole => slot.source.emit_chunk(&store, first, chunks),
            Some(_) | None => None,
        }
    };
    let mut observer = shared.observer.borrow_mut();
    let Some((begin, end_at, last)) = emitted else {
        end(shared, producer, generation);
        observer.on_stream(shared.cell, StreamEvent::Abort { stream });
        return Some(Answered::Released(ReleaseCause::Capacity));
    };
    slot.advance();
    observer.on_stream(shared.cell, StreamEvent::Chunk { stream, bytes: &chunks[begin..end_at] });
    if last {
        end(shared, producer, generation);
        observer.on_stream(shared.cell, StreamEvent::End { stream });
    }
    Some(Answered::Chunk { begin, end: end_at, last })
}

/// The stream's terminal step: its slot freed and its owner record ended,
/// its holds returned and its own bytes freed, in this step (ADR-0229 D2).
fn end<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    producer: &mut ProducerStreams<StreamSource>,
    generation: OwnerGeneration,
) {
    let Some((owner, source)) = producer.end(generation) else {
        debug_assert!(false, "a step ends the stream its word named");
        return;
    };
    let mut keyspace = shared.store.borrow_mut();
    // The hold table is the cell's: any store's lend reaches it, so a
    // named namespace dropped under the stream ends it through database 0.
    let lent = match source.lent {
        Lent::Named(ns) if keyspace.ns_store(ns).is_none() => Lent::Db(0),
        lent @ (Lent::Db(_) | Lent::Named(_) | Lent::Cell) => lent,
    };
    let Some(mut store) = lent_store(&mut keyspace, lent) else {
        debug_assert!(false, "a stream's store is a database or a standing namespace");
        return;
    };
    store.cell_mut().holds_mut().end_stream(owner);
}

/// The store a stream reads: its database, or its named namespace while
/// that namespace stands; `None` for a dropped one, or the cell's lend.
fn lent_store<'k>(keyspace: &'k mut inf_store::Keyspace, lent: Lent) -> Option<StoreMut<'k>> {
    match lent {
        Lent::Db(db) => Some(keyspace.db_mut(db)),
        Lent::Named(ns) => keyspace.ns_store_mut(ns),
        Lent::Cell => None,
    }
}
