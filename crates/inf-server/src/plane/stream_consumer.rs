//! A stream at its consumer (ADR-0229 D4, D5): its open at FABRIC-IN into its
//! connection's budget ([`super::stream_budget`]), its relay at the
//! connection's head, and a pump's place on its peer's step list.
//!
//! A `StreamReady` opens its op's entry in the drain that reads it, and its
//! first step is staged once that drain ends, so a stream behind the head
//! holds its first chunk before its turn and an orphan's Cancel needs neither
//! its waiter nor its pump. Every later step is its relay's, at the head.
//!
//! No pump stages a step. What moves an entry to owe one tells its peer's
//! cursor ([`super::stream_cursor`]), and [`step_pass`] stages it in the
//! connection's turn, before FABRIC-OUT publishes (ADR-0249 D3); the pump
//! parks until the step's result wakes it by id, so a command it holds is
//! tried again at each wake, whatever its streams wait for.

use inf_fabric::{Outcome, ReleaseCause, StreamId, StreamLength, StreamResult};
use inf_runtime::{Delivery, FabricGate, park};
use inf_wire::{Domain, Refusal};

use super::conn::Copied;
use super::credit::{Opener, PlaneFabric, Returned, StepRoute};
use super::dispatch::Settled;
use super::fabric::{note_stream_unowned, owned_outcome};
use super::stream_budget::{At, Landed, OpenEntry, Owes, Stands};
use super::*;

/// What FABRIC-IN's drain owes, made once it ends and the fabric is free:
/// each pump whose entry a result landed at, woken, and each step an entry
/// owes, told to its peer's cursor. A drained frame owes at most one of each.
#[derive(Debug, Default)]
pub(super) struct StreamWakes {
    pumps: Vec<TaskId>,
    owed: Vec<(ConnKey, Owes)>,
}

impl StreamWakes {
    /// Room for one pass's frames, before the cell serves: the drain's
    /// frame bound, never its budget.
    pub(super) fn for_drain() -> StreamWakes {
        let frames = super::FABRIC_DRAIN_FRAMES_MAX;
        StreamWakes { pumps: Vec::with_capacity(frames), owed: Vec::with_capacity(frames) }
    }

    /// The pumps' and the owed steps' rooms, as reserved.
    #[cfg(test)]
    pub(super) fn room(&self) -> (usize, usize) {
        (self.pumps.capacity(), self.owed.capacity())
    }

    /// Tells the cursors each step owed and wakes each pump by id, in the
    /// order the results were read; the lists left empty.
    pub(super) fn settle<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        &mut self,
        shared: &Shared<O, F>,
        executor: &mut CellExecutor,
    ) {
        for (key, owes) in self.owed.drain(..) {
            want(shared, key, owes);
        }
        for pump in self.pumps.drain(..) {
            let _ = executor.wake(pump);
        }
    }
}

/// FABRIC-IN's split of a drained op by what it gave this cell back: a
/// `StreamResult` and the first outcome of an op that took a stream entry go
/// to their arms. False for every other op, which is still to be handled.
pub(super) fn route_own_op<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    now: Nanos,
    from: CellId,
    (op, returned): (&Op<'_>, Returned),
    wakes: &mut StreamWakes,
    orphans: &mut u64,
) -> bool {
    match (op, returned) {
        (&Op::StreamResult { stream, sequence, result, .. }, returned) => {
            // A stray moves nothing more: it was counted.
            if let Returned::Step(route) = returned {
                stream_result_arm(shared, route, (stream, sequence), result, wakes);
            }
            true
        }
        (&Op::Reply { token, outcome }, Returned::Entry(opener)) => {
            let first = (token.0, outcome);
            *orphans += u64::from(first_outcome_arm(shared, now, from, first, opener, wakes));
            true
        }
        (_, returned) => {
            debug_assert!(matches!(returned, Returned::Nothing), "a reply alone returns an entry");
            false
        }
    }
}

/// FABRIC-IN's arm for a `StreamResult`, its route taken in the drain step
/// that returned its credit (ADR-0249 D4): it reaches its connection's entry,
/// whose own test reads its stream and sequence, and its pump is woken by id.
fn stream_result_arm<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    StepRoute { conn: key, entry }: StepRoute,
    step: (StreamId, u64),
    result: StreamResult<'_>,
    wakes: &mut StreamWakes,
) {
    // A draining slot stays occupied until its streams are terminal, so a
    // route's connection is present; in release a vacant one drops the
    // result as a stray.
    let stall = shared.stall();
    let landed = shared.with_conn(key, |conn| {
        let at = At { sends: conn.sends(), stall };
        Some((conn.pump, conn.streams.deliver(entry, step, result, at)?))
    });
    debug_assert!(landed.is_some(), "a route's connection stays until its result");
    if let Some(Some((pump, owes))) = landed {
        wakes.pumps.push(pump);
        wakes.owed.push((key, owes));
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
    let (outcome, opened) =
        if let Outcome::StreamReady { stream, length: StreamLength::Measured(length) } = outcome {
            let opened = shared.with_conn(key, |conn| {
                let sends = conn.sends();
                conn.streams.open(entry, stream, from, sends)
            });
            debug_assert!(opened.is_some(), "a slot stays occupied while its entry is out");
            let Some((entry, owes)) = opened else {
                note_stream_unowned(shared);
                return false;
            };
            wakes.owed.push((key, owes));
            let index = entry.index();
            (OwnedOutcome::Stream { entry, length }, Some(index))
        } else {
            let _ = shared.with_conn(key, |conn| conn.streams.give_back(entry));
            (owned_outcome(shared, outcome), None)
        };
    let orphaned = FabricGate::complete(&shared.gate, token, outcome, now) == Delivery::Orphan;
    if orphaned {
        let pump = shared.with_conn(key, |conn| {
            if let Some(entry) = opened {
                conn.streams.orphan(entry);
            }
            conn.pump
        });
        wakes.pumps.extend(pump);
    }
    orphaned
}

/// Tells the cursor of the producer `owes` names that `key`'s connection has
/// a step to make there.
pub(super) fn want<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    key: ConnKey,
    owes: Owes,
) {
    shared.fabric.borrow_mut().want_step(key.slot, owes);
}

/// The pass (ADR-0249 D3), made while it is owed, before FABRIC-OUT
/// publishes: toward each peer, the connections with a step to make take one
/// turn each, from where the last pass stopped, while a progress credit is
/// free there. A step stages or a bit is cleared at each turn, so a pass
/// ends; what finds no credit waits for a result's.
pub(super) fn step_pass<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    fabric: &mut PlaneFabric,
) {
    if !fabric.begin_steps() {
        return;
    }
    let mut conns = shared.conns.borrow_mut();
    for peer in (0..shared.cells).map(CellId) {
        while let Some(turn) = fabric.step_turn(peer) {
            let key = conns.key_at(turn.slot as usize);
            // A bit outlives its connection: the slot's next one is read once
            // under it.
            let conn = key.and_then(|key| Some((key, conns.get_mut(key)?)));
            let wants = conn.is_some_and(|(key, conn)| {
                let sends = conn.sends();
                while let Some((entry, step)) = conn.streams.next_step(peer, sends) {
                    fabric.stream_step(&turn, StepRoute { conn: key, entry }, step);
                    conn.streams.staged(entry, step);
                    // Canary: a turn stages every step its connection owes.
                    if !cfg!(inf_canary_reply_turn_serves_all) || !fabric.step_room(peer) {
                        break;
                    }
                }
                conn.streams.wants_step(peer, sends)
            });
            fabric.end_step_turn(turn, wants);
        }
    }
}

/// A stream entry taken for a remote op whose reply is no fixed shape,
/// before its send, and for an `INF.QL` page before its first leg, so its one
/// fetch waits for none inside dispatch (ADR-0249 D5). The stage that sends
/// the op takes the entry out, into its pair's charge. Dropped, it gives back
/// what it still holds: a refusal, an op that did not leave, a page that sent
/// no fetch and a send dropped as it waits each return the entry by that one
/// path.
pub(super) struct HeldEntry<'s, O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static> {
    shared: &'s Shared<O, F>,
    held: Option<Opener>,
}

impl<'s, O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static> HeldEntry<'s, O, F> {
    /// Holds none for a vacant slot: the pump dispatches a command only with
    /// an entry free, so a dispatched op finds one.
    pub(super) fn take(shared: &'s Shared<O, F>, key: ConnKey) -> HeldEntry<'s, O, F> {
        // Canary: the op leaves with no entry.
        if cfg!(inf_canary_reply_entry_untaken) {
            return HeldEntry { shared, held: None };
        }
        let taken = shared.with_conn(key, Conn::take_entry);
        debug_assert!(!matches!(taken, Some(None)), "a command is dispatched with an entry free");
        let held = taken.flatten().map(|entry| Opener { conn: key, entry });
        HeldEntry { shared, held }
    }

    /// Where the entry is held, for the op about to be sent.
    pub(super) fn opener(&mut self) -> &mut Option<Opener> {
        &mut self.held
    }
}

impl<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static> Drop for HeldEntry<'_, O, F> {
    fn drop(&mut self) {
        if let Some(Opener { conn, entry }) = self.held.take() {
            let _ = self.shared.with_conn(conn, |conn| conn.streams.give_back(entry));
        }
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
        let sends = conn.sends();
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
                Stands::Owed | Stands::Out => {
                    self.step_out().await;
                    continue;
                }
                Stands::Sending => {
                    // RESPOND wakes the pump by id when the chunk's bytes
                    // left, and `Closed` one whose entry is out.
                    match shared.with_conn(key, |conn| conn.stream_sent(entry)).flatten() {
                        Some(owes) => want(shared, key, owes),
                        None => park().await,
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
                Landed::Stale => {
                    // The plant: no row for a stream lost before its first
                    // chunk, so its connection closes as a served one's.
                    served |= cfg!(inf_canary_reply_stream_stale_closes_unread);
                    ReleaseCause::Capacity
                }
                Landed::Released(cause) => cause,
            };
            // The plant: the answer reads what `out` holds now, not whether
            // a byte of the reply ever entered it.
            if cfg!(inf_canary_reply_stream_answer_reads_out_now) {
                let holds =
                    |conn: &mut Conn| conn.link_mut().is_some_and(|link| !link.out_is_empty());
                served = shared.with_conn(key, holds).unwrap_or(false);
            }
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
            if let Some(owes) = shared.with_conn(key, |conn| conn.streams.dropped(entry, last)) {
                want(shared, key, owes);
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
        match copied {
            Some(Copied::Out) => true,
            Some(Copied::Dropped(owes)) => {
                want(shared, key, owes);
                false
            }
            None => false,
        }
    }

    /// Waits for the step the cursor stages, or for the result of one out:
    /// FABRIC-IN wakes the pump by id when it lands.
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
