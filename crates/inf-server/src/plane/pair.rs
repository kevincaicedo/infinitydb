//! One directed pair's account at its origin: the bytes its ops hold in
//! flight (ADR-0249 D7), and the three lines where its sends wait (ADR-0255
//! D3).
//!
//! Each line's head goes while a general credit is free and its frame fits.
//! What more it asks, and who waits there:
//!
//! | Line | Its head asks for | Who waits there |
//! |---|---|---|
//! | `Fifo` | nothing more | a send no other line takes |
//! | `Reads` | a place among [`Bounds::may_wait_max`] | a tiered read, first of its connection |
//! | `Blobs` | under [`BLOB_WRITES_SENT_MAX`] in flight | a write whose arguments show a blob |
//!
//! A line grants its oldest waiter alone. A head its own bounds hold is passed
//! over, and of those that may go the one that has waited longest goes. One
//! thing more holds the younger sends of `Fifo` and `Reads`: a head of the two
//! that waits for the bytes they share, which a run of small frames would else
//! keep taken. The account wakes one waiter at a time: at a settled charge, and
//! at each step in which a waiter leaves its line or, woken, stays.

use inf_foundation::CellId;

use crate::limits::{
    BLOB_WRITES_SENT_MAX, FAN_RESERVE_PER_PEER, LINES_PER_PAIR, PAIR_BYTES_FRAMES,
    pipeline_credits_free_min,
};

/// Credits a general send needs free toward its peer: one for its point op,
/// and the publish fan's reserve left behind it. Canary: the last one is
/// enough, so a general send may take the reserve and a fan leg then finds
/// none.
pub(super) const GENERAL_CREDITS_NEEDED: u32 =
    if cfg!(inf_canary_reserve_unguarded) { 1 } else { FAN_RESERVE_PER_PEER + 1 };

/// What the origin asks of a general send, beside a credit and room for its
/// frame (ADR-0255 D3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum Pace {
    /// Nothing: its connection has no op un-replied at that owner, or its
    /// namespace has no extents.
    First,
    /// More than half of the pair's general credits free, at its stage and
    /// not before: its connection has an op un-replied there. At half or
    /// fewer it waits in no line of the pair, but for its connection's next
    /// reply.
    Follower,
    /// A place among the ops that may wait for an extent's bytes, followers
    /// with it: a first command that may read an extent. With none it waits in
    /// the pair's line of reads, which commands that ask for no such place
    /// pass while it is full, and only then.
    Read,
    /// A place among the blob writes in flight, and their share of the bytes.
    Blob,
    /// Both: a blob write behind its connection's own op.
    BlobFollower,
}

/// Every [`Pace`], in its index's order.
const PACES: usize = 5;

/// Where a send waits at its pair: three lines, each oldest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum Line {
    Fifo,
    Reads,
    Blobs,
}

impl Line {
    pub(super) const ALL: [Line; LINES_PER_PAIR as usize] = [Line::Fifo, Line::Reads, Line::Blobs];

    pub(super) const fn index(self) -> usize {
        self as usize
    }
}

impl Pace {
    pub(super) const fn line(self) -> Line {
        match self {
            Pace::First | Pace::Follower => Line::Fifo,
            Pace::Read => Line::Reads,
            Pace::Blob | Pace::BlobFollower => Line::Blobs,
        }
    }
}

/// Why a general send did not stage; nothing was staged or charged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Paced {
    /// No credit toward the peer beside the publish fan's reserve.
    NoCredit,
    /// Another send of the pair goes first: one ahead in its line, or the head
    /// of another line that may go and has waited longer.
    Behind,
    /// The frame's bytes do not fit the pair's account.
    Bytes,
    /// As many ops as may wait for an extent's bytes are in flight.
    Half,
    /// Half or fewer of the general credits are free, and the send is a
    /// follower: it waits for its connection's next reply, and leaves its line
    /// if it stood in one.
    Follows,
    /// [`BLOB_WRITES_SENT_MAX`] blob writes are in flight.
    BlobWrites,
}

/// What every pair of a cell measures a send against.
pub(super) struct Bounds {
    /// Free credits a send of each pace needs to stage beside no waiter with
    /// nothing more asked than its bytes; a blob write is never sent so.
    at_once: [u32; PACES],
    /// Free credits that leave more than half of the general window free.
    half: u32,
    /// Ops that may wait for an extent's bytes in flight at most: the half
    /// that a last follower may leave taken.
    may_wait_max: u32,
    /// `k × Fmax`, the capacity for general ops: set at the MAINTAIN that
    /// pushes the parser limits.
    capacity: u64,
}

impl Bounds {
    /// Over `data_credits` a directed pair.
    pub(super) fn new(data_credits: u32, capacity: u64) -> Bounds {
        let half = FAN_RESERVE_PER_PEER + pipeline_credits_free_min(data_credits);
        let at_once = [GENERAL_CREDITS_NEEDED, half, half, u32::MAX, u32::MAX];
        Bounds { at_once, half, may_wait_max: data_credits.saturating_sub(half) + 1, capacity }
    }

    pub(super) fn set_capacity(&mut self, capacity: u64) {
        self.capacity = capacity;
    }

    #[cfg(test)]
    pub(super) fn capacity(&self) -> u64 {
        self.capacity
    }

    /// Whether more than half of the general credits are free among `credits`.
    #[inline]
    pub(super) fn half_free(&self, credits: u32) -> bool {
        credits >= self.half
    }
}

/// What a waiting send asks its pair for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Asks {
    pub(super) pace: Pace,
    /// Its encoded frame.
    pub(super) bytes: u64,
}

/// A line's head: the oldest waiter, the only one that may stage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Head {
    /// No waiter holds it.
    Free,
    /// The oldest waiter was woken to take it and has not yet run. The others'
    /// heads wait for it to say what it asks for.
    Promoted,
    /// A waiter holds it, since its ticket: retrying, or parked.
    Taken { ticket: u64, asks: Asks },
}

/// The sends that wait in one line, its head among them.
#[derive(Clone, Copy)]
struct Waiters {
    count: u32,
    head: Head,
}

/// The head of one line of a pair, held: granted only by [`PairBytes::join`]
/// on a line whose head is free and by [`PairBytes::claim`] after a promotion,
/// and given back by [`PairBytes::leave_head`]. Neither `Clone` nor `Copy`,
/// and built only here, so a line has one at a time, and a send that does not
/// hold it stages as a fresh send, behind every waiter of its line.
#[derive(Debug)]
pub(super) struct PairHead {
    to: CellId,
    line: Line,
}

#[cfg(inf_canary_short_path_passes_the_line)]
impl PairHead {
    /// The plant's: a second token of the head of the line toward `to`.
    pub(super) fn forged_for_plant(to: CellId) -> PairHead {
        PairHead { to, line: Line::Fifo }
    }
}

/// A send's pair and its standing there.
#[derive(Clone, Copy, Debug)]
pub(super) enum Turn<'h> {
    /// It has not waited, toward this peer.
    Fresh(CellId),
    /// It holds the head of its line, the token naming the pair.
    Head(&'h PairHead),
}

impl Turn<'_> {
    /// The peer the send goes to.
    pub(super) fn to(self) -> CellId {
        match self {
            Turn::Fresh(to) => to,
            Turn::Head(head) => head.to,
        }
    }
}

/// The one waiter a pair wakes after a change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PairWake {
    /// The line's head, which retries.
    Head(Line),
    /// The line's oldest waiter, promoted to head.
    Promote(Line),
}

/// The lane a charge was taken from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Lane {
    General,
    /// A general op that may wait for an extent's bytes: a follower's, or a
    /// first read's.
    MayWait,
    /// A general op that is one of the blob writes in flight.
    Blob,
    Fan,
}

impl Lane {
    pub(super) fn of(pace: Pace) -> Lane {
        match pace {
            Pace::First => Lane::General,
            Pace::Follower | Pace::Read => Lane::MayWait,
            Pace::Blob | Pace::BlobFollower => Lane::Blob,
        }
    }
}

/// One directed pair's bytes in flight, as an origin, and its waiting sends.
pub(super) struct PairBytes {
    /// General ops' charges, the blob writes' among them: at most `k × Fmax`,
    /// or what a share that held nothing admitted past it.
    general: u64,
    /// The sends that wait, over the three lines.
    waiting: u32,
    /// The ops in flight that may wait for an extent's bytes.
    may_wait: u32,
    /// The blob writes in flight, and their charges.
    blobs: u32,
    blob: u64,
    /// The one fan leg's charge in flight, if any.
    fan: u64,
    /// A charge settled in the drain under way: the pair is in `due`.
    pub(super) due: bool,
    /// Tickets given: a later one has waited less.
    joined: u64,
    lines: [Waiters; Line::ALL.len()],
}

impl PairBytes {
    pub(super) const EMPTY: PairBytes = PairBytes {
        general: 0,
        waiting: 0,
        may_wait: 0,
        blobs: 0,
        blob: 0,
        fan: 0,
        due: false,
        joined: 0,
        lines: [Waiters { count: 0, head: Head::Free }; Line::ALL.len()],
    };

    // ---- the account ----

    pub(super) fn charge(&mut self, lane: Lane, bytes: u64) {
        match lane {
            Lane::General => self.general += bytes,
            Lane::MayWait => {
                self.general += bytes;
                self.may_wait += 1;
            }
            Lane::Blob => {
                self.general += bytes;
                self.blob += bytes;
                self.blobs += 1;
            }
            Lane::Fan => self.fan += bytes,
        }
    }

    pub(super) fn settle(&mut self, lane: Lane, bytes: u64) {
        let held = match lane {
            Lane::General | Lane::MayWait | Lane::Blob => &mut self.general,
            Lane::Fan => &mut self.fan,
        };
        debug_assert!(*held >= bytes, "a pair settles no more than it was charged");
        *held -= bytes;
        match lane {
            Lane::MayWait => {
                debug_assert!(self.may_wait > 0, "an op in flight that may wait is counted");
                self.may_wait -= 1;
            }
            Lane::Blob => {
                debug_assert!(self.blobs > 0, "a blob write in flight is counted");
                self.blob -= bytes;
                self.blobs -= 1;
            }
            Lane::General | Lane::Fan => {}
        }
    }

    /// The bytes in flight, both lanes.
    pub(super) fn in_flight(&self) -> u64 {
        self.general + self.fan
    }

    pub(super) fn fan_bytes(&self) -> u64 {
        self.fan
    }

    pub(super) fn waiting(&self) -> u32 {
        self.waiting
    }

    /// The sends that wait in one line, its head among them.
    pub(super) fn waiting_in(&self, line: Line) -> u32 {
        self.lines[line.index()].count
    }

    // ---- who may go ----

    /// Whether a send that asks for `asks` stages now, with `credits` free
    /// toward the peer.
    ///
    /// # Errors
    /// [`Paced`]: why it waits.
    #[inline]
    pub(super) fn admits(
        &self,
        turn: Turn<'_>,
        asks: Asks,
        credits: u32,
        bounds: &Bounds,
    ) -> Result<(), Paced> {
        // One rule for the send that meets nobody: the lines and the shares
        // are read where a send waits, and for a blob write.
        let fits = self.general == 0
            || self.general.checked_add(asks.bytes).is_some_and(|sum| sum <= bounds.capacity);
        if self.waiting == 0 && credits >= bounds.at_once[asks.pace as usize] && fits {
            return Ok(());
        }
        self.admits_beside(turn, asks, credits, bounds)
    }

    /// [`admits`](Self::admits) where another send waits, a bound is met or a
    /// blob write goes.
    #[cold]
    #[inline(never)]
    fn admits_beside(
        &self,
        turn: Turn<'_>,
        asks: Asks,
        credits: u32,
        bounds: &Bounds,
    ) -> Result<(), Paced> {
        self.within_bounds(asks, credits, bounds)?;
        let line = &self.lines[asks.pace.line().index()];
        let since = match (turn, line.head) {
            (Turn::Head(_), Head::Taken { ticket, .. }) => Some(ticket),
            // Canary: a fresh send passes the waiters ahead of it.
            (Turn::Fresh(_), _) if line.count == 0 || cfg!(inf_canary_pair_fifo_bypassed) => None,
            (Turn::Fresh(_) | Turn::Head(_), _) => return Err(Paced::Behind),
        };
        let own = asks.pace.line();
        let goes_first = |other: Line| match self.lines[other.index()].head {
            Head::Free => false,
            Head::Promoted => true,
            Head::Taken { ticket, .. } => {
                since.is_none_or(|since| ticket < since) && self.head_goes(other, credits, bounds)
            }
        };
        if self.behind_the_bytes(own, since, credits, bounds)
            || Line::ALL.into_iter().any(|other| other != own && goes_first(other))
        {
            return Err(Paced::Behind);
        }
        Ok(())
    }

    /// Whether a line's head may go: its own bounds let it, and no older one
    /// waits for the bytes it would take.
    fn head_goes(&self, line: Line, credits: u32, bounds: &Bounds) -> bool {
        match self.lines[line.index()].head {
            Head::Free | Head::Promoted => false,
            Head::Taken { ticket, asks } => {
                self.within_bounds(asks, credits, bounds).is_ok()
                    && !self.behind_the_bytes(line, Some(ticket), credits, bounds)
            }
        }
    }

    /// Whether a head of the other line that holds the same side of the bytes
    /// waits for them, longer than a send of `line` that joined at `since` or
    /// has not waited: small frames that passed it would keep them taken.
    fn behind_the_bytes(
        &self,
        line: Line,
        since: Option<u64>,
        credits: u32,
        bounds: &Bounds,
    ) -> bool {
        let other = match line {
            Line::Fifo => Line::Reads,
            Line::Reads => Line::Fifo,
            Line::Blobs => return false,
        };
        let Head::Taken { ticket, asks } = self.lines[other.index()].head else { return false };
        since.is_none_or(|since| ticket < since)
            && match self.within_bounds(asks, credits, bounds) {
                // A blob write's stage may take the half while a follower's
                // head waits so, and wakes nobody: the next charge that
                // settles sends that head out of its line, and until then it
                // holds back what it held.
                Err(Paced::Bytes | Paced::Follows) => true,
                Ok(()) | Err(Paced::NoCredit | Paced::Behind | Paced::Half | Paced::BlobWrites) => {
                    false
                }
            }
    }

    /// Whether the bounds of a send's own pace let it go, whoever else waits.
    fn within_bounds(&self, asks: Asks, credits: u32, bounds: &Bounds) -> Result<(), Paced> {
        let half_free = bounds.half_free(credits);
        match asks.pace {
            Pace::Follower | Pace::BlobFollower if !half_free => return Err(Paced::Follows),
            Pace::First | Pace::Read | Pace::Blob if credits < GENERAL_CREDITS_NEEDED => {
                return Err(Paced::NoCredit);
            }
            // Counted, and not asked of the free credits: a crowd of commands
            // that wait for no extent may hold more than half for good.
            Pace::Read if self.may_wait >= bounds.may_wait_max => return Err(Paced::Half),
            // Canary: the list asks for no place among those in flight.
            Pace::Blob | Pace::BlobFollower
                if self.blobs >= BLOB_WRITES_SENT_MAX && !cfg!(inf_canary_blob_list_uncounted) =>
            {
                return Err(Paced::BlobWrites);
            }
            Pace::First | Pace::Follower | Pace::Read | Pace::Blob | Pace::BlobFollower => {}
        }
        // Canaries: an op stages with no room for its bytes, uncharged
        // (`pair_uncharged`) or charged (`pair_fit_ignored`), so the pair's
        // gauge passes its bound.
        let planted = cfg!(inf_canary_pair_uncharged) || cfg!(inf_canary_pair_fit_ignored);
        if planted || self.fits(asks, bounds) { Ok(()) } else { Err(Paced::Bytes) }
    }

    /// Whether a frame fits its side's part of the bytes. A share is one
    /// `Fmax` of the pair's two. The blob writes hold one at most; the other
    /// ops hold theirs, and what else is free while no blob write waits, so
    /// neither side waits for the other's bytes. A side that holds nothing
    /// admits any one frame: one parsed before `proto-max-bulk-len` was
    /// lowered keeps its size and still goes out.
    fn fits(&self, asks: Asks, bounds: &Bounds) -> bool {
        let share = bounds.capacity / PAIR_BYTES_FRAMES;
        let others = self.general - self.blob;
        let whole = self.general.saturating_add(asks.bytes) <= bounds.capacity;
        let in_share = |held: u64| held == 0 || held.saturating_add(asks.bytes) <= share;
        match asks.pace.line() {
            Line::Blobs => in_share(self.blob) && (others <= share || whole),
            // Canary: the other ops take the list's share while it waits.
            Line::Fifo | Line::Reads
                if self.lines[Line::Blobs.index()].count > 0
                    && !cfg!(inf_canary_blob_share_taken) =>
            {
                in_share(others)
            }
            Line::Fifo | Line::Reads => in_share(others) || whole,
        }
    }

    // ---- the lines ----

    /// A send refused at its turn takes a place in its line: its ticket, and
    /// the head's token when no waiter holds it.
    pub(super) fn join(&mut self, to: CellId, asks: Asks) -> (u64, Option<PairHead>) {
        self.joined += 1;
        let (ticket, line) = (self.joined, asks.pace.line());
        self.waiting += 1;
        let waiters = &mut self.lines[line.index()];
        waiters.count += 1;
        if waiters.head != Head::Free {
            return (ticket, None);
        }
        waiters.head = Head::Taken { ticket, asks };
        (ticket, Some(PairHead { to, line }))
    }

    /// A waiter woken behind the head claims the head it was promoted to, its
    /// token; a wake with no promotion claims nothing.
    pub(super) fn claim(&mut self, to: CellId, ticket: u64, asks: Asks) -> Option<PairHead> {
        let line = asks.pace.line();
        let waiters = &mut self.lines[line.index()];
        if waiters.head != Head::Promoted {
            return None;
        }
        waiters.head = Head::Taken { ticket, asks };
        Some(PairHead { to, line })
    }

    /// The head leaves its line, staged, refused or dropped, giving its token
    /// back. Its leaving promotes the next of its line; with none, it may let
    /// another line's head go.
    #[must_use]
    pub(super) fn leave_head(
        &mut self,
        PairHead { line, .. }: PairHead,
        credits: u32,
        bounds: &Bounds,
    ) -> Option<PairWake> {
        let waiters = &mut self.lines[line.index()];
        debug_assert!(waiters.count > 0, "a waiter leaves a line it joined");
        debug_assert!(matches!(waiters.head, Head::Taken { .. }), "the head leaves what it holds");
        waiters.count -= 1;
        self.waiting -= 1;
        if waiters.count > 0 {
            waiters.head = Head::Promoted;
            return Some(PairWake::Promote(line));
        }
        waiters.head = Head::Free;
        self.next(credits, bounds)
    }

    /// A waiter behind the head of `line` leaves it, refused or dropped. A
    /// promoted waiter dropped before its claim passes its wake on (the wait
    /// list's baton); with no waiter left to take it, the head is free again.
    #[must_use]
    pub(super) fn leave_behind(
        &mut self,
        line: Line,
        credits: u32,
        bounds: &Bounds,
    ) -> Option<PairWake> {
        let waiters = &mut self.lines[line.index()];
        debug_assert!(waiters.count > 0, "a waiter leaves a line it joined");
        waiters.count -= 1;
        self.waiting -= 1;
        if waiters.count > 0 || waiters.head != Head::Promoted {
            return None;
        }
        waiters.head = Head::Free;
        self.next(credits, bounds)
    }

    /// The waiter to wake now: of the heads that may go, the one that has
    /// waited longest. None while a promoted waiter is on its way, which asks
    /// this again once it has run, whether it went or stays.
    #[must_use]
    pub(super) fn next(&self, credits: u32, bounds: &Bounds) -> Option<PairWake> {
        if self.waiting == 0 || self.lines.iter().any(|line| line.head == Head::Promoted) {
            return None;
        }
        let goes = |line: Line| match self.lines[line.index()].head {
            Head::Free | Head::Promoted => None,
            // A follower past its half goes too: out of its line.
            Head::Taken { ticket, asks } => (self.head_goes(line, credits, bounds)
                || self.within_bounds(asks, credits, bounds) == Err(Paced::Follows))
            .then_some((ticket, line)),
        };
        let oldest = Line::ALL.into_iter().filter_map(goes).min_by_key(|&(ticket, _)| ticket);
        oldest.map(|(_, line)| PairWake::Head(line))
    }
}

#[cfg(test)]
mod tests {
    use inf_foundation::rng::{Entropy, SplitMix64};

    use super::*;

    const PEER: CellId = CellId(1);
    const FMAX: u64 = 1_000;
    /// A mesh of 1,024 data credits: the free credits at which half of the
    /// general window is taken, and one more.
    const HALF: u32 = 512;
    const OVER_HALF: u32 = HALF + 1;

    fn bounds() -> Bounds {
        Bounds::new(1_024, PAIR_BYTES_FRAMES * FMAX)
    }

    fn asks(pace: Pace, bytes: u64) -> Asks {
        Asks { pace, bytes }
    }

    fn fresh(pair: &PairBytes, asks: Asks, credits: u32) -> Result<(), Paced> {
        pair.admits(Turn::Fresh(PEER), asks, credits, &bounds())
    }

    /// The free half (ADR-0255 D3): with exactly half of the general credits
    /// free, and the others with ops that may wait for an extent, a follower
    /// and a read of a value wait, each its own way, and a first command and a
    /// blob write go; with one more free all go.
    #[test]
    fn a_follower_and_a_first_read_ask_for_more_than_half() {
        let mut pair = PairBytes::EMPTY;
        for _ in 0..HALF - 1 {
            pair.charge(Lane::MayWait, 0);
        }
        for (pace, at_half) in [
            (Pace::First, Ok(())),
            (Pace::Follower, Err(Paced::Follows)),
            (Pace::Read, Err(Paced::Half)),
            (Pace::Blob, Ok(())),
            (Pace::BlobFollower, Err(Paced::Follows)),
        ] {
            assert_eq!(fresh(&pair, asks(pace, 1), OVER_HALF), Ok(()), "{pace:?} over half");
            pair.charge(Lane::MayWait, 0);
            assert_eq!(fresh(&pair, asks(pace, 1), HALF), at_half, "{pace:?} at half");
            pair.settle(Lane::MayWait, 0);
        }
        assert_eq!(fresh(&pair, asks(Pace::First, 1), 1), Err(Paced::NoCredit), "the fan's own");
        assert_eq!(fresh(&pair, asks(Pace::Blob, 1), 1), Err(Paced::NoCredit), "the fan's own");
    }

    /// A first read beside a crowd that asks for nothing and keeps every credit
    /// taken: it goes at the first one free after those ahead of it, though
    /// more than half never are.
    #[test]
    fn a_first_read_waits_for_no_crowd_of_first_commands() {
        let (mut pair, bounds) = (PairBytes::EMPTY, bounds());
        let (first, read) = (asks(Pace::First, 1), asks(Pace::Read, 1));
        for _ in GENERAL_CREDITS_NEEDED..=1_023 {
            pair.charge(Lane::General, 1);
        }
        let (_, ahead) = pair.join(PEER, first);
        let (_, reads) = pair.join(PEER, read);
        let (late, _) = pair.join(PEER, first);
        pair.settle(Lane::General, 1);
        let free = GENERAL_CREDITS_NEEDED;
        assert_eq!(pair.next(free, &bounds), Some(PairWake::Head(Line::Fifo)), "the oldest");
        let ahead = ahead.expect("the first waiter of its line");
        assert_eq!(pair.admits(Turn::Head(&ahead), first, free, &bounds), Ok(()));
        pair.charge(Lane::General, 1);
        let promoted = pair.leave_head(ahead, free - 1, &bounds);
        assert_eq!(promoted, Some(PairWake::Promote(Line::Fifo)));
        let behind = pair.claim(PEER, late, first).expect("promoted");
        pair.settle(Lane::General, 1);
        assert_eq!(pair.next(free, &bounds), Some(PairWake::Head(Line::Reads)), "read-starved");
        assert_eq!(
            pair.admits(Turn::Head(&behind), first, free, &bounds),
            Err(Paced::Behind),
            "a later command passed it"
        );
        let reads = reads.expect("the first waiter of its line");
        assert_eq!(pair.admits(Turn::Head(&reads), read, free, &bounds), Ok(()));
    }

    /// The list's two bounds: 128 writes in flight, and one `Fmax` of their
    /// bytes, or one frame of any size.
    #[test]
    fn blob_writes_hold_their_count_and_their_share() {
        let mut pair = PairBytes::EMPTY;
        let write = asks(Pace::Blob, 1);
        for _ in 0..BLOB_WRITES_SENT_MAX {
            assert_eq!(fresh(&pair, write, OVER_HALF), Ok(()));
            pair.charge(Lane::Blob, 1);
        }
        assert_eq!(fresh(&pair, write, OVER_HALF), Err(Paced::BlobWrites));
        assert_eq!(fresh(&pair, asks(Pace::First, 1), OVER_HALF), Ok(()), "not a list's bound");
        pair.settle(Lane::Blob, 1);
        assert_eq!(fresh(&pair, write, OVER_HALF), Ok(()));

        let mut pair = PairBytes::EMPTY;
        assert_eq!(fresh(&pair, asks(Pace::Blob, 5 * FMAX), OVER_HALF), Ok(()), "an empty share");
        pair.charge(Lane::Blob, FMAX);
        assert_eq!(fresh(&pair, write, OVER_HALF), Err(Paced::Bytes), "past its share");
        let rest = asks(Pace::First, FMAX);
        assert_eq!(fresh(&pair, rest, OVER_HALF), Ok(()), "the others' share is theirs");
    }

    /// While the list holds a waiter the other frames keep one share, so the
    /// write at its head finds the other one empty as they drain; and with no
    /// waiter there they take both.
    #[test]
    fn a_waiting_blob_write_keeps_the_other_frames_to_one_share() {
        let mut pair = PairBytes::EMPTY;
        pair.charge(Lane::General, FMAX);
        pair.charge(Lane::General, FMAX);
        let write = asks(Pace::Blob, FMAX);
        assert_eq!(fresh(&pair, write, OVER_HALF), Err(Paced::Bytes));
        let (_, head) = pair.join(PEER, write);
        pair.settle(Lane::General, FMAX);
        let frame = asks(Pace::First, 1);
        assert_eq!(fresh(&pair, frame, OVER_HALF), Err(Paced::Bytes), "past the one share");
        let wakes_it = Some(PairWake::Head(Line::Blobs));
        assert_eq!(pair.next(OVER_HALF, &bounds()), wakes_it);
        let head = head.expect("the first waiter holds the head");
        assert_eq!(pair.admits(Turn::Head(&head), write, OVER_HALF, &bounds()), Ok(()));
        pair.charge(Lane::Blob, FMAX);
        assert_eq!(pair.leave_head(head, OVER_HALF, &bounds()), None);
        pair.settle(Lane::Blob, FMAX);
        assert_eq!(fresh(&pair, frame, OVER_HALF), Ok(()), "both shares again");
    }

    /// A 2 MiB blob write beside 64 connections that keep a 1 MiB `SET` each to
    /// a memory namespace of the same owner, over the shipped bound, one reply
    /// at a time: it is sent before each frame that was in flight as it came
    /// has had its reply. With the list's share open to the others, each reply
    /// lets one of them in and 2 MiB are never free.
    #[test]
    fn a_blob_write_waits_for_one_reply_of_each_frame_ahead() {
        const MIB: u64 = 1 << 20;
        let fmax =
            crate::limits::frame_bytes_max(inf_wire::ParserLimits::default().max_frame_bytes);
        let bounds = Bounds::new(1_024, PAIR_BYTES_FRAMES * fmax);
        let (mut pair, frame) = (PairBytes::EMPTY, asks(Pace::First, MIB + 64));
        let mut ahead = 0;
        while pair.admits(Turn::Fresh(PEER), frame, OVER_HALF, &bounds).is_ok() {
            pair.charge(Lane::General, frame.bytes);
            ahead += 1;
        }
        let mut waiters = vec![pair.join(PEER, frame)];
        waiters.extend((ahead + 1..64).map(|_| pair.join(PEER, frame)));
        let write = asks(Pace::Blob, 2 * MIB);
        assert_eq!(pair.admits(Turn::Fresh(PEER), write, OVER_HALF, &bounds), Err(Paced::Bytes));
        let head = pair.join(PEER, write).1.expect("the first waiter holds the head");
        for reply in 1..=ahead {
            pair.settle(Lane::General, frame.bytes);
            // Its sender sends the next one, behind those that wait.
            waiters.push(pair.join(PEER, frame));
            let mut wake = pair.next(OVER_HALF, &bounds);
            while let Some(named) = wake {
                let (PairWake::Head(Line::Fifo) | PairWake::Promote(Line::Fifo)) = named else {
                    let turn = Turn::Head(&head);
                    assert_eq!(pair.admits(turn, write, OVER_HALF, &bounds), Ok(()));
                    assert!(reply <= ahead);
                    return;
                };
                let (ticket, held) = waiters.remove(0);
                let token = held.or_else(|| pair.claim(PEER, ticket, frame));
                let token = token.expect("a head, or promoted to one");
                wake = match pair.admits(Turn::Head(&token), frame, OVER_HALF, &bounds) {
                    Ok(()) => {
                        pair.charge(Lane::General, frame.bytes);
                        pair.leave_head(token, OVER_HALF, &bounds)
                    }
                    Err(_) => {
                        waiters.insert(0, (ticket, Some(token)));
                        pair.next(OVER_HALF, &bounds)
                    }
                };
            }
        }
        panic!("blob-share-taken: not sent after {ahead} replies, one of each frame ahead of it");
    }

    /// A frame of a whole share waits at the head of one line of the other
    /// ops, small ones of their other line in flight. Each reply lets their
    /// next one in, so the bytes it waits for are free only if no younger send
    /// of its side passes it: it goes within one reply of each frame ahead,
    /// beside a blob list that never empties and beside none.
    #[test]
    fn a_frame_its_own_sides_bytes_hold_is_passed_by_no_younger_send_of_it() {
        for (large, small) in [(Pace::First, Pace::Read), (Pace::Read, Pace::First)] {
            for listed in [true, false] {
                let (mut pair, bounds) = (PairBytes::EMPTY, bounds());
                let _listed = listed.then(|| {
                    pair.charge(Lane::Blob, FMAX);
                    pair.join(PEER, asks(Pace::Blob, FMAX))
                });
                let (frame, next) = (asks(large, FMAX), asks(small, FMAX / 10));
                let ahead = if listed { 10 } else { 12 };
                for _ in 0..ahead {
                    assert_eq!(fresh(&pair, next, OVER_HALF), Ok(()));
                    pair.charge(Lane::of(small), next.bytes);
                }
                assert_eq!(fresh(&pair, frame, OVER_HALF), Err(Paced::Bytes), "VACUOUS: it fits");
                let head = pair.join(PEER, frame).1.expect("a free line");
                let mut younger = None;
                let gone = (1..=ahead).find(|_| {
                    pair.settle(Lane::of(small), next.bytes);
                    let wake = pair.next(OVER_HALF, &bounds);
                    if wake == Some(PairWake::Head(large.line())) {
                        return true;
                    }
                    assert_eq!(wake, None, "own-side-starved: a younger send is woken past it");
                    if fresh(&pair, next, OVER_HALF).is_ok() {
                        pair.charge(Lane::of(small), next.bytes);
                    } else {
                        younger = pair.join(PEER, next).1.or(younger.take());
                    }
                    false
                });
                let replies = gone.unwrap_or_else(|| {
                    panic!("own-side-starved: {large:?} not sent after {ahead} replies, {listed}")
                });
                assert!(replies > 1, "VACUOUS: no small send came while it waited");
                let turn = Turn::Head(&head);
                assert_eq!(pair.admits(turn, frame, OVER_HALF, &bounds), Ok(()));
                pair.charge(Lane::of(large), FMAX);
                let _ = pair.leave_head(head, OVER_HALF, &bounds);
                assert!(younger.is_some(), "the first of them waits at its line's head");
            }
        }
    }

    /// Two heads that may both go: the one that has waited longer does, and a
    /// fresh send of a third line goes behind it. A head held by its own
    /// bounds is passed over.
    #[test]
    fn the_older_of_two_heads_goes_first_and_a_held_one_is_passed_over() {
        let mut pair = PairBytes::EMPTY;
        (1..HALF).for_each(|_| pair.charge(Lane::MayWait, 0));
        let (read, frame, write) = (asks(Pace::Read, 1), asks(Pace::First, 1), asks(Pace::Blob, 1));
        let (_, older) = pair.join(PEER, read);
        let (_, younger) = pair.join(PEER, frame);
        let (older, younger) = (older.expect("a free line"), younger.expect("a free line"));
        assert_eq!(pair.next(OVER_HALF, &bounds()), Some(PairWake::Head(Line::Reads)));
        let turn = Turn::Head(&younger);
        assert_eq!(pair.admits(turn, frame, OVER_HALF, &bounds()), Err(Paced::Behind));
        assert_eq!(fresh(&pair, write, OVER_HALF), Err(Paced::Behind));
        // With no place left among those that may wait the read is held, and
        // the younger head goes over it.
        pair.charge(Lane::MayWait, 0);
        assert_eq!(pair.next(HALF, &bounds()), Some(PairWake::Head(Line::Fifo)));
        assert_eq!(pair.admits(Turn::Head(&younger), frame, HALF, &bounds()), Ok(()));
        pair.settle(Lane::MayWait, 0);
        assert_eq!(
            pair.leave_head(younger, OVER_HALF, &bounds()),
            Some(PairWake::Head(Line::Reads))
        );
        assert_eq!(pair.leave_head(older, OVER_HALF, &bounds()), None);
        assert_eq!(pair.waiting(), 0);
    }

    /// A waiter promoted to its line's head keeps the age it joined with: one
    /// that joined another line after it, and was a head all along, goes after.
    #[test]
    fn a_promoted_waiter_keeps_its_age() {
        let mut pair = PairBytes::EMPTY;
        let (frame, write) = (asks(Pace::First, 1), asks(Pace::Blob, 1));
        let (_, head) = pair.join(PEER, frame);
        let (second, _) = pair.join(PEER, frame);
        let (_, younger) = pair.join(PEER, write);
        let (head, younger) = (head.expect("a free line"), younger.expect("a free line"));
        let left = pair.leave_head(head, OVER_HALF, &bounds());
        assert_eq!(left, Some(PairWake::Promote(Line::Fifo)), "the oldest is behind it");
        let promoted = pair.claim(PEER, second, frame).expect("promoted");
        assert_eq!(pair.next(OVER_HALF, &bounds()), Some(PairWake::Head(Line::Fifo)), "age-lost");
        let turn = Turn::Head(&younger);
        assert_eq!(pair.admits(turn, write, OVER_HALF, &bounds()), Err(Paced::Behind), "age-lost");
        assert_eq!(pair.admits(Turn::Head(&promoted), frame, OVER_HALF, &bounds()), Ok(()));
    }

    /// A follower that came to its line's head finds half taken: it is woken
    /// to leave the line, and it holds no other head up.
    #[test]
    fn a_follower_at_its_head_past_the_half_is_woken_to_leave() {
        let mut pair = PairBytes::EMPTY;
        let (follower, write) = (asks(Pace::Follower, 1), asks(Pace::Blob, 1));
        let (_, head) = pair.join(PEER, follower);
        let head = head.expect("a free line");
        assert_eq!(pair.next(HALF, &bounds()), Some(PairWake::Head(Line::Fifo)));
        let turn = Turn::Head(&head);
        assert_eq!(pair.admits(turn, follower, HALF, &bounds()), Err(Paced::Follows));
        assert_eq!(fresh(&pair, write, HALF), Ok(()), "it goes nowhere, so it is not first");
        assert_eq!(pair.leave_head(head, HALF, &bounds()), None);
    }

    /// One send of the seeded walk below.
    struct Send {
        asks: Asks,
        ticket: u64,
        head: Option<PairHead>,
        /// Parked, and named by no wake since.
        parked: bool,
    }

    /// The account under a seeded schedule: sends of every pace arrive, are
    /// dropped as they wait, run when woken, and settle, in any order. No step
    /// passes a bound of the pair, none leaves a head that may go with nobody
    /// woken, and once the arrivals end each send that waited has gone.
    #[test]
    fn no_bound_is_passed_and_no_waiter_is_stranded() {
        // A mesh of 9 data credits: 8 general ones, and the half at 5.
        const CREDITS: u32 = 9;
        for seed in 0..400u64 {
            let bounds = Bounds::new(CREDITS, PAIR_BYTES_FRAMES * FMAX);
            let mut rng = SplitMix64::new(seed);
            let mut pair = PairBytes::EMPTY;
            let mut sends: Vec<Send> = Vec::new();
            let mut out: Vec<(Lane, u64)> = Vec::new();
            let mut woken: Vec<(Line, u64)> = Vec::new();
            // Whether an older head of the send's side of the bytes waits for
            // them, also one that will leave its line as it is woken.
            let passes = |pair: &PairBytes, sends: &[Send], ask: Asks, since: u64, credits| {
                let waits = |of: Asks| {
                    let paced = pair.within_bounds(of, credits, &bounds);
                    matches!(paced, Err(Paced::Bytes | Paced::Follows))
                };
                let line = ask.pace.line();
                let older = |s: &&Send| s.head.is_some() && s.ticket < since;
                let mut beside = sends.iter().filter(older).filter(|s| {
                    let other = s.asks.pace.line();
                    other != line && other != Line::Blobs && line != Line::Blobs
                });
                beside.any(|s| waits(s.asks))
            };
            for step in 0..2_000 {
                let ends = step >= 600;
                let credits = CREDITS - u32::try_from(out.len()).expect("few");
                let mut wake = None;
                match rng.next_u64() % 8 {
                    0..=2 if !ends => {
                        let paces = [
                            Pace::First,
                            Pace::Follower,
                            Pace::Read,
                            Pace::Blob,
                            Pace::BlobFollower,
                        ];
                        let pace = paces[(rng.next_u64() % 5) as usize];
                        let ask = asks(pace, 1 + rng.next_u64() % (FMAX + FMAX / 4));
                        match pair.admits(Turn::Fresh(PEER), ask, credits, &bounds) {
                            Ok(()) => {
                                let passes = passes(&pair, &sends, ask, u64::MAX, credits);
                                assert!(!passes, "seed {seed}: passed a head that waits for bytes");
                                pair.charge(Lane::of(pace), ask.bytes);
                                out.push((Lane::of(pace), ask.bytes));
                            }
                            Err(Paced::Follows) => {}
                            Err(_) => {
                                let (ticket, head) = pair.join(PEER, ask);
                                sends.push(Send { asks: ask, ticket, head, parked: true });
                            }
                        }
                    }
                    3 if !ends && !sends.is_empty() => {
                        let at = (rng.next_u64() % sends.len() as u64) as usize;
                        let send = sends.swap_remove(at);
                        let line = send.asks.pace.line();
                        // The wait list's baton: a promotion on its way to a
                        // dropped waiter goes to the next of its line.
                        let had = woken.iter().any(|&(_, ticket)| ticket == send.ticket);
                        woken.retain(|&(_, ticket)| ticket != send.ticket);
                        wake = match send.head {
                            Some(head) => pair.leave_head(head, credits, &bounds),
                            None => pair.leave_behind(line, credits, &bounds),
                        };
                        if had && wake.is_none() && pair.waiting_in(line) > 0 {
                            wake = Some(PairWake::Promote(line));
                        }
                    }
                    4 | 5 if !woken.is_empty() => {
                        let at = (rng.next_u64() % woken.len() as u64) as usize;
                        let (_, ticket) = woken.swap_remove(at);
                        let at = sends.iter().position(|s| s.ticket == ticket).expect("waits");
                        let mut send = sends.swap_remove(at);
                        if send.head.is_none() {
                            send.head = pair.claim(PEER, ticket, send.asks);
                        }
                        let head = send.head.take().expect("only a head or a promoted is woken");
                        match pair.admits(Turn::Head(&head), send.asks, credits, &bounds) {
                            Ok(()) => {
                                let passes = passes(&pair, &sends, send.asks, ticket, credits);
                                assert!(!passes, "seed {seed}: passed a head that waits for bytes");
                                let lane = Lane::of(send.asks.pace);
                                pair.charge(lane, send.asks.bytes);
                                out.push((lane, send.asks.bytes));
                                wake = pair.leave_head(head, credits - 1, &bounds);
                            }
                            Err(Paced::Follows) => {
                                wake = pair.leave_head(head, credits, &bounds);
                            }
                            Err(_) => {
                                let own = PairWake::Head(send.asks.pace.line());
                                wake = pair.next(credits, &bounds).filter(|&w| w != own);
                                send.head = Some(head);
                                send.parked = true;
                                sends.push(send);
                            }
                        }
                    }
                    _ if !out.is_empty() => {
                        let at = (rng.next_u64() % out.len() as u64) as usize;
                        let (lane, bytes) = out.swap_remove(at);
                        pair.settle(lane, bytes);
                        wake = pair.next(credits + 1, &bounds);
                    }
                    _ => {}
                }
                let promoted = |t: u64| sends.iter().any(|s| s.ticket == t && s.head.is_none());
                let on_its_way = woken.iter().any(|&(_, ticket)| promoted(ticket));
                let head = matches!(wake, Some(PairWake::Head(_)));
                assert!(!(on_its_way && head), "seed {seed}: a head woken beside a promoted one");
                let named = wake.and_then(|wake| {
                    let mut waits = |line: Line, head: bool| {
                        let of = sends.iter_mut().filter(|s| {
                            s.parked && s.asks.pace.line() == line && s.head.is_some() == head
                        });
                        of.min_by_key(|s| s.ticket).map(|s| {
                            s.parked = false;
                            (line, s.ticket)
                        })
                    };
                    match wake {
                        PairWake::Head(line) => waits(line, true),
                        PairWake::Promote(line) => waits(line, false),
                    }
                });
                woken.extend(named);
                let blobs = out.iter().filter(|&&(lane, _)| lane == Lane::Blob);
                let (count, bytes) = blobs.fold((0, 0), |(n, sum), &(_, b)| (n + 1, sum + b));
                assert!(count <= 1 || bytes <= FMAX, "seed {seed}: the list's share");
                let may_wait = out.iter().filter(|&&(lane, _)| lane == Lane::MayWait).count();
                assert!(may_wait <= CREDITS as usize / 2, "seed {seed}: half may wait");
                assert!(out.len() < CREDITS as usize, "seed {seed}: the fan's credit");
                assert_eq!(pair.waiting() as usize, sends.len(), "seed {seed}");
                let credits = CREDITS - u32::try_from(out.len()).expect("few");
                // A follower's head past its half is not one of these: the
                // credits that are out wake it to leave.
                let goes = |s: &&Send| {
                    s.head.is_some()
                        && pair.within_bounds(s.asks, credits, &bounds).is_ok()
                        && !passes(&pair, &sends, s.asks, s.ticket, credits)
                };
                let left = sends.iter().find(goes).filter(|_| woken.is_empty()).map(|s| s.asks);
                assert_eq!(left, None, "seed {seed} step {step}: it may go, and nobody wakes it");
            }
            assert!(sends.is_empty(), "seed {seed}: {} waiters stranded", sends.len());
            assert!(out.is_empty(), "seed {seed}: the walk settled its ops");
        }
    }
}
