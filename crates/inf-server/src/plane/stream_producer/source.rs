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
use inf_store::{CountedAs, Lent, LiveBody, OpenAsk, OpenBody, Pulled, StoreMut, StreamKind};

use super::super::{
    CellId, PlaneFabric, PlaneObserver, RetainedStep, SegmentFs, Shared, StreamEvent,
};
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

/// What a stream reads and owns: its held body, the store its body is of
/// (a numbered database or a named namespace), its measured emitter
/// and its format options, which it keeps for its life as its own bytes
/// (ADR-0229 D9), the own bytes its open asked for them, and its frame's
/// header. The request's token is the first half of its `StreamId`.
#[derive(Debug)]
pub(crate) struct StreamSource {
    request_token: FabricToken,
    lent: Lent,
    body: LiveBody,
    emit: LentEmit<Emit>,
    options: OwnedOptions,
    own_bytes: u64,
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
    /// The heap bytes the stream keeps for its life, its own bytes: what
    /// its emitter's walk keeps and its options (ADR-0229 D9, I23). The one
    /// sum, which the open asks and each step's end reads.
    fn heap_bytes(emit: &LentEmit<Emit>, options: &OwnedOptions) -> u64 {
        emit.owned_bytes() + options.bytes.len() as u64
    }

    /// The stream's id on the wire: its request's token over `generation`.
    fn stream(&self, generation: OwnerGeneration) -> StreamId {
        StreamId { request_token: self.request_token, owner_generation: generation.word() }
    }

    /// One step's chunk into the empty `chunks`: the header at sequence 0,
    /// the text under one step's budget, the trailer after the text's last
    /// byte; whether it is the last. `None` when the held bytes are no longer the document the open
    /// measured, which a hold makes impossible; the step then answers
    /// `Released`.
    fn emit_chunk(
        &mut self,
        store: &StoreMut<'_>,
        first: bool,
        chunks: &mut Vec<u8>,
    ) -> Option<bool> {
        let doc = store.doc_bytes(self.body)?;
        debug_assert!(chunks.is_empty(), "a step emits into an empty buffer");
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
        // I23: no emit step grows what the open asked for.
        debug_assert!(
            Self::heap_bytes(&self.emit, &self.options) <= self.own_bytes,
            "a stream's heap passed the own bytes its open asked",
        );
        debug_assert!(chunks.len() <= REPLY_CHUNK_BYTES_MAX, "a step fits one chunk");
        Some(last)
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
    /// observer: at most the cell's S, in room the build reserved, cleared
    /// and kept when the apply's events fire, so no open allocates
    /// (ADR-0229 D3).
    capped: RefCell<Vec<StreamId>>,
    /// The plant's: the capped streams whose readers the next send tells.
    #[cfg(inf_canary_reply_stream_capped_end_pushes)]
    pushes: RefCell<Vec<StreamId>>,
}

/// [`StreamMark::open_whole`]'s answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WholeOpen {
    /// No stream: the key is absent or no document, or its reply fits one
    /// chunk or passes the reply limit; the reply is answered whole, by a
    /// read that counts itself: this one counted nothing.
    Inline,
    /// The stream is open, its read counted; the reply is its
    /// `StreamReady`.
    Opened,
    /// The producer's caps refused it: `-TRYAGAIN reply capacity in use`,
    /// and nothing was counted.
    Refused,
}

impl StreamMark {
    /// The cell's S slots and the room for the S streams one open's cap
    /// can end, built before it serves (ADR-0229 D3, D9).
    ///
    /// # Errors
    /// [`ProducerStreams::new`]'s, before the cell serves; `Alloc` for the
    /// room refused.
    pub(in crate::plane) fn build(streams_max: u32) -> Result<Rc<StreamMark>, CapError> {
        let producer = ProducerStreams::new(streams_max)?;
        let mut capped = Vec::new();
        let room = usize::try_from(streams_max).map_err(|_| CapError::Layout)?;
        capped.try_reserve_exact(room).map_err(|_| CapError::Alloc)?;
        Ok(Rc::new(StreamMark {
            producer: RefCell::new(producer),
            request_token: Cell::new(FabricToken(0)),
            lent: Cell::new(Lent::Db(0)),
            armed: Cell::new(false),
            opened: Cell::new(None),
            capped: RefCell::new(capped),
            #[cfg(inf_canary_reply_stream_capped_end_pushes)]
            pushes: RefCell::default(),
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
        Some((self.stream_of(generation), length))
    }

    /// The identity of the armed apply's stream at `generation`.
    fn stream_of(&self, generation: OwnerGeneration) -> StreamId {
        let request_token = self.request_token.get();
        StreamId { request_token, owner_generation: generation.word() }
    }

    /// Each stream a cap ended in the armed apply's open, in the order the
    /// cap ended them, then none: the room stays for the next open.
    pub(in crate::plane) fn drain_capped(&self, mut each: impl FnMut(StreamId)) {
        let count = self.capped.borrow().len();
        for index in 0..count {
            let stream = self.capped.borrow()[index];
            each(stream);
        }
        self.capped.borrow_mut().clear();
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
        let Some(open) = store.open_body(key, now, CountedAs::KeyRead) else {
            return WholeOpen::Inline;
        };
        let Some(emit) = measure(store, open.body(), opts) else { return WholeOpen::Inline };
        let frame = BulkHeader::of(emit.length()).frame_bytes(emit.length());
        let within = usize::try_from(frame).is_ok_and(|bytes| {
            bytes > REPLY_CHUNK_BYTES_MAX && store.doc_reply_limit().admits(bytes).is_ok()
        });
        if !within {
            return WholeOpen::Inline;
        }
        match self.open_measured(store, open, emit, opts) {
            Ok(_) => WholeOpen::Opened,
            Err(Capped) => WholeOpen::Refused,
        }
    }

    /// An `INF.QL` fetch's document as a stream (ADR-0237 D8.4), its record
    /// judged a match at this read by the caller with no step between: its
    /// stored form passed one leg's bytes, so it opens whatever its frame's
    /// length, one chunk or more, once [`measure_fetched`] admits it; the
    /// caps refuse it as they refuse an open.
    #[cfg(feature = "query")]
    pub(in crate::plane) fn open_fetched(
        &self,
        store: &mut StoreMut<'_>,
        key: &[u8],
        now: Nanos,
    ) -> FetchOpen {
        let FetchMeasured { open, emit } = match measure_fetched(store, key, now) {
            Ok(measured) => measured,
            Err(Unmeasured::Gone) => return FetchOpen::Gone,
            Err(Unmeasured::TooLarge) => return FetchOpen::TooLarge,
        };
        match self.open_measured(store, open, emit, &SerializeOpts::default()) {
            Ok((stream, length)) => FetchOpen::Opened(stream, length),
            Err(Capped) => FetchOpen::Refused,
        }
    }

    /// The open's capture and its slot, in one capacity test (ADR-0229 D9):
    /// the measured version held by a read hold, its frame's bytes kept for
    /// the apply's `StreamReady`. `Ok` the stream and its frame's bytes.
    fn open_measured(
        &self,
        store: &mut StoreMut<'_>,
        open: OpenBody,
        emit: LentEmit<Emit>,
        opts: &SerializeOpts<'_>,
    ) -> Result<(StreamId, u64), Capped> {
        let body = open.body();
        let header = BulkHeader::of(emit.length());
        let frame = header.frame_bytes(emit.length());
        let options = OwnedOptions::of(opts);
        // The plant: the open asks nothing for what its emitter keeps, so a
        // nested document's stream holds frames no account charged.
        let own_bytes = if cfg!(inf_canary_reply_emitter_uncharged) {
            options.bytes.len() as u64
        } else {
            StreamSource::heap_bytes(&emit, &options)
        };
        let versions = [open];
        let ask = OpenAsk { kind: StreamKind::Read, versions: &versions, own_bytes };
        let source = StreamSource {
            request_token: self.request_token.get(),
            lent: self.lent.get(),
            body,
            emit,
            options,
            own_bytes,
            header,
        };
        let mut producer = self.producer.borrow_mut();
        let mut capped = |generation: OwnerGeneration, source: StreamSource| {
            let stream = source.stream(generation);
            let mut capped = self.capped.borrow_mut();
            // A cap ends at most S streams for one open: the build's room.
            debug_assert!(capped.len() < capped.capacity(), "a capped stream past S");
            capped.push(stream);
            #[cfg(inf_canary_reply_stream_capped_end_pushes)]
            self.pushes.borrow_mut().push(stream);
        };
        match producer.open(|mut ended| store.open_stream(&ask, &mut ended), source, &mut capped) {
            Ok(generation) => {
                self.opened.set(Some((generation, frame)));
                Ok((self.stream_of(generation), frame))
            }
            Err(_) => Err(Capped),
        }
    }
}

/// The producer's caps refused an open: no slot, hold or own byte taken.
struct Capped;

/// A fetched document's version and its whole form's emitter, measured
/// within its store's reply limit: [`measure_fetched`] is its one
/// constructor.
#[cfg(feature = "query")]
pub(in crate::plane) struct FetchMeasured {
    open: OpenBody,
    emit: LentEmit<Emit>,
}

#[cfg(feature = "query")]
impl FetchMeasured {
    /// The receipt that the reply limit admitted the document, for a fetch
    /// that writes it whole on its coordinator's own cell; the version and
    /// the emitter are not kept, since no stream reads them.
    pub(in crate::plane) fn admitted(self) -> WithinReplyLimit {
        WithinReplyLimit(())
    }
}

/// A fetched document's whole form is within its store's reply limit: the
/// one way to an allowance past one leg's bytes (ADR-0237 D8.4), built
/// only by [`FetchMeasured::admitted`].
#[cfg(feature = "query")]
#[derive(Debug)]
pub(in crate::plane) struct WithinReplyLimit(());

/// [`measure_fetched`]'s refusal.
#[cfg(feature = "query")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::plane) enum Unmeasured {
    /// The key holds no live document: no step between its judge and its
    /// measure makes this possible.
    Gone,
    /// Its frame passes the reply limit: `JSON.GET`'s reply-too-large line.
    TooLarge,
}

/// An `INF.QL` fetch's document past one leg's bytes against its store's
/// reply limit (ADR-0237 D8.4; ADR-0173 D1): measured as `JSON.GET`'s whole
/// form with no option, its frame admitted by `doc-max-reply-bytes` as
/// `JSON.GET`'s is, or `TooLarge`. The fetch's one reader of the limit, on
/// the record's owner whichever cell asked: a peer's stream opens from what
/// it admits, and the coordinator's own fetch writes the document whole
/// only with its receipt, so a document answers one line on every cell.
#[cfg(feature = "query")]
pub(in crate::plane) fn measure_fetched(
    store: &mut StoreMut<'_>,
    key: &[u8],
    now: Nanos,
) -> Result<FetchMeasured, Unmeasured> {
    let opts = SerializeOpts::default();
    let open = store.open_body(key, now, CountedAs::StatementRead).ok_or(Unmeasured::Gone)?;
    let emit = measure(store, open.body(), &opts).ok_or(Unmeasured::Gone)?;
    let frame = BulkHeader::of(emit.length()).frame_bytes(emit.length());
    let within =
        usize::try_from(frame).is_ok_and(|bytes| store.doc_reply_limit().admits(bytes).is_ok());
    if within { Ok(FetchMeasured { open, emit }) } else { Err(Unmeasured::TooLarge) }
}

/// [`StreamMark::open_fetched`]'s answer.
#[cfg(feature = "query")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::plane) enum FetchOpen {
    /// The stream is open, and its frame's bytes: the leg's reply is its
    /// `StreamReady`.
    Opened(StreamId, u64),
    /// The record its fetch judged is no longer a live document, which no
    /// step between the judge and the open makes possible.
    Gone,
    /// Its frame passes the reply limit: `JSON.GET`'s reply-too-large line.
    TooLarge,
    /// The producer's caps refused it: `-TRYAGAIN reply capacity in use`.
    Refused,
}

/// The measure pass over the held document, to its end: the open's
/// Prepared walks the whole document once, as the reply answered whole
/// does. `None` for a key that holds no stored document.
fn measure(
    store: &StoreMut<'_>,
    body: LiveBody,
    opts: &SerializeOpts<'_>,
) -> Option<LentEmit<Emit>> {
    let doc = store.doc_bytes(body)?;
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

/// One step's answer as FABRIC-IN reads it, sent once the drain gives the
/// fabric back. A `Next` of its slot's sequence is served then: its chunk is
/// emitted into the one chunk buffer and staged before the next answer's, so
/// a drain keeps identities, never chunks; a `Keep` is served then too, with
/// no chunk. FABRIC-IN marked its stream `Asked`, so no open's cap takes it
/// between the read and the serve (ADR-0249 D9).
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
    /// A `Next` of its slot's sequence, served at the send.
    Next,
    /// A `Keep` of its slot's sequence, served at the send with no byte.
    Keep,
    Cancelled,
    Stale,
}

/// The producer's answers of one FABRIC-IN and the one buffer their chunks
/// are emitted into: at most one answer a drained frame, and one chunk's
/// bytes, both reserved before the cell serves, so neither grows and the
/// cell's bill is the same at every step (L5).
#[derive(Debug)]
pub(in crate::plane) struct ProducerOut {
    chunk: Vec<u8>,
    answers: Vec<StepAnswer>,
}

impl ProducerOut {
    /// Room for one drain's answers, one a frame up to the drain's frame
    /// bound, never its budget, and one chunk, before the cell serves.
    pub(in crate::plane) fn for_drain() -> ProducerOut {
        ProducerOut {
            chunk: Vec::with_capacity(REPLY_CHUNK_BYTES_MAX),
            answers: Vec::with_capacity(crate::plane::FABRIC_DRAIN_FRAMES_MAX),
        }
    }

    /// The bytes it keeps, the cell's `wire_buffers_bytes` domain: one
    /// chunk and the answers' room.
    pub(in crate::plane) fn bytes(&self) -> usize {
        self.chunk.capacity() + self.answers.capacity() * size_of::<StepAnswer>()
    }

    /// Serves and stages every answer toward its consumer, in the order the
    /// steps were read, each chunk staged before the next is emitted;
    /// whether any was staged.
    pub(in crate::plane) fn send<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        &mut self,
        shared: &Shared<O, F>,
        fabric: &mut PlaneFabric,
    ) -> bool {
        let ProducerOut { chunk, answers } = self;
        let any = !answers.is_empty();
        // The plant: a cap's end tells its stream's reader, whose step did
        // not ask.
        #[cfg(inf_canary_reply_stream_capped_end_pushes)]
        for stream in shared.producer.pushes.take() {
            let to = stream.request_token.origin_cell();
            let lost = StreamResult::Released(ReleaseCause::Capacity);
            fabric.stream_result(to, ProgressToken(u64::MAX), stream, 0, lost);
        }
        for answer in answers.drain(..) {
            chunk.clear();
            let result = match answer.result {
                Answered::Next => {
                    let Some(result) = serve(shared, answer.stream, answer.sequence, chunk) else {
                        continue;
                    };
                    result
                }
                Answered::Keep => {
                    let Some(result) = keep(shared, answer.stream, answer.sequence) else {
                        continue;
                    };
                    result
                }
                Answered::Cancelled => StreamResult::Cancelled,
                Answered::Stale => StreamResult::Stale,
            };
            fabric.stream_result(
                answer.to,
                answer.progress,
                answer.stream,
                answer.sequence,
                result,
            );
        }
        chunk.clear();
        debug_assert_eq!(chunk.capacity(), REPLY_CHUNK_BYTES_MAX, "the chunk buffer never grows");
        any
    }
}

/// FABRIC-IN's split of a drained op: a `StreamStep` goes to the
/// producer's arm. False for every other op, which is still to be handled.
pub(in crate::plane) fn route_stream_step<
    O: PlaneObserver + 'static,
    F: SegmentFs + Clone + 'static,
>(
    shared: &Shared<O, F>,
    from: CellId,
    op: &Op<'_>,
    out: &mut ProducerOut,
) -> bool {
    match *op {
        Op::StreamStep { progress, stream, sequence, action } => {
            step_arm(shared, from, progress, stream, sequence, action, out);
            true
        }
        Op::Read { .. }
        | Op::Write { .. }
        | Op::Apply { .. }
        | Op::ApplyNs { .. }
        | Op::Batch { .. }
        | Op::Reply { .. }
        | Op::AdoptConn { .. }
        | Op::StreamResult { .. }
        | Op::IdxLeg { .. }
        | Op::QueryOp { .. } => false,
    }
}

/// FABRIC-IN's arm for a `StreamStep` from `from` (ADR-0229 D4): the
/// identity read against its slot, both halves of the `StreamId`, before
/// the source; a Cancel ends the stream; a Next or a Keep of the slot's
/// sequence marks its stream `Asked` and is served at the send; one of
/// another sequence is diagnosed and answered nothing (I10), no demand.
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
    let named =
        producer.step(generation).filter(|slot| slot.source.request_token == stream.request_token);
    let result = match (named, action) {
        (None, StreamAction::Cancel | StreamAction::Next | StreamAction::Keep) => Answered::Stale,
        (Some(_), StreamAction::Cancel) => {
            end(shared, &mut producer, generation);
            let (keyspace, now) = (&shared.store, shared.now.get());
            let abort = StreamEvent::Abort { stream };
            shared.observer.stream(keyspace, RetainedStep::Cancel, shared.cell, now, abort);
            Answered::Cancelled
        }
        (Some(slot), StreamAction::Next | StreamAction::Keep) if slot.sequence() != sequence => {
            diagnosed_moves_for_plant(shared, slot);
            producer.note_diagnosed();
            return;
        }
        (Some(slot), asked @ (StreamAction::Next | StreamAction::Keep)) => {
            let lent = slot.source.lent;
            with_holds(shared, lent, |holds| holds.stream_asked(slot.owner()));
            if asked == StreamAction::Keep { Answered::Keep } else { Answered::Next }
        }
    };
    debug_assert!(out.answers.len() < out.answers.capacity(), "one answer a drained frame");
    out.answers.push(StepAnswer { to: from, progress, stream, sequence, result });
    // The step that marked its stream ends with its answer staged (ADR-0249
    // D5). The plant (I36): no drain, so the `Asked` joins the next step's
    // batch.
    let marked = matches!(result, Answered::Next | Answered::Keep);
    if marked && !cfg!(inf_canary_reply_ask_merged) {
        let (keyspace, now) = (&shared.store, shared.now.get());
        shared.observer.retained(keyspace, RetainedStep::Ask, shared.cell, now, false);
    }
}

/// The plants of a diagnosed step that moves its stream: read as a pull,
/// which stamps and relinks it, or as demand, which marks it `Asked`.
fn diagnosed_moves_for_plant<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    slot: &super::ProducerSlot<StreamSource>,
) {
    let lent = slot.source.lent;
    if cfg!(inf_canary_reply_stream_diagnosed_step_refreshes) {
        let _ = shared.store.borrow_mut().pull(lent, slot.owner());
    }
    if cfg!(inf_canary_reply_stream_diagnosed_next_is_demand) {
        with_holds(shared, lent, |holds| holds.stream_asked(slot.owner()));
    }
}

/// A `Next` FABRIC-IN marked, served at the send (ADR-0229 D4): one chunk
/// emitted into `chunk` when the sources are whole; `Stale` when a step
/// served since ended its stream, and `None`, diagnosed, when one advanced
/// its sequence: a duplicate read in the same drain. Every step that makes
/// no chunk, its sources lost or its chunk one the codec refuses, ends the
/// stream `Released` in this step, so no consumer waits on an answer never
/// sent. The chunk, and the stream's end or abort, are the observer's events.
fn serve<'c, O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    stream: StreamId,
    sequence: u64,
    chunk: &'c mut Vec<u8>,
) -> Option<StreamResult<'c>> {
    let generation = OwnerGeneration::named(stream.owner_generation);
    let mut producer = shared.producer.streams();
    let Some(slot) =
        producer.step(generation).filter(|slot| slot.source.request_token == stream.request_token)
    else {
        return Some(StreamResult::Stale);
    };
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
            Some(store) if whole => slot.source.emit_chunk(&store, first, chunk),
            Some(_) | None => None,
        }
    };
    let bytes: &'c [u8] = chunk;
    let built = emitted.and_then(|last| {
        let built = Chunk::new(last, bytes);
        debug_assert!(built.is_ok(), "a step's chunk is one the codec carries");
        built.ok()
    });
    let (observer, keyspace, now) = (&shared.observer, &shared.store, shared.now.get());
    let Some(built) = built else {
        end(shared, &mut producer, generation);
        let abort = StreamEvent::Abort { stream };
        observer.stream(keyspace, RetainedStep::Pull, shared.cell, now, abort);
        return Some(StreamResult::Released(ReleaseCause::Capacity));
    };
    slot.advance();
    let chunk = StreamEvent::Chunk { stream, bytes };
    observer.stream(keyspace, RetainedStep::Pull, shared.cell, now, chunk);
    if built.last() {
        end(shared, &mut producer, generation);
        let last = StreamEvent::End { stream };
        observer.stream(keyspace, RetainedStep::Last, shared.cell, now, last);
    }
    Some(StreamResult::Chunk(built))
}

/// A `Keep` FABRIC-IN marked, served at the send (ADR-0249 D9): the sources
/// read and the stream and every entry it holds stamped, as a `Next`'s serve
/// does before its chunk, and no byte emitted, so the sequence stands. A
/// source lost ends the stream here, its slot free before its reader's turn;
/// `Stale` and `None` as [`serve`] answers them.
fn keep<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    stream: StreamId,
    sequence: u64,
) -> Option<StreamResult<'static>> {
    let generation = OwnerGeneration::named(stream.owner_generation);
    let mut producer = shared.producer.streams();
    let Some(slot) =
        producer.step(generation).filter(|slot| slot.source.request_token == stream.request_token)
    else {
        return Some(StreamResult::Stale);
    };
    if slot.sequence() != sequence {
        producer.note_diagnosed();
        return None;
    }
    let pulled = shared.store.borrow_mut().keep(slot.source.lent, slot.owner());
    let (observer, keyspace, now) = (&shared.observer, &shared.store, shared.now.get());
    match pulled {
        Pulled::Sources => {
            observer.retained(keyspace, RetainedStep::Pull, shared.cell, now, false);
            Some(StreamResult::Kept)
        }
        Pulled::Released => {
            end(shared, &mut producer, generation);
            let abort = StreamEvent::Abort { stream };
            observer.stream(keyspace, RetainedStep::Pull, shared.cell, now, abort);
            Some(StreamResult::Released(ReleaseCause::Capacity))
        }
    }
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
    with_holds(shared, source.lent, |holds| holds.end_stream(owner));
}

/// The cell's hold table, reached through `lent`'s store: any store's lend
/// reaches it, so a named namespace dropped under its stream reaches it
/// through database 0.
fn with_holds<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    lent: Lent,
    act: impl FnOnce(&mut inf_store::CellHolds),
) {
    let mut keyspace = shared.store.borrow_mut();
    let lent = match lent {
        Lent::Named(ns) if keyspace.ns_store(ns).is_none() => Lent::Db(0),
        lent @ (Lent::Db(_) | Lent::Named(_) | Lent::Cell) => lent,
    };
    let Some(mut store) = lent_store(&mut keyspace, lent) else {
        debug_assert!(false, "a stream's store is a database or a standing namespace");
        return;
    };
    act(store.cell_mut().holds_mut());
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

#[cfg(test)]
mod tests {
    use core::num::NonZeroU64;

    use inf_fabric::{FabricToken, StreamId};

    use inf_fabric::{CellFabric, Mesh, MeshConfig, Op};
    use inf_foundation::{CellId, KeySlot};

    use super::{ProducerOut, StreamMark};
    use crate::plane::{FABRIC_DRAIN_MAX, stream_consumer::StreamWakes};

    /// Stages `slots` packed slots of `frames` frames each toward cell 0.
    fn stage(from: &mut CellFabric, slots: usize, frames: usize) {
        for _ in 0..slots {
            for _ in 0..frames {
                let token = from.next_token();
                let op = Op::Read { token, slot: KeySlot::of_key(b"k"), key: b"k" };
                from.send(CellId(0), &op).expect("a data credit");
            }
            from.flush();
        }
    }

    /// One drain at the plane's budget returns up to one chunk of packed
    /// slots past it, and FABRIC-IN keeps one answer and one wake a drained
    /// frame: each room holds the drain's frame bound, so neither grows
    /// under legal load. Slots of 8 frames bring the drain to 1,016, a
    /// chunk under the budget; the next chunk is 8 slots of 64 frames.
    #[test]
    fn a_drains_room_holds_its_frames_past_the_budget() {
        let mesh = MeshConfig { ring_capacity: 4096, data_credits: 2040, progress_credits: 1 };
        let mut cells = Mesh::new(2, mesh);
        let mut from = cells.pop().expect("cell 1");
        let mut into = cells.pop().expect("cell 0");
        stage(&mut from, 120, 8);
        stage(&mut from, 8, 7);
        stage(&mut from, 8, 64);
        let drained = into.drain(FABRIC_DRAIN_MAX, |_, _| {});
        assert!(drained > FABRIC_DRAIN_MAX, "the drain passes its budget: {drained}");
        let answers = ProducerOut::for_drain().answers.capacity();
        assert!(drained <= answers, "{drained} answers past the room of {answers}");
        let (pumps, owed) = StreamWakes::for_drain().room();
        assert!(drained <= pumps, "{drained} pump wakes past their room of {pumps}");
        assert!(drained <= owed, "{drained} owed steps past their room of {owed}");
        // The chunk begun eight frames under the budget is the worst case,
        // and the rooms are exactly that.
        assert_eq!(drained, crate::plane::FABRIC_DRAIN_FRAMES_MAX, "the bound is reached");
    }

    /// The drain's four rooms as the idle bill names them, one entry a
    /// frame, `FABRIC_DRAIN_FRAMES_MAX` entries each: a producer's answer,
    /// a pump's `TaskId` and a grant's `CellId`, and the capped streams'
    /// room, at the build's sizes.
    #[test]
    fn the_drains_rooms_hold_entries_of_the_builds_sizes() {
        use std::mem::size_of;
        let entries = crate::plane::FABRIC_DRAIN_FRAMES_MAX;
        assert_eq!(entries, 1_528, "1,024 frames of budget and 8 × 63 past it");
        assert_eq!(size_of::<super::StepAnswer>(), 40, "a producer's answer");
        assert_eq!(size_of::<inf_runtime::TaskId>(), 24, "a pump wake");
        assert_eq!(size_of::<CellId>(), 2, "a grant");
        let opened = size_of::<(CellId, crate::plane::credit::StepRoute)>();
        assert_eq!(opened, 16, "an opened stream's first step");
        // And the S streams a cap may end in one open, noted at the build.
        assert_eq!(size_of::<StreamId>(), 16, "a capped stream");
    }

    /// The streams a cap ends in one open, at most S, are noted in room the
    /// build reserved (ADR-0229 D3, D9: the producer allocates nothing after
    /// the cell's boot), and the walk that hands them to the observer
    /// clears that room and keeps it: an open that caps streams, the first
    /// or a later one, allocates nothing.
    #[test]
    fn the_capped_streams_are_noted_in_room_the_build_reserved() {
        const S: u32 = 4;
        let mark = StreamMark::build(S).expect("S slots");
        let reserved = mark.capped.borrow().capacity();
        assert!(reserved >= S as usize, "S entries reserved at the build, not {reserved}");
        let base = mark.capped.borrow().as_ptr();
        for round in 0..2u64 {
            let streams: Vec<StreamId> = (1..=u64::from(S))
                .map(|word| StreamId {
                    request_token: FabricToken(round),
                    owner_generation: NonZeroU64::new(word).expect("nonzero"),
                })
                .collect();
            mark.capped.borrow_mut().extend_from_slice(&streams);
            let mut seen = Vec::new();
            mark.drain_capped(|stream| seen.push(stream));
            assert_eq!(seen, streams, "round {round}: every capped stream, in its order");
            assert!(mark.capped.borrow().is_empty(), "round {round}: none left");
            let kept = mark.capped.borrow().as_ptr() == base;
            assert!(kept, "round {round}: the reservation is kept");
        }
    }
}
