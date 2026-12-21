//! A stream at its consumer (ADR-0229 D4, D5): its open at FABRIC-IN into its
//! connection's budget ([`super::stream_budget`]), its relay at the
//! connection's head, and a pump's place on its peer's step list.
//!
//! A `StreamReady` opens its op's entry in the drain that reads it, and its
//! first step is staged once that drain ends, so a stream behind the head
//! holds its first chunk before its turn and an orphan's Cancel needs neither
//! its waiter nor its pump. Every later step is its relay's, at the head.
//!
//! A step waits for a route slot toward its peer on [`StepWait`], a place
//! in the peer's step list: a step is staged fresh only behind no waiter and
//! with a free slot beyond the grants given, and a read result grants the
//! list's head, so no slot idles beside a waiter. A first step with no slot
//! waits for its relay, or for its pump's empty read of the queue. The wait
//! departs from ADR-0229 D3's fair cursor (no waiter per wake) until that
//! cursor replaces it.

use inf_fabric::{Outcome, ReleaseCause, StreamId, StreamLength, StreamResult};
use inf_runtime::{Delivery, FabricGate, park};
use inf_wire::{Domain, Refusal};

use super::credit::{Opener, Returned, Routed, StepGrant, StepRoute, StepTurn};
use super::dispatch::Settled;
use super::fabric::{note_stream_unowned, owned_outcome};
use super::stream_budget::{EntryIndex, Landed, OpenEntry, Stands};
use super::*;

/// The wakes and first steps FABRIC-IN's drain owes, made once it ends: each
/// pump whose entry a result landed at, each peer whose freed route slot was
/// granted to its step list's head, and each entry a stream opened. A drained
/// frame owes at most one of each.
#[derive(Debug, Default)]
pub(super) struct StreamWakes {
    pumps: Vec<TaskId>,
    grants: Vec<CellId>,
    opened: Vec<(CellId, StepRoute)>,
}

impl StreamWakes {
    /// Room for one pass's frames, before the cell serves: the drain's
    /// frame bound, never its budget.
    pub(super) fn for_drain() -> StreamWakes {
        let frames = super::FABRIC_DRAIN_FRAMES_MAX;
        StreamWakes {
            pumps: Vec::with_capacity(frames),
            grants: Vec::with_capacity(frames),
            opened: Vec::with_capacity(frames),
        }
    }

    /// The pumps', the grants' and the opened entries' rooms, as reserved.
    #[cfg(test)]
    pub(super) fn room(&self) -> (usize, usize, usize) {
        (self.pumps.capacity(), self.grants.capacity(), self.opened.capacity())
    }

    /// Wakes each pump by id and each granted peer's list head, in the
    /// order the results were read, and stages each opened stream's first
    /// step where its peer has a turn for it; the lists left empty.
    pub(super) fn settle<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        &mut self,
        shared: &Shared<O, F>,
        executor: &mut CellExecutor,
    ) {
        for peer in self.grants.drain(..) {
            let _ = shared.step_waiters.wake_one(peer);
        }
        for (to, StepRoute { conn, entry }) in self.opened.drain(..) {
            // Unstaged, the step stays the entry's to owe: its relay's, or
            // an orphan's pump's.
            let _ = stage_owed(shared, conn, entry, StepTurn::Fresh(to));
        }
        for pump in self.pumps.drain(..) {
            let _ = executor.wake(pump);
        }
    }
}

/// FABRIC-IN's split of a drained op by what it gave this cell back: a
/// `StreamResult` and the first outcome of an op that took a stream entry go
/// to their arms, and every other op is handed back to be handled.
pub(super) fn route_own_op<'o, O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    now: Nanos,
    from: CellId,
    (op, returned): (Op<'o>, Returned),
    wakes: &mut StreamWakes,
    orphans: &mut u64,
) -> Option<Op<'o>> {
    match (op, returned) {
        (Op::StreamResult { stream, sequence, result, .. }, returned) => {
            // A stray moves nothing more: it was counted.
            if let Returned::Step(routed) = returned {
                stream_result_arm(shared, from, routed, (stream, sequence), result, wakes);
            }
            None
        }
        (Op::Reply { token, outcome }, Returned::Entry(opener)) => {
            let first = (token.0, outcome);
            *orphans += u64::from(first_outcome_arm(shared, now, from, first, opener, wakes));
            None
        }
        (op, returned) => {
            debug_assert!(matches!(returned, Returned::Nothing), "a reply alone returns an entry");
            Some(op)
        }
    }
}

/// FABRIC-IN's arm for a `StreamResult` from `from`, its route taken in the
/// drain step that returned its credit (ADR-0229 D4): it reaches its
/// connection's entry, whose own test reads its stream and sequence, and its
/// pump is woken by id. A granted slot wakes its peer's list head.
fn stream_result_arm<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    from: CellId,
    Routed { route: StepRoute { conn, entry }, grant }: Routed,
    step: (StreamId, u64),
    result: StreamResult<'_>,
    wakes: &mut StreamWakes,
) {
    if grant {
        wakes.grants.push(from);
    }
    // A draining slot stays occupied until its streams are terminal, so a
    // route's connection is present; in release a vacant one drops the
    // result as a stray.
    let landed =
        shared.with_conn(conn, |c| c.streams.deliver(entry, step, result).then_some(c.pump));
    debug_assert!(landed.is_some(), "a route's connection stays until its result");
    if let Some(Some(pump)) = landed {
        wakes.pumps.push(pump);
    }
}

/// The first outcome of an op that took a stream entry, which its pair's
/// charge gave back in this drain step (ADR-0229 D5): a `StreamReady` opens
/// the entry here, whatever its pump does; any other outcome frees it, then
/// reaches the waiter as every reply does. True for an outcome whose waiter
/// was dropped: a stream's entry is then an orphan, and its pump is woken,
/// since it may wait for its budget alone.
fn first_outcome_arm<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    now: Nanos,
    from: CellId,
    (token, outcome): (u64, Outcome<'_>),
    Opener { conn: key, entry }: Opener,
    wakes: &mut StreamWakes,
) -> bool {
    let (outcome, opened) = match outcome {
        Outcome::StreamReady { stream, length: StreamLength::Measured(length) } => {
            let opened = shared.with_conn(key, |conn| {
                let sends = conn.link_mut().is_some();
                conn.streams.open(entry, stream, from, sends)
            });
            debug_assert!(opened.is_some(), "a slot stays occupied while its entry is out");
            let Some(entry) = opened else {
                note_stream_unowned(shared);
                return false;
            };
            let route = StepRoute { conn: key, entry: entry.index() };
            wakes.opened.push((from, route));
            (OwnedOutcome::Stream { entry, length }, Some(route))
        }
        whole @ (Outcome::Bytes(_)
        | Outcome::ErrorReply(_)
        | Outcome::Ok
        | Outcome::Int(_)
        | Outcome::Nil
        | Outcome::Bool(_)
        | Outcome::Err(_)
        | Outcome::StreamReady { length: StreamLength::Unmeasured, .. }) => {
            let _ = shared.with_conn(key, |conn| conn.streams.give_back(entry));
            (owned_outcome(shared, whole), None)
        }
    };
    let orphaned = FabricGate::complete(&shared.gate, token, outcome, now) == Delivery::Orphan;
    if orphaned {
        let pump = shared.with_conn(key, |conn| {
            if let Some(StepRoute { entry, .. }) = opened {
                conn.streams.orphan(entry);
            }
            conn.pump
        });
        wakes.pumps.extend(pump);
    }
    orphaned
}

/// A pump's place on its peer's step list, from its first paced stage to
/// its claim or its drop (ADR-0229 D3 until the fair cursor). Its drop
/// leaves the list, and an offer no waiter is left to claim returns its
/// slot. A claimed grant is staged in the claim's step, with no await
/// between, so no grant outlives its place.
pub(super) struct StepWait<'u, O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static> {
    shared: &'u Rc<Shared<O, F>>,
    to: CellId,
    behind: bool,
}

impl<'u, O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static> StepWait<'u, O, F> {
    /// Joins `to`'s step list at its tail.
    fn join(shared: &'u Rc<Shared<O, F>>, to: CellId) -> StepWait<'u, O, F> {
        shared.fabric.borrow_mut().join_step(to);
        StepWait { shared, to, behind: true }
    }

    /// Claims the grant a result offered the list, the turn to stage with;
    /// `None` for a wake with none, which waits again.
    fn claim(&mut self) -> Option<StepGrant> {
        debug_assert!(self.behind, "a place behind claims once");
        let grant = self.shared.fabric.borrow_mut().claim_step(self.to)?;
        self.behind = false;
        Some(grant)
    }
}

impl<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static> Drop for StepWait<'_, O, F> {
    fn drop(&mut self) {
        if self.behind {
            self.shared.fabric.borrow_mut().leave_step_wait(self.to);
        }
    }
}

/// Stages the step `index` of `conn` owes toward its producer, in one step:
/// chosen, staged at `turn` and marked out. False, and nothing moves, where
/// the turn is refused or no step is owed.
fn stage_owed<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    key: ConnKey,
    entry: EntryIndex,
    turn: StepTurn,
) -> bool {
    let staged = shared.with_conn(key, |conn| {
        let sends = conn.link_mut().is_some();
        let step = conn.streams.owed_step(entry, sends)?;
        let route = StepRoute { conn: key, entry };
        shared.fabric.borrow_mut().stream_step(turn, route, step).ok()?;
        conn.streams.staged(entry);
        Some(())
    });
    staged.flatten().is_some()
}

/// Stages an entry's owed step toward its producer `to`: fresh when no pump
/// waits and a slot beyond the grants is free, else from the step list's
/// place once a result grants it, so no step passes a waiter (I26). The step
/// is chosen as it stages, after the claim (ADR-0229 D5), so a close while
/// the pump waits stages the Cancel in its place.
async fn stage_step<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    to: CellId,
    key: ConnKey,
    entry: EntryIndex,
) {
    if stage_owed(shared, key, entry, StepTurn::Fresh(to)) {
        return;
    }
    let mut place = StepWait::join(shared, to);
    let grant = loop {
        shared.step_waiters.wait(to).await;
        if let Some(grant) = place.claim() {
            break grant;
        }
    };
    let granted = stage_owed(shared, key, entry, StepTurn::Granted(grant));
    debug_assert!(granted, "a grant never refuses an owed step");
}

/// The pump's empty read of its queue with an entry out and no reply owed:
/// the entries are orphans', which FABRIC-IN gives back. Stages the Cancel of
/// each that found no turn at its open, then parks until a result or the
/// next wake.
pub(super) async fn settle_orphans<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    key: ConnKey,
) {
    while let Some(Some((entry, to))) = shared.with_conn(key, |conn| conn.streams.owed_orphan()) {
        stage_step(shared, to, key, entry).await;
    }
    park().await;
}

/// A stream entry, taken for a remote op whose reply is no fixed shape,
/// before its send (ADR-0229 D5), which carries it into its pair's charge.
/// `None` for a vacant slot: the pump dispatches a command only with an
/// entry free, so a dispatched op finds one.
pub(super) fn take_entry<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    key: ConnKey,
) -> Option<Opener> {
    // Canary: the op leaves with no entry.
    if cfg!(inf_canary_reply_entry_untaken) {
        return None;
    }
    let taken = shared.with_conn(key, Conn::take_entry);
    debug_assert!(!matches!(taken, Some(None)), "a command is dispatched with an entry free");
    Some(Opener { conn: key, entry: taken.flatten()? })
}

/// An op that did not leave gives its entry back.
pub(super) fn give_back_entry<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    opener: Option<Opener>,
) {
    if let Some(Opener { conn, entry }) = opener {
        let _ = shared.with_conn(conn, |conn| conn.streams.give_back(entry));
    }
}

/// How a stream's relay ended.
enum StreamEnd {
    Delivered,
    Cancelled,
    /// `served`: a byte of the reply ever entered `out`.
    Lost {
        served: bool,
        cause: ReleaseCause,
    },
    Vacant,
}

/// What a relayed stream's connection writes with it (ADR-0237 D8.4).
#[derive(Debug)]
pub(super) enum RelayHead {
    /// The stream is the reply whole: a remote `JSON.GET`'s.
    None,
    /// An `INF.QL` page's head, written into `out` with the first chunk,
    /// so a stream lost before its first byte leaves nothing of the page.
    #[cfg(feature = "query")]
    Page(OwnedReply),
    /// A page that broke after its stream opened: the stream is cancelled
    /// unread, then this line answers.
    #[cfg(feature = "query")]
    Cancel(OwnedReply),
}

/// An opened stream on its way to its connection's head: the op that holds
/// it relays it there, so its entry returns at the stream's terminal custody
/// and no opened stream is left unpulled.
#[derive(Debug)]
pub(super) struct Opened {
    pub(super) entry: OpenEntry,
    pub(super) head: RelayHead,
    pub(super) proto: Protocol,
}

/// Relays an opened stream at its connection's head (ADR-0229 D4, D5,
/// D8): its chunks pulled one at a time into `out`, the head with the
/// first, or its Cancel for a page that owes one. Its entry returns at the
/// stream's terminal custody, on every path; its last chunk spends `grant`,
/// which is its caller's to give back otherwise.
pub(super) async fn relay<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    key: ConnKey,
    opened: Opened,
    grant: &mut Option<ReplyGrant>,
) -> Settled {
    let Opened { entry, head, proto } = opened;
    let (mut head, line) = match head {
        RelayHead::None => (None, None),
        #[cfg(feature = "query")]
        RelayHead::Page(head) => (Some(head), None),
        #[cfg(feature = "query")]
        RelayHead::Cancel(line) => {
            let _ = shared.with_conn(key, |conn| conn.streams.cancel(&entry));
            (None, Some(line))
        }
    };
    let pulls = Pulls { shared, key, entry: &entry, drops: line.is_some() };
    let end = pulls.run(&mut head, grant).await;
    // A head no chunk carried is never written: nothing of its page left.
    if let Some(head) = head {
        shared.recycle_reply_buf(head.into_bytes());
    }
    let Some(sends) = shared.with_conn(key, |conn| {
        let sends = conn.link_mut().is_some();
        // Canary: a closing slot's pump leaves its streams behind it.
        if sends || !cfg!(inf_canary_reply_exit_before_cancel) {
            conn.streams.close(entry);
        }
        sends
    }) else {
        return Settled::Vacant;
    };
    if let Some(line) = line {
        return match end {
            StreamEnd::Vacant => Settled::Vacant,
            StreamEnd::Delivered | StreamEnd::Cancelled | StreamEnd::Lost { served: false, .. } => {
                Settled::Reply(line)
            }
            StreamEnd::Lost { served: true, .. } => Settled::Close,
        };
    }
    match end {
        StreamEnd::Vacant => Settled::Vacant,
        StreamEnd::Delivered | StreamEnd::Cancelled => Settled::Done,
        StreamEnd::Lost { .. } if !sends => Settled::Done,
        StreamEnd::Lost { served: true, .. } => Settled::Close,
        StreamEnd::Lost { served: false, cause } => {
            Settled::Reply(error_reply(shared, proto, lost_line(cause)))
        }
    }
}

/// The line a stream lost before its first byte answers (ADR-0229 D4,
/// D11): a cap or a flush took its source back, its receiver's memory was
/// refused, or its set kept changing.
fn lost_line(cause: ReleaseCause) -> &'static str {
    match cause {
        ReleaseCause::Capacity => Refusal::CapacityBusy(Domain::Reply).render(),
        ReleaseCause::Changed => Refusal::LimitReached(Domain::Reply).render(),
    }
}

/// A stream's relay: its steps, one out at a time (I12), each chosen as it
/// stages, and its chunks, each copied into `out`, or dropped at a closed
/// connection or for a page that `drops` what lands; the next step waits for
/// a copied chunk's bytes to leave `out`.
struct Pulls<'s, O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static> {
    shared: &'s Rc<Shared<O, F>>,
    key: ConnKey,
    entry: &'s OpenEntry,
    drops: bool,
}

impl<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static> Pulls<'_, O, F> {
    /// Moves the stream from where it stands to its end; `head` is taken by
    /// the first chunk copied.
    async fn run(
        &self,
        head: &mut Option<OwnedReply>,
        grant: &mut Option<ReplyGrant>,
    ) -> StreamEnd {
        let Pulls { shared, key, entry, .. } = *self;
        let mut served = false;
        loop {
            // The plants: a close owes no Cancel, so the producer's slot
            // stays in use after the close drains; or its pump leaves its
            // entry behind.
            #[cfg(any(
                inf_canary_reply_route_close_drops_cancel,
                inf_canary_reply_exit_before_cancel
            ))]
            if shared.with_conn(key, |conn| conn.link_mut().is_none()) != Some(false) {
                return StreamEnd::Cancelled;
            }
            let stands = shared.with_conn(key, |conn| conn.streams.stands(entry));
            let Some(Some(stands)) = stands else {
                debug_assert!(false, "a relayed stream's entry is open");
                return StreamEnd::Vacant;
            };
            let landed = match stands {
                Stands::Owed(to) => {
                    stage_step(shared, to, key, entry.index()).await;
                    continue;
                }
                Stands::Out => {
                    self.step_out().await;
                    continue;
                }
                Stands::Sending => {
                    // RESPOND wakes the pump by id when the chunk's bytes
                    // left, and `Closed` one whose entry is out.
                    if shared.with_conn(key, |conn| conn.stream_sent(entry)) == Some(false) {
                        park().await;
                    }
                    continue;
                }
                Stands::Landed(landed) => landed,
            };
            let cause = match landed {
                Landed::Chunk { last } => {
                    served |= self.chunk(last, head, grant);
                    if last {
                        return StreamEnd::Delivered;
                    }
                    continue;
                }
                Landed::Cancelled => return StreamEnd::Cancelled,
                // A cap ended the stream at its producer: read as `Released`,
                // cause Capacity (ADR-0229 D4).
                Landed::Stale => ReleaseCause::Capacity,
                Landed::Released(cause) => cause,
            };
            return StreamEnd::Lost { served, cause };
        }
    }

    /// The landed chunk, copied into `out` after the head it leads with, or
    /// dropped. Whether its bytes entered `out`.
    fn chunk(
        &self,
        last: bool,
        head: &mut Option<OwnedReply>,
        grant: &mut Option<ReplyGrant>,
    ) -> bool {
        let Pulls { shared, key, entry, drops } = *self;
        if drops {
            if !last {
                let _ = shared.with_conn(key, |conn| conn.streams.consume(entry));
            }
            return false;
        }
        let lead = head.take();
        let copied = shared.with_conn(key, |conn| {
            conn.copy_chunk(entry, grant, lead.as_ref().map(OwnedReply::bytes), last)
        });
        if let Some(lead) = lead {
            shared.recycle_reply_buf(lead.into_bytes());
        }
        copied == Some(true)
    }

    /// Waits for the step out: FABRIC-IN wakes the pump by id when its
    /// result lands.
    async fn step_out(&self) {
        // The plant: a close frees its connection's route with the step
        // still out, so the step's result is a stray.
        #[cfg(inf_canary_reply_route_close_frees)]
        if self.shared.with_conn(self.key, |conn| conn.link_mut().is_none()) == Some(true) {
            self.shared.fabric.borrow_mut().close_frees_for_plant(self.key);
        }
        park().await;
    }
}

/// An `INF.QL` page's stream entry (ADR-0229 D5), held from before the
/// page's first leg to its last fetch, so no fetch waits for one inside
/// dispatch: lent to each fetch it sends and taken again after an outcome
/// that is no stream. Dropped, it gives back what it holds, on every end of
/// the page.
#[cfg(feature = "query")]
pub(super) struct PageEntry<'s, O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static> {
    shared: &'s Shared<O, F>,
    conn: ConnKey,
    held: Option<Opener>,
}

#[cfg(feature = "query")]
impl<'s, O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static> PageEntry<'s, O, F> {
    pub(super) fn take(shared: &'s Shared<O, F>, conn: ConnKey) -> PageEntry<'s, O, F> {
        PageEntry { shared, conn, held: take_entry(shared, conn) }
    }

    /// The entry, for the fetch about to be sent.
    pub(super) fn lend(&mut self) -> Option<Opener> {
        self.held.take()
    }

    /// The entry, taken again once a fetch's outcome gave it back: the page
    /// is its connection's one dispatch, so nothing took it between.
    pub(super) fn retake(&mut self) {
        self.held = take_entry(self.shared, self.conn);
    }
}

#[cfg(feature = "query")]
impl<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static> Drop for PageEntry<'_, O, F> {
    fn drop(&mut self) {
        give_back_entry(self.shared, self.held.take());
    }
}
