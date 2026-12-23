//! A connection's reader (ADR-0229 D7): its parser, and the input that says where a received byte
//! goes. An open reader parses each buffer as it comes, with its queue's admit test before each
//! frame. A test that finds the queue at a high water stops it there: the unread bytes stay in the
//! parser's carry, the receive is disarmed, and the buffers the receive completed before the disarm
//! landed join a stash. The pump's pop that leaves the queue at both low waters makes the reader
//! Resuming and owes the cell a pass; the pass parses the carry, then the stash, before the inbox,
//! so every byte is parsed once, in the order received. The receive is armed again only when the
//! pass ran the stash out.

use super::*;
use crate::limits::CONN_RESUME_PASS_BYTES;

/// A connection's parser and its input: a field of every slot state that parses, so no state
/// parses without the input's say.
pub(in crate::plane) struct Reader {
    parser: ConnParser,
    input: Input,
}

/// Where a received byte goes.
enum Input {
    /// To the parser, a buffer at a time.
    Open,
    /// To the stash: the queue admitted no frame, and no receive is armed.
    Stopped(Stash),
    /// To the stash, whose bytes the cell's next pass parses.
    Resuming(Stash),
}

/// The bytes that arrived at a reader that was not open. Boxed, one small allocation a stop, so an
/// open reader, which every idle connection holds, pays a word for it and not the vector's three.
#[derive(Default)]
struct Stash(Box<Kept>);

/// A stash's bytes, oldest at `head`: appended at the end and read at the head, never moved; the
/// allocation goes when the reader opens.
#[derive(Default)]
struct Kept {
    bytes: Vec<u8>,
    head: usize,
}

impl Stash {
    fn len(&self) -> usize {
        self.0.bytes.len() - self.0.head
    }

    /// `data` joins the tail. Returns the bytes its growth moved: the vector doubles, so a stash
    /// moves under two bytes for each it keeps, and never grows past `bound`.
    fn append(&mut self, data: &[u8], bound: usize) -> Result<u64, StashRefusal> {
        let bytes = &mut self.0.bytes;
        let needed = bytes.len() + data.len();
        // Canary: the bound is never read.
        if needed > bound && !cfg!(inf_canary_stash_unbounded) {
            return Err(StashRefusal::PastBound);
        }
        let mut moved = 0;
        if needed > bytes.capacity() {
            let grown = needed.max((2 * bytes.capacity()).min(bound));
            let refused = inf_foundation::fault::fire(crate::fault::CONN_STASH_RESERVE_FAIL)
                || bytes.try_reserve_exact(grown - bytes.len()).is_err();
            if refused {
                return Err(StashRefusal::Allocator);
            }
            moved = bytes.len() as u64;
        }
        bytes.extend_from_slice(data);
        Ok(moved)
    }

    /// Canary: the read bytes leave the front at once, so every byte behind them moves.
    #[cfg(inf_canary_stash_drain_per_slice)]
    fn drain_front(&mut self) {
        let Kept { bytes, head } = &mut *self.0;
        bytes.drain(..core::mem::take(head));
    }

    /// The oldest `length` bytes, which leave the stash as they are lent.
    fn slice(&mut self, length: usize) -> &[u8] {
        let Kept { bytes, head } = &mut *self.0;
        let begin = *head;
        *head += length;
        &bytes[begin..*head]
    }
}

/// Why a stash took no more bytes: its connection closes, or its reader ends.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(in crate::plane) enum StashRefusal {
    /// More than its bound, the receive pool's bytes. Derived never: every buffer a stopped
    /// connection still receives was the pool's at its stop, and none is received again before the
    /// stash ran out.
    PastBound,
    /// The allocator refused its growth.
    Allocator,
}

/// Where a received buffer's bytes went.
pub(in crate::plane) enum Received<'r> {
    /// To this parser, which the caller feeds: the reader is open.
    Parse(&'r mut ConnParser),
    /// To the stash, whose growth moved this many bytes.
    Kept { moved_bytes: u64 },
    /// Nowhere: the stash took none of them.
    Refused(StashRefusal),
}

/// Which of a Resuming reader's bytes a visit feeds next: its carry once, then its stash.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(in crate::plane) enum ResumeAt {
    Carry,
    Stash,
}

/// A Resuming reader's next step in a pass.
pub(in crate::plane) enum ResumeFeed<'r> {
    /// Bytes for the parser: a slice of the stash, or none for the carry it holds.
    Feed(&'r mut ConnParser, &'r [u8]),
    /// The pass met its budget: the reader stays Resuming, its bytes kept.
    Cut,
    /// The carry is parsed and the stash ran out.
    RanOut,
}

/// One pass's spend of [`CONN_RESUME_PASS_BYTES`]. A slice counts its length, a carry its length
/// up to a buffer: a stop leaves at most a buffer unread, and a partial frame's prefix was counted
/// when its slices were fed. The first slice is never refused, so a carry at the budget cannot keep
/// a stash from moving.
#[derive(Default)]
pub(in crate::plane) struct ResumeSpend {
    /// The slots the pass visited, counted in the visit itself.
    pub(in crate::plane) visits: u64,
    fed_bytes: u64,
    sliced: bool,
}

impl ResumeSpend {
    /// The bytes the pass fed so far, as its budget counts them.
    pub(in crate::plane) fn fed_bytes(&self) -> u64 {
        self.fed_bytes
    }

    fn carry(&mut self, carry: usize, buffer_bytes: usize) -> bool {
        // Canary: the pass never tests its budget, so it feeds whole stashes.
        let admitted =
            self.fed_bytes < CONN_RESUME_PASS_BYTES || cfg!(inf_canary_resume_pass_unbudgeted);
        if admitted {
            self.fed_bytes += carry.min(buffer_bytes) as u64;
        }
        admitted
    }

    fn slice(&mut self, length: usize) -> bool {
        // Canary: the budget is tested before the first slice too, so a carry at it keeps the
        // stash from moving in every pass.
        let first = !self.sliced && !cfg!(inf_canary_resume_budget_refuses_first);
        let admitted = first
            || self.fed_bytes < CONN_RESUME_PASS_BYTES
            || cfg!(inf_canary_resume_pass_unbudgeted);
        if admitted {
            self.sliced = true;
            self.fed_bytes += length as u64;
        }
        admitted
    }
}

impl Reader {
    /// An admitted connection's reader, open.
    pub(super) fn new(parser: ConnParser) -> Reader {
        Reader { parser, input: Input::Open }
    }

    /// Whether every received byte was fed to the parser: a reader that is not open holds bytes of
    /// commands the client sent, so it is not idle and its end waits.
    pub(in crate::plane) fn is_open(&self) -> bool {
        match self.input {
            Input::Open => true,
            Input::Stopped(_) | Input::Resuming(_) => false,
        }
    }

    /// Whether the cell's pass has this reader to parse.
    pub(super) fn is_resuming(&self) -> bool {
        match self.input {
            Input::Resuming(_) => true,
            Input::Open | Input::Stopped(_) => false,
        }
    }

    /// The bytes the reader holds: the parser's carry and the stash.
    pub(in crate::plane) fn buffered(&self) -> usize {
        let stash = match &self.input {
            Input::Open => 0,
            Input::Stopped(stash) | Input::Resuming(stash) => stash.len(),
        };
        self.parser.buffered() + stash
    }

    /// The heap bytes the reader holds: the carry, and the stash's vector whole, since its read
    /// bytes stay until the reader opens.
    pub(super) fn state_bytes(&self) -> usize {
        let stash = match &self.input {
            Input::Open => 0,
            Input::Stopped(stash) | Input::Resuming(stash) => stash.0.bytes.capacity(),
        };
        self.parser.buffered() + stash
    }

    pub(in crate::plane) fn set_limits(&mut self, limits: ParserLimits) {
        self.parser.set_limits(limits);
    }

    /// A received buffer, by the input: to the parser at an open reader, else to the stash, which
    /// keeps `stash_bound` bytes at most, the bytes of the cell's receive pool.
    pub(in crate::plane) fn take(&mut self, data: &[u8], stash_bound: usize) -> Received<'_> {
        match &mut self.input {
            Input::Open => Received::Parse(&mut self.parser),
            // Canary: a stopped reader's buffer is parsed and queued.
            #[cfg(inf_canary_stopped_reader_parses)]
            Input::Stopped(_) => Received::Parse(&mut self.parser),
            // Canary: a stopped reader's buffer joins the parser's carry, unparsed.
            #[cfg(inf_canary_stopped_feeds_carry)]
            Input::Stopped(_) => {
                drop(self.parser.feed(data));
                Received::Kept { moved_bytes: 0 }
            }
            // Canary: a buffer of a resuming reader is parsed before its stash.
            #[cfg(inf_canary_resume_after_inbox)]
            Input::Resuming(_) => Received::Parse(&mut self.parser),
            Input::Stopped(stash) | Input::Resuming(stash) => match stash.append(data, stash_bound)
            {
                Ok(moved_bytes) => Received::Kept { moved_bytes },
                Err(refusal) => Received::Refused(refusal),
            },
        }
    }

    /// The stash's bytes, for its high water.
    pub(in crate::plane) fn stash_bytes(&self) -> usize {
        self.buffered() - self.parser.buffered()
    }

    /// The next step of a visit at `at`. A slice leaves the stash as it is lent: the parser
    /// consumes every byte it is fed, a partial or unread frame into its carry.
    pub(in crate::plane) fn next_feed(
        &mut self,
        at: &mut ResumeAt,
        spend: &mut ResumeSpend,
        buffer_bytes: usize,
    ) -> ResumeFeed<'_> {
        let Reader { parser, input } = self;
        let stash = match input {
            Input::Resuming(stash) => stash,
            Input::Open | Input::Stopped(_) => return ResumeFeed::RanOut,
        };
        if *at == ResumeAt::Carry {
            if parser.buffered() > 0 && !spend.carry(parser.buffered(), buffer_bytes) {
                return ResumeFeed::Cut;
            }
            *at = ResumeAt::Stash;
            return ResumeFeed::Feed(parser, &[]);
        }
        let slice = stash.len().min(buffer_bytes);
        // Canary: the receive is armed once the carry is parsed, over the stash.
        if slice == 0 || cfg!(inf_canary_rearm_on_resume) {
            return ResumeFeed::RanOut;
        }
        if !spend.slice(slice) {
            return ResumeFeed::Cut;
        }
        #[cfg(inf_canary_stash_drain_per_slice)]
        stash.drain_front();
        ResumeFeed::Feed(parser, stash.slice(slice))
    }

    /// The queue admitted no frame: the reader stops, what its stash holds kept. Whether it was
    /// open, so its slot's receive is armed.
    pub(super) fn stop(&mut self) -> bool {
        match core::mem::replace(&mut self.input, Input::Open) {
            Input::Open => {
                self.input = Input::Stopped(Stash::default());
                true
            }
            Input::Stopped(stash) | Input::Resuming(stash) => {
                self.input = Input::Stopped(stash);
                false
            }
        }
    }

    /// The queue is at both its low waters: a stopped reader resumes. Whether it did, and so owes
    /// the cell a pass.
    pub(super) fn resume(&mut self) -> bool {
        match core::mem::replace(&mut self.input, Input::Open) {
            Input::Stopped(stash) => {
                self.input = Input::Resuming(stash);
                true
            }
            other @ (Input::Open | Input::Resuming(_)) => {
                self.input = other;
                false
            }
        }
    }

    /// The pass ran the reader's bytes out with its queue admitting: the reader is open.
    pub(super) fn ran_out(&mut self) {
        debug_assert_eq!(self.stash_bytes(), 0, "a receive armed over a stash");
        self.input = Input::Open;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A carry at the pass's budget, a partial frame a buffer of the budget's size left, never
    /// keeps the stash from moving: a pass's first slice is fed whatever the carry spent.
    #[test]
    fn a_carry_at_the_budget_leaves_the_first_slice() {
        let buffer_bytes = usize::try_from(CONN_RESUME_PASS_BYTES).expect("fits");
        let mut reader = Reader::new(ConnParser::new(ParserLimits::default()));
        let length = 4 * buffer_bytes;
        let mut partial = format!("*2\r\n$4\r\nECHO\r\n${length}\r\n").into_bytes();
        partial.resize(buffer_bytes, b'x');
        let Received::Parse(parser) = reader.take(&partial, 4 * buffer_bytes) else {
            panic!("an open reader parses");
        };
        assert!(parser.feed(&partial).next().is_none(), "engagement: a partial frame carried");
        assert!(reader.stop());
        for _ in 0..2 {
            let kept = matches!(reader.take(&partial, 4 * buffer_bytes), Received::Kept { .. });
            assert!(kept, "a stopped reader keeps the buffer");
        }
        assert!(reader.resume());
        let mut spend = ResumeSpend::default();
        let mut at = ResumeAt::Carry;
        for (feed, length) in [("carry", 0), ("first slice", buffer_bytes)] {
            let ResumeFeed::Feed(parser, data) =
                reader.next_feed(&mut at, &mut spend, buffer_bytes)
            else {
                panic!("resume-first-slice: the pass refused the {feed}");
            };
            assert_eq!(data.len(), length, "{feed}");
            assert!(parser.feed(data).next().is_none());
        }
        let cut = matches!(reader.next_feed(&mut at, &mut spend, buffer_bytes), ResumeFeed::Cut);
        assert!(cut, "the second slice waits for the next pass");
        assert_eq!(reader.stash_bytes(), buffer_bytes, "its bytes kept");
    }
    /// A slice is lent where its bytes were kept: the second lies a buffer past the first, so none
    /// behind the first moved to the front.
    #[test]
    fn a_slice_moves_no_byte_behind_it() {
        const BUFFER: usize = 4096;
        let mut reader = Reader::new(ConnParser::new(ParserLimits::default()));
        assert!(reader.stop());
        for _ in 0..3 {
            assert!(matches!(reader.take(&[b'x'; BUFFER], 1 << 20), Received::Kept { .. }));
        }
        assert!(reader.resume());
        let (mut at, mut spend) = (ResumeAt::Stash, ResumeSpend::default());
        let mut lent = || match reader.next_feed(&mut at, &mut spend, BUFFER) {
            ResumeFeed::Feed(_, slice) => slice.as_ptr().addr(),
            ResumeFeed::Cut | ResumeFeed::RanOut => panic!("engagement: a slice inside the budget"),
        };
        let (first, second) = (lent(), lent());
        assert_eq!(second, first + BUFFER, "stash-work: the bytes behind a slice moved");
    }
    /// A stash keeps its bound exactly and not a byte more, its growth clamped there.
    #[test]
    fn a_stash_keeps_its_bound_and_no_more() {
        const BUFFER: usize = 4096;
        let mut stash = Stash::default();
        let mut moved = 0;
        for _ in 0..5 {
            moved += stash.append(&[7; BUFFER], 5 * BUFFER).expect("inside the bound");
        }
        assert_eq!((stash.len(), stash.0.bytes.capacity()), (5 * BUFFER, 5 * BUFFER));
        assert!(moved < 2 * stash.len() as u64, "stash-work: {moved} B moved");
        let refused = stash.append(&[7], 5 * BUFFER);
        assert_eq!(refused, Err(StashRefusal::PastBound), "stash-bound: a byte past it is kept");
        assert_eq!(stash.len(), 5 * BUFFER);
    }
    /// The allocator's refusal of a stash's growth is an answer, and changes nothing it keeps; what
    /// a resumed reader's stash read already stays in its bytes held.
    #[test]
    fn a_refused_growth_keeps_what_the_stash_holds() {
        const BUFFER: usize = 4096;
        let mut reader = Reader::new(ConnParser::new(ParserLimits::default()));
        assert!(reader.stop());
        for _ in 0..2 {
            assert!(matches!(reader.take(&[b'x'; BUFFER], 1 << 20), Received::Kept { .. }));
        }
        inf_foundation::fault::arm(
            crate::fault::CONN_STASH_RESERVE_FAIL,
            inf_foundation::fault::FaultSpec::Always,
        );
        let refused = reader.take(&[b'x'; BUFFER], 1 << 20);
        assert!(matches!(refused, Received::Refused(StashRefusal::Allocator)));
        inf_foundation::fault::disarm(crate::fault::CONN_STASH_RESERVE_FAIL);
        assert_eq!((reader.buffered(), reader.state_bytes()), (2 * BUFFER, 2 * BUFFER));
        assert!(reader.resume());
        let (mut at, mut spend) = (ResumeAt::Stash, ResumeSpend::default());
        assert!(matches!(reader.next_feed(&mut at, &mut spend, BUFFER), ResumeFeed::Feed(..)));
        assert_eq!(reader.buffered(), BUFFER, "a slice left the unread bytes");
        assert_eq!(reader.state_bytes(), 2 * BUFFER, "state-bytes: its room is held still");
    }
}
