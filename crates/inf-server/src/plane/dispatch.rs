//! Command dispatch: the per-connection pump (pipeline order in, reply
//! order out, a remote op in flight per gate unit of its task), the local
//! fast path,
//! and `dispatch_one` — the command-family switch every remote command
//! enters through.

use core::convert::Infallible;
use core::future::poll_fn;
use core::task::{Context, Poll};

use super::beside::Beside;
#[cfg(feature = "doc")]
use super::json_gather::{GatherTarget, JsonGather, json_gather};
use super::route::Routed;
use super::scatter::{owned_error, send_whole};
use super::stream_consumer::{HeldEntry, Opened, RelayHead, relay};
use super::*;
use crate::limits::GATE_UNITS_PER_CONN_TASK;
#[cfg(feature = "query")]
use crate::limits::QL_STREAM_RECEIVERS;

/// A reply slot awaiting its in-order turn on the wire. Each remote leg it
/// waits on holds one of its connection task's gate units (ADR-0177 D4).
pub(super) enum PendingReply<'u> {
    /// Executed (locally or refused) at dispatch; the reply waits its turn.
    Done(OwnedReply),
    /// One remote `Apply` in flight; the owner's raw RESP reply parks in
    /// the gate if it lands before its turn. A `STREAMED` row's outcome may
    /// be a stream its owner holds, open at its connection's entry since
    /// FABRIC-IN read it (ADR-0229 D5) and relayed at the head.
    Remote { waiter: GateWait<'u, OwnedOutcome>, proto: Protocol },
    /// A stream an op already opened, holding the connection's stream
    /// entry: an `INF.QL` page whose document streams after its head, or a
    /// stream its page owes a Cancel (ADR-0237 D8.4).
    #[cfg(feature = "query")]
    Opened(Box<Opened>),
    /// A subscribed connection's `PUBLISH` (ADR-0101 D4): its count, then
    /// the connection's own frames, held at its account under `sequence`
    /// since a delivery on this cell — Redis's reply-then-push order.
    Published { count: PublishCount<'u>, sequence: u64 },
    /// Split DEL/UNLINK/EXISTS/TOUCH (and scattered DBSIZE): locally-counted
    /// contributions and the remote per-key ones. A leg that answered a
    /// typed error instead of a count, or a leg that could not be sent,
    /// makes the reply that error — never a partial sum.
    Counted(CountedLegs<'u>),
    /// Split `MGET`: per-key replies reassemble into one array in argv
    /// order.
    Gather(GatherLegs<'u>),
    /// A cross-cell `JSON.MGET` (ADR-0173 D4): its legs in flight under one
    /// account of the whole reply, settled at the reply's turn.
    #[cfg(feature = "doc")]
    JsonGather(Box<JsonGather<'u>>),
    /// Fanned MSET / scattered FLUSH: all legs must come back `+OK` (the
    /// first error leg wins the reply otherwise). A leg that could not be
    /// sent makes the reply that refusal — never a silent `+OK` over a
    /// dropped cell; already-sent legs still settle so nothing orphans in
    /// flight.
    AllOk(AllOkLegs<'u>),
    /// `always` durable write (ADR-0015 D6): the reply bytes are staged but the
    /// slot resolves only once the fsync watermark covers the record's
    /// durable seq (§8.2 — ack after fsync; FIFO per connection holds).
    /// The entry carries the seq, not a waiter (ADR-0177 D5): the pump
    /// waits on the watermark only for its front, so a pipeline of `always`
    /// writes is one wait at a time, not one for each write.
    Durable { seq: u64, reply: OwnedReply },
}

/// Where a publish's count comes from.
pub(super) enum PublishCount<'u> {
    /// This cell owns the channel: its own count and its fan's legs.
    Local(CountedLegs<'u>),
    /// The owner's reply.
    Remote { waiter: GateWait<'u, OwnedOutcome>, proto: Protocol },
}

impl<'u> PendingReply<'u> {
    /// Whether `is` holds for one of the ops it waits on.
    fn any_wait(&self, mut is: impl FnMut(&GateWait<'u, OwnedOutcome>) -> bool) -> bool {
        match self {
            PendingReply::Done(_) | PendingReply::Durable { .. } => false,
            PendingReply::Remote { waiter, .. } => is(waiter),
            PendingReply::Published { count: PublishCount::Remote { waiter, .. }, .. } => {
                is(waiter)
            }
            PendingReply::Published { count: PublishCount::Local(fan), .. } => {
                fan.waiters.iter().any(is)
            }
            // Its op was answered: the stream is its entry's.
            #[cfg(feature = "query")]
            PendingReply::Opened(_) => false,
            PendingReply::Counted(fan) => fan.waiters.iter().any(is),
            PendingReply::AllOk(fan) => fan.legs.waiters.iter().any(is),
            PendingReply::Gather(gather) => gather.parts.iter().any(|part| match part {
                GatherPart::Wait(waiter) => is(waiter),
                GatherPart::Done(_) | GatherPart::Settled(_) => false,
            }),
            #[cfg(feature = "doc")]
            PendingReply::JsonGather(gather) => gather.waits().any(is),
        }
    }
}

/// The replies a connection is owed, oldest first, each with the grant its
/// command took before its first effect (ADR-0229 D8), so no command joins
/// the window with its reply uncharged.
#[allow(clippy::disallowed_types, reason = "container: A")]
pub(super) struct Window<'u> {
    owed: VecDeque<(PendingReply<'u>, ReplyGrant)>,
    /// The durable namespace whose commands of the connection may still be
    /// out: set as one is dispatched, cleared where none is found out.
    durable: Option<NsId>,
    /// The grant of the command being dispatched, which its reply takes with
    /// it into the window, or its confirm step.
    grant: Option<ReplyGrant>,
}

/// Every remote command moves one in and out, whatever its kind.
const _: () = assert!(
    size_of::<(PendingReply<'_>, ReplyGrant)>() <= 88,
    "a window's entry is 88 B at the most: a wider kind is boxed, or packed"
);

impl<'u> Window<'u> {
    #[allow(clippy::disallowed_types, reason = "container: A")]
    fn new() -> Window<'u> {
        Window { owed: VecDeque::new(), durable: None, grant: None }
    }

    /// A window with a dispatched command's grant, over no connection.
    #[cfg(test)]
    pub(super) fn for_test() -> Window<'u> {
        Window { grant: Some(ReplyGrant::unlinked(Wants::ONE)), ..Window::new() }
    }

    /// The next dispatched command's grant.
    #[cfg(test)]
    pub(super) fn grant_for_test(&mut self) {
        self.grant = Some(ReplyGrant::unlinked(Wants::ONE));
    }

    /// A receiver for each of a gather's `legs`, its own cell's included,
    /// whose parts all stand until the reply's header is written: all of them
    /// before the first leg runs or is sent, or the command's hold (ADR-0249
    /// D8).
    pub(super) fn gather<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        &mut self,
        shared: &Shared<O, F>,
        key: ConnKey,
        legs: u32,
    ) -> Result<LegReceivers, Hold> {
        let wants = Wants::legs(legs);
        // Canary: a leg's receiver is taken at its answer.
        if cfg!(inf_canary_reply_leg_by_measured_length) {
            return Ok(ReplyGrant::unlinked(wants).legs());
        }
        let grant = spend(&mut self.grant);
        let widened = shared.with_conn(key, |conn| conn.widen(grant, wants));
        // A vacant slot's command runs to its end, as a closing one's does.
        let grant = widened.unwrap_or_else(|| Ok(ReplyGrant::unlinked(wants)))?;
        Ok(self.grant.insert(grant).legs())
    }

    /// The receivers of a fan whose `legs` fold into one reply: the one its
    /// command holds, and as many more as fit in this step, up to one a leg
    /// and one a gate unit of its task, so it is never held for them
    /// (ADR-0249 D8).
    pub(super) fn fan<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        &mut self,
        shared: &Shared<O, F>,
        key: ConnKey,
        legs: usize,
    ) -> LegReceivers {
        let units = GATE_UNITS_PER_CONN_TASK;
        let most = Wants::legs(u32::try_from(legs).map_or(units, |legs| legs.min(units)));
        let grant = spend(&mut self.grant);
        let widened = shared.with_conn(key, |conn| conn.widen_to_fit(grant, most));
        self.grant.insert(widened.unwrap_or_else(|| ReplyGrant::unlinked(most))).legs()
    }

    /// The dispatched command's legs are answered, and its reply is a page's
    /// head and its one document's stream: the rest of its receivers go back.
    #[cfg(feature = "query")]
    pub(super) fn narrow_to_stream<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        &mut self,
        shared: &Shared<O, F>,
        key: ConnKey,
    ) {
        if let Some(grant) = &mut self.grant {
            let wants = Wants::legs(QL_STREAM_RECEIVERS);
            let _ = shared.with_conn(key, |conn| conn.narrow(grant, wants));
        }
    }

    /// The dispatched command's reply takes its turn, or the command its hold.
    pub(super) fn join(&mut self, answered: Result<PendingReply<'u>, Hold>) -> Dispatched {
        match answered {
            Ok(reply) => {
                self.push_back(reply);
                Dispatched::Done
            }
            Err(hold) => Dispatched::NoRoom(hold),
        }
    }

    #[cfg(test)]
    pub(super) fn take_front(&mut self) -> Option<PendingReply<'u>> {
        self.owed.pop_front().map(|(reply, _)| reply)
    }

    pub(super) fn len(&self) -> usize {
        self.owed.len()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.owed.is_empty()
    }

    /// Whether an op of the connection is un-replied at `to`.
    pub(super) fn unreplied_at(&self, fabric: &PlaneFabric, to: CellId) -> bool {
        self.any_unreplied(fabric, Some(to))
    }

    /// Whether an op of the connection is un-replied at any peer.
    pub(super) fn unreplied(&self, fabric: &PlaneFabric) -> bool {
        self.any_unreplied(fabric, None)
    }

    /// The dispatched command is one of the durable namespace `ns`: an owner's
    /// pump or a lane may keep it waiting before its effect.
    pub(super) fn note_durable(&mut self, ns: NsId) {
        self.durable = Some(ns);
    }

    /// The receipt that no op of the connection in a durable namespace is
    /// un-replied at a peer, where it may still wait for room or for a cold
    /// record; `None` while one is. An effect comes before its reply, so an
    /// answered command waits at no owner (ADR-0278 D1). A connection with
    /// none dispatched since is asked nothing more.
    #[inline]
    fn own_done<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        &mut self,
        shared: &Shared<O, F>,
        ns: Option<NsId>,
    ) -> Option<OwnDone> {
        let out = self.durable.is_some() && self.durable_out(shared, ns);
        (!out).then_some(OwnDone(()))
    }

    /// Whether an op of the connection in a durable namespace is out; where
    /// none is, the next question ends at the mark.
    ///
    /// `ns` is the connection's namespace. Its switch is behind the barrier,
    /// over an empty window, so every op the window has out was sent in `ns`,
    /// and one of a memory namespace or a numbered database, which nothing
    /// parks, holds no program.
    #[inline(never)]
    fn durable_out<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        &mut self,
        shared: &Shared<O, F>,
        ns: Option<NsId>,
    ) -> bool {
        // Canary: nothing is out, whatever is.
        let out = !cfg!(inf_canary_program_passes_its_own)
            && self.durable == ns
            && self.unreplied(&shared.fabric.borrow());
        if out {
            #[cfg(feature = "test-support")]
            shared.node.program_holds.set(shared.node.program_holds.get() + 1);
        } else {
            self.durable = None;
        }
        out
    }

    fn any_unreplied(&self, fabric: &PlaneFabric, at: Option<CellId>) -> bool {
        let out = |waiter: &GateWait<'u, OwnedOutcome>| {
            let sent_to = waiter.key().and_then(|key| fabric.unreplied_peer(FabricToken(key)));
            sent_to.is_some_and(|peer| at.is_none_or(|at| at == peer))
        };
        self.owed.iter().any(|(reply, _)| reply.any_wait(out))
    }

    /// The plant `run_emits_any_settled`: the first settled reply behind the
    /// front goes ahead of it. Whether there was one.
    #[cfg(inf_canary_run_emits_any_settled)]
    fn a_settled_one_passes(&mut self, cx: &mut Context<'_>) -> bool {
        let settled = self.owed.iter_mut().position(|(reply, _)| match reply {
            PendingReply::Done(_) => true,
            PendingReply::Remote { waiter, .. } => waiter.poll_unless(cx, |_| Some(())).is_ready(),
            _ => false,
        });
        let Some(entry) = settled.and_then(|at| self.owed.remove(at)) else { return false };
        self.owed.push_front(entry);
        true
    }

    /// The dispatched command's reply takes its turn, with its grant.
    pub(super) fn push_back(&mut self, reply: PendingReply<'u>) {
        self.owed.push_back((reply, spend(&mut self.grant)));
    }

    /// A subscribe-family command's receipt over its grant, which its confirm
    /// step spends; `None` where the barrier holds the command.
    fn drained(&mut self, named: Named) -> Option<Drained<'_>> {
        let receipt = DrainedWindow::mint(named, self.owed.is_empty())?;
        debug_assert!(self.grant.is_some(), "a dispatched command holds its grant");
        Some(Drained { receipt, grant: &mut self.grant })
    }
}

/// What became of the command the pump dispatched.
#[must_use = "a held command is kept, and a vacant slot ends its pump"]
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Dispatched {
    /// Its reply is in the window, or in its connection.
    Done,
    /// Nothing of it was sent or executed, and its grant is whole: its
    /// connection emits its next reply first, as with a full window (ADR-0255
    /// D3).
    Held,
    /// Nothing of it was sent or executed: its connection's account has no
    /// room for its legs, and it holds no receiver (ADR-0249 D8).
    NoRoom(Hold),
    /// The slot is vacant.
    Vacant,
}

impl Dispatched {
    /// A command that ran, on a slot that is still `live` or not.
    pub(super) fn ran(live: bool) -> Dispatched {
        if live { Dispatched::Done } else { Dispatched::Vacant }
    }
}

/// What a program takes whose legs an owner runs as it reads them, ahead of
/// its apply pump and its lanes: a statement, an index's or a namespace's DDL,
/// a node setting, a checkpoint's request. Its connection's earlier commands
/// took effect, so no leg passes one (ADR-0278 D1). [`Window::own_done`] alone
/// makes one.
#[must_use = "a program takes it, and is held without one"]
pub(super) struct OwnDone(());

#[cfg(test)]
impl OwnDone {
    /// The receipt of a connection that sent nothing.
    pub(super) fn for_test() -> OwnDone {
        OwnDone(())
    }
}

/// The dispatched command's grant, taken for its one reply.
fn spend(grant: &mut Option<ReplyGrant>) -> ReplyGrant {
    debug_assert!(grant.is_some(), "a dispatched command holds its grant");
    grant.take().unwrap_or_else(|| ReplyGrant::unlinked(Wants::NONE))
}

/// A fan's legs out, oldest first (ADR-0177 D4): each holds one of its
/// task's units and one of its command's receivers, so settling the oldest
/// gives both back.
pub(super) trait LegWindow {
    /// What ends the fan at a settle, before its last leg is sent:
    /// `Infallible` where every outcome waits for its reply's turn.
    type Stop;

    /// What its legs answer into: a window with every one out sends nothing
    /// more before a settle (ADR-0249 D8).
    fn receivers(&self) -> &LegReceivers;

    /// Settles the oldest leg out, its outcome kept or folded; `Ok(false)`
    /// when no leg is out.
    async fn settle_oldest<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        &mut self,
        shared: &Shared<O, F>,
    ) -> Result<bool, Self::Stop>;
}

/// The one windowed send (ADR-0177 D4): `send` runs, and while the task has
/// every unit out, or the command every receiver, the window's oldest leg
/// settles and `send` runs again, so a fan wider than either runs in windows
/// and at most that many of its legs are ever out. What is left is the send's
/// own answer: a waiter, the codec's refusal, or `NoUnit` with no leg of the
/// window out, derived never (a pump dispatches a command only while a unit is
/// free, and a leg settled gives its unit back). Each caller answers a refusal
/// by its own type; `Err` is a settle that ended the fan.
pub(super) async fn send_windowed<W, T, O, F>(
    window: &mut W,
    shared: &Shared<O, F>,
    mut send: impl AsyncFnMut(&mut W) -> Result<T, SendRefused>,
) -> Result<Result<T, SendRefused>, W::Stop>
where
    W: LegWindow,
    O: PlaneObserver + 'static,
    F: SegmentFs + Clone + 'static,
{
    loop {
        let full = window.receivers().all_out();
        let sent = if full { Err(SendRefused::NoUnit) } else { send(window).await };
        match sent {
            Err(SendRefused::NoUnit) => {
                if !window.settle_oldest(shared).await? {
                    return Ok(Err(SendRefused::NoUnit));
                }
            }
            sent => return Ok(sent),
        }
    }
}

/// A fan's legs in flight, oldest first (ADR-0177 D4), whose outcomes
/// nothing reads: settling one drops its outcome.
pub(super) struct Legs<'u> {
    waiters: Vec<GateWait<'u, OwnedOutcome>>,
    receivers: LegReceivers,
}

impl<'u> Legs<'u> {
    /// Legs that answer a count or nothing.
    pub(super) fn new() -> Legs<'u> {
        Legs::over(LegReceivers::acks())
    }

    pub(super) fn over(receivers: LegReceivers) -> Legs<'u> {
        Legs { waiters: Vec::new(), receivers }
    }

    pub(super) fn push(&mut self, waiter: GateWait<'u, OwnedOutcome>) {
        self.receivers.sent();
        self.waiters.push(waiter);
    }

    pub(super) fn receivers(&self) -> &LegReceivers {
        &self.receivers
    }

    pub(super) fn is_empty(&self) -> bool {
        self.waiters.is_empty()
    }

    /// The oldest leg's outcome, awaited; `None` when no leg is out.
    pub(super) async fn oldest(&mut self) -> Option<OwnedOutcome> {
        Some(oldest_of(&mut self.waiters, &mut self.receivers)?.await)
    }
}

/// The oldest of `waiters`, its receiver back.
fn oldest_of<'u>(
    waiters: &mut Vec<GateWait<'u, OwnedOutcome>>,
    receivers: &mut LegReceivers,
) -> Option<GateWait<'u, OwnedOutcome>> {
    if waiters.is_empty() {
        return None;
    }
    receivers.settled();
    Some(waiters.remove(0))
}

impl LegWindow for Legs<'_> {
    type Stop = Infallible;

    fn receivers(&self) -> &LegReceivers {
        Legs::receivers(self)
    }

    async fn settle_oldest<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        &mut self,
        _shared: &Shared<O, F>,
    ) -> Result<bool, Infallible> {
        Ok(self.oldest().await.is_some())
    }
}

/// A program's legs whose outcomes it reads in leg order: the oldest leg
/// out is settled first when the task needs its unit, its outcome kept for
/// its turn (ADR-0177 D4).
pub(super) struct OrderedLegs<'u> {
    legs: Vec<OrderedLeg<'u>>,
    /// Every leg before this one is settled or read.
    settled: usize,
    /// Every leg before this one is read.
    read: usize,
    receivers: LegReceivers,
}

enum OrderedLeg<'u> {
    Out(GateWait<'u, OwnedOutcome>),
    In(OwnedOutcome),
    Read,
}

impl<'u> OrderedLegs<'u> {
    pub(super) fn new(receivers: LegReceivers) -> OrderedLegs<'u> {
        OrderedLegs { legs: Vec::new(), settled: 0, read: 0, receivers }
    }

    pub(super) fn push(&mut self, waiter: GateWait<'u, OwnedOutcome>) {
        self.receivers.sent();
        self.legs.push(OrderedLeg::Out(waiter));
    }

    /// The next leg's outcome in leg order; `None` past the last.
    pub(super) async fn next_outcome(&mut self) -> Option<OwnedOutcome> {
        let leg = self.legs.get_mut(self.read)?;
        self.read += 1;
        self.settled = self.settled.max(self.read);
        match core::mem::replace(leg, OrderedLeg::Read) {
            OrderedLeg::Out(waiter) => {
                self.receivers.settled();
                Some(waiter.await)
            }
            OrderedLeg::In(outcome) => Some(outcome),
            OrderedLeg::Read => None,
        }
    }
}

impl LegWindow for OrderedLegs<'_> {
    type Stop = Infallible;

    fn receivers(&self) -> &LegReceivers {
        &self.receivers
    }

    /// Settles the oldest leg out, keeping its outcome for its turn.
    async fn settle_oldest<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        &mut self,
        _shared: &Shared<O, F>,
    ) -> Result<bool, Infallible> {
        while let Some(leg) = self.legs.get_mut(self.settled) {
            self.settled += 1;
            let OrderedLeg::Out(waiter) = leg else { continue };
            self.receivers.settled();
            let outcome = waiter.await;
            // Canary: the outcome settled is lost.
            *leg = if cfg!(inf_canary_window_drops_settled) {
                OrderedLeg::Read
            } else {
                OrderedLeg::In(outcome)
            };
            // Canary: the legs out behind it are lost.
            #[cfg(inf_canary_window_settle_drops_younger)]
            self.legs.truncate(self.settled);
            return Ok(true);
        }
        Ok(false)
    }
}

/// A counted fan: the fold of the legs settled and the legs still out.
pub(super) struct CountedLegs<'u> {
    waiters: Vec<GateWait<'u, OwnedOutcome>>,
    fold: CountedFold,
    /// In what `proto` leaves of its word, so no window entry is wider for it.
    receivers: LegReceivers,
    proto: Protocol,
}

impl<'u> CountedLegs<'u> {
    /// A fan whose local contribution is `acc`.
    pub(super) fn new(acc: i64, proto: Protocol, receivers: LegReceivers) -> CountedLegs<'u> {
        CountedLegs { waiters: Vec::new(), fold: CountedFold::new(acc, None), receivers, proto }
    }

    pub(super) fn push(&mut self, waiter: GateWait<'u, OwnedOutcome>) {
        self.receivers.sent();
        self.waiters.push(waiter);
    }

    /// Adds local contributions counted at dispatch.
    pub(super) fn add(&mut self, local: i64) {
        self.fold.add(local);
    }

    /// A leg that could not be sent: it is the reply, over any leg's error.
    pub(super) fn refuse<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        &mut self,
        shared: &Shared<O, F>,
        refusal: OwnedReply,
    ) {
        if let Some(unused) = self.fold.refuse(refusal) {
            shared.recycle_reply_buf(unused.into_bytes());
        }
    }

    /// Sends one leg to `to`, the fan's oldest settled first while the task
    /// has every unit out. A leg that cannot be sent is the reply: `false`,
    /// and the fan sends no more.
    #[allow(clippy::too_many_arguments)] // the send funnel's one context
    pub(super) async fn send<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        &mut self,
        shared: &'u Rc<Shared<O, F>>,
        units: &'u GateUnits,
        to: CellId,
        origin: ApplyOrigin,
        db: u16,
        argv: &[&[u8]],
    ) -> bool {
        let proto = self.proto;
        let Ok(sent) = send_windowed(self, shared, async |_| {
            send_apply(shared, units, to.into(), origin, proto, db, argv).await
        })
        .await;
        match sent {
            Ok(waiter) => {
                self.push(waiter);
                true
            }
            Err(refused) => {
                let reply = refused.into_reply(shared, proto);
                self.refuse(shared, reply);
                false
            }
        }
    }

    /// Every leg settled, so nothing is orphaned in flight; the fold decides
    /// the reply (a count, or the first error — a leg that is not a count
    /// is an error, never a partial sum: ADR-0093 A3′).
    async fn finish<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        mut self,
        shared: &Shared<O, F>,
    ) -> OwnedReply {
        while let Ok(true) = self.settle_oldest(shared).await {}
        match self.fold.finish() {
            Err(error) => error,
            Ok(total) => int_reply(shared, self.proto, total),
        }
    }
}

impl LegWindow for CountedLegs<'_> {
    type Stop = Infallible;

    fn receivers(&self) -> &LegReceivers {
        &self.receivers
    }

    /// Folds the oldest leg.
    async fn settle_oldest<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        &mut self,
        shared: &Shared<O, F>,
    ) -> Result<bool, Infallible> {
        let Some(oldest) = oldest_of(&mut self.waiters, &mut self.receivers) else {
            return Ok(false);
        };
        let outcome = oldest.await;
        if let Some(unused) = self.fold.leg(outcome, self.proto) {
            shared.recycle_reply_buf(unused.into_bytes());
        }
        Ok(true)
    }
}

/// An all-or-first-error fan: the first failure settled, and the legs out.
pub(super) struct AllOkLegs<'u> {
    legs: Legs<'u>,
    failure: Option<OwnedReply>,
    proto: Protocol,
}

impl<'u> AllOkLegs<'u> {
    pub(super) fn new(proto: Protocol, receivers: LegReceivers) -> AllOkLegs<'u> {
        AllOkLegs { legs: Legs::over(receivers), failure: None, proto }
    }

    pub(super) fn push(&mut self, waiter: GateWait<'u, OwnedOutcome>) {
        self.legs.push(waiter);
    }

    /// A leg that could not be sent: the fan is known-incomplete, so this
    /// refusal is the reply over any leg's error, and `+OK` would be a lie.
    pub(super) fn refuse<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        &mut self,
        shared: &Shared<O, F>,
        refusal: OwnedReply,
    ) {
        if let Some(unused) = self.failure.replace(refusal) {
            shared.recycle_reply_buf(unused.into_bytes());
        }
    }

    /// Sends one leg to `to`, the fan's oldest settled first while the task
    /// has every unit out. A leg that cannot be sent is the reply: `false`,
    /// and the fan sends no more.
    #[allow(clippy::too_many_arguments)] // the send funnel's one context
    pub(super) async fn send<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        &mut self,
        shared: &'u Rc<Shared<O, F>>,
        units: &'u GateUnits,
        to: CellId,
        origin: ApplyOrigin,
        db: u16,
        argv: &[&[u8]],
    ) -> bool {
        let proto = self.proto;
        let Ok(sent) = send_windowed(self, shared, async |_| {
            send_apply(shared, units, to.into(), origin, proto, db, argv).await
        })
        .await;
        match sent {
            Ok(waiter) => {
                self.push(waiter);
                true
            }
            Err(refused) => {
                let reply = refused.into_reply(shared, proto);
                self.refuse(shared, reply);
                false
            }
        }
    }

    /// Every leg settled, so nothing is orphaned in flight; the reply is
    /// the first failure or `+OK`.
    async fn finish<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        mut self,
        shared: &Shared<O, F>,
    ) -> OwnedReply {
        while let Ok(true) = self.settle_oldest(shared).await {}
        match self.failure {
            Some(error) => error,
            None => simple_reply(shared, self.proto, "OK"),
        }
    }
}

impl LegWindow for AllOkLegs<'_> {
    type Stop = Infallible;

    fn receivers(&self) -> &LegReceivers {
        self.legs.receivers()
    }

    /// Settles the oldest leg, keeping the first failure.
    async fn settle_oldest<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        &mut self,
        shared: &Shared<O, F>,
    ) -> Result<bool, Infallible> {
        let Some(outcome) = self.legs.oldest().await else { return Ok(false) };
        // A leg failed by its outcome, never by its bytes: an error reply,
        // or a fabric refusal (ADR-0190 D2).
        let failed = match outcome {
            OwnedOutcome::Reply(reply) if reply.is_error() => Some(reply),
            OwnedOutcome::Reply(reply) => {
                shared.recycle_reply_buf(reply.into_bytes());
                None
            }
            refused @ (OwnedOutcome::Err(_) | OwnedOutcome::Stream { .. }) => {
                Some(render_outcome(&Beside::of(shared), refused, self.proto))
            }
            OwnedOutcome::Ok | OwnedOutcome::Int(_) | OwnedOutcome::Nil | OwnedOutcome::Bool(_) => {
                None
            }
        };
        match (self.failure.is_none(), failed) {
            (true, failed) => self.failure = failed,
            (false, Some(unused)) => shared.recycle_reply_buf(unused.into_bytes()),
            (false, None) => {}
        }
        Ok(true)
    }
}

/// One `MGET` position: a local reply, a remote leg, or a remote leg
/// settled early into its element (`None`: nil).
pub(super) enum GatherPart<'u> {
    Done(OwnedReply),
    Wait(GateWait<'u, OwnedOutcome>),
    Settled(Option<OwnedReply>),
}

/// The `MGET` gather: every position in argv order, its oldest remote leg
/// settled first when the task needs the unit.
pub(super) struct GatherLegs<'u> {
    parts: Vec<GatherPart<'u>>,
    /// No position before this one waits.
    next: usize,
    proto: Protocol,
    receivers: LegReceivers,
}

impl<'u> GatherLegs<'u> {
    pub(super) fn new(proto: Protocol, receivers: LegReceivers) -> GatherLegs<'u> {
        GatherLegs { parts: Vec::new(), next: 0, proto, receivers }
    }

    pub(super) fn push(&mut self, part: GatherPart<'u>) {
        if let GatherPart::Wait(_) = part {
            self.receivers.sent();
        }
        self.parts.push(part);
    }

    /// Every position in argv order, each element pasted after the array
    /// header.
    async fn finish<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        mut self,
        shared: &Shared<O, F>,
    ) -> OwnedReply {
        while let Ok(true) = self.settle_oldest(shared).await {}
        let mut reply = OpenReply::new(shared.take_reply_buf());
        RespWriter::new(reply.reply(), self.proto).array_header(self.parts.len());
        for part in self.parts {
            let element = match part {
                GatherPart::Done(element) => Some(element),
                GatherPart::Settled(element) => element,
                GatherPart::Wait(_) => None,
            };
            let mut w = RespWriter::new(reply.reply(), self.proto);
            match element {
                Some(element) => {
                    w.encoded(element.bytes());
                    shared.recycle_reply_buf(element.into_bytes());
                }
                None => w.null(),
            }
        }
        reply.finish()
    }
}

impl LegWindow for GatherLegs<'_> {
    type Stop = Infallible;

    fn receivers(&self) -> &LegReceivers {
        &self.receivers
    }

    /// Settles the oldest remote position into its element.
    async fn settle_oldest<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        &mut self,
        _shared: &Shared<O, F>,
    ) -> Result<bool, Infallible> {
        while let Some(part) = self.parts.get_mut(self.next) {
            self.next += 1;
            let GatherPart::Wait(waiter) = part else { continue };
            self.receivers.settled();
            let element = match waiter.await {
                OwnedOutcome::Reply(element) => Some(element),
                OwnedOutcome::Ok
                | OwnedOutcome::Int(_)
                | OwnedOutcome::Nil
                | OwnedOutcome::Bool(_)
                | OwnedOutcome::Err(_)
                | OwnedOutcome::Stream { .. } => None,
            };
            *part = GatherPart::Settled(element);
            return Ok(true);
        }
        Ok(false)
    }
}

/// What the pump found when it asked the connection for more work.
pub(super) enum Popped {
    /// A command, its bytes held in the queue's account until the pump
    /// executed it or staged its last op (ADR-0212 D7), or a reply PARSE
    /// queued behind the replies owed before it, which takes its place in
    /// the window as one executed at dispatch; with its grant, or what its
    /// connection's account has no room for (ADR-0229 D8).
    Entry(Taken, Result<ReplyGrant, Wants>),
    /// Queue empty but replies are still pending — keep emitting.
    Empty,
    /// Queue empty and nothing pending: the pump parked itself inside the
    /// conn borrow, so a command queued after it, or a move of its slot,
    /// wakes it by id; or with an orphan's entry out, whose end wakes it.
    Park,
    /// A `Peer` run-out found no take of the inbox since its stamp: the
    /// pump waits for PARSE's next take, then reads the slot again.
    TakeWait,
    /// A draining slot read empty with no parser: the local registries
    /// dropped the first slice of its subscriptions in this step, and these
    /// are its 1→0 deltas.
    Retire(SubNotes),
    /// The slot is vacant or another generation's: the pump ends.
    Finished,
}

/// The pump's read of its queue: the oldest entry, or the empty read.
/// `done`, the command the pump executed or staged since its last pop,
/// leaves the queue's account in the same borrow (ADR-0212 D7): no await
/// lies between the two, so its release keeps its place and the pop pays
/// the slot's lookup once.
fn pop_or_quiesce<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    key: ConnKey,
    pending_empty: bool,
    done: Option<HeldCmd>,
) -> Popped {
    let takes = shared.inbox_takes.get();
    let mut released = None;
    let popped = shared.with_conn(key, |conn| {
        released = done.map(|held| conn.release_held(held, &shared.resume_owed, &shared.node));
        let next = conn.queue.pop_front();
        conn.resume_if_low(&shared.resume_owed, &shared.node);
        match next {
            Some(taken) => {
                if let (Taken::Command(_), ConnSlot::Closing { .. } | ConnSlot::Draining { .. }) =
                    (&taken, conn.slot())
                {
                    let node = &shared.node;
                    node.closed_queue_commands.set(node.closed_queue_commands.get() + 1);
                }
                let granted = conn.reserve_or_hold(Wants::ONE, pending_empty);
                if granted.is_err() {
                    let node = &shared.node;
                    node.conn_reply_holds.set(node.conn_reply_holds.get() + 1);
                }
                Popped::Entry(taken, granted)
            }
            None if pending_empty => quiesce(shared, key, conn, takes),
            None => Popped::Empty,
        }
    });
    if let Some(cmd) = released {
        shared.recycle_cmd_buf(cmd.into_buf());
    }
    popped.unwrap_or(Popped::Finished)
}

/// An executed command's bytes leave the queue's account where no pop follows
/// before the pump's next await (ADR-0249 D7).
fn release_done<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    key: ConnKey,
    kept: &mut Kept,
) {
    let Some(done) = kept.take_done() else { return };
    let release = |conn: &mut Conn| conn.release_held(done, &shared.resume_owed, &shared.node);
    if let Some(cmd) = shared.with_conn(key, release) {
        shared.recycle_cmd_buf(cmd.into_buf());
    }
}

/// The pump's empty read with nothing pending, by the slot's state: a
/// `Peer` slot runs its run-out first (ADR-0196 D2, A1.1); a draining slot
/// with no parser begins to drop the connection from the local registries,
/// in this borrow after its last dequeue, so a queued `SUBSCRIBE`'s 0→1
/// precedes the close's 1→0 in one task (ADR-0177 D2); any other parks.
fn quiesce<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    key: ConnKey,
    conn: &mut Conn,
    takes: u64,
) -> Popped {
    match conn.run_out(takes) {
        Some(RunOut::Wait) => {
            let node = &shared.node;
            node.reader_take_waits.set(node.reader_take_waits.get() + 1);
            shared.reader_waiting.set(shared.reader_waiting.get() + 1);
            return Popped::TakeWait;
        }
        Some(RunOut::Ended) | None => {}
    }
    // Canary: a pump whose queue is empty after its first reply left returns
    // and its slot vacates with it, the socket left open, so both owners
    // lose a client that still holds its connection.
    #[cfg(inf_canary_conn_owner_lost)]
    if conn.owner_lost {
        return Popped::Retire(SubNotes::default());
    }
    // Nothing is owed, so an entry still out is an orphan's: the pump waits
    // for its end, which wakes it, and its slot retires with its budget whole
    // (ADR-0249 D5).
    if conn.streams.out() > 0 && !cfg!(inf_canary_reply_exit_before_cancel) {
        return Popped::Park;
    }
    // A draining slot's run-out ended its parser above, or it waits.
    if let ConnSlot::Draining { by: ClosedBy::Plane } = conn.slot() {
        // Canary: the deltas captured at `Closed`, and no removal here.
        #[cfg(inf_canary_registry_dropped_at_closed)]
        {
            let _ = key;
            return Popped::Retire(conn.closed_notes.take().unwrap_or_default());
        }
        #[cfg(not(inf_canary_registry_dropped_at_closed))]
        return Popped::Retire(unsubscribe_closed_conn(shared, key, conn));
    }
    conn.park_idle();
    Popped::Park
}

/// What a command's name says, read once a dispatch: its registry row, and
/// whether the barrier holds it.
#[derive(Copy, Clone)]
struct Named {
    meta: Option<&'static inf_wire::CommandMeta>,
    conn_state: bool,
}

impl Named {
    /// Whether the barrier holds the command back, as its connection is owed
    /// a reply.
    fn held_back(self, window_empty: bool) -> bool {
        self.conn_state && !window_empty
    }
}

/// The barrier's one match, over the pump's one lookup of a command's name,
/// whose row it hands on. Commands that mutate connection state must
/// observe — and be observed by — their exact pipeline position (HELLO
/// switches the protocol every later reply serializes under; SELECT switches
/// the database every later command routes to; the subscribe family switches
/// what the connection receives, ADR-0248 D1), so each runs only when its
/// connection is owed no earlier reply.
#[allow(clippy::wildcard_enum_match_arm, reason = "ADR-0143: column conn_state")]
fn is_conn_state(owned: &OwnedCmd) -> Named {
    let meta = lookup(owned.arg(0));
    let conn_state = meta.is_some_and(|m| match m.id {
        CommandId::Hello | CommandId::Select => true,
        // Canaries: the subscribe family off the barrier.
        #[cfg(not(any(inf_canary_push_effective_at_dispatch, inf_canary_push_no_barrier)))]
        CommandId::Subscribe
        | CommandId::Psubscribe
        | CommandId::Unsubscribe
        | CommandId::Punsubscribe => true,
        // `INF.NS USE` switches the namespace every later command routes
        // to — the SELECT barrier class (ADR-0015 D1).
        CommandId::InfNs => owned.argc() > 1 && owned.arg(1).eq_ignore_ascii_case(b"USE"),
        _ => false,
    });
    Named { meta, conn_state }
}

/// The barrier's receipt that a subscribe-family command runs at its place
/// (ADR-0248 D1), and the grant it was dispatched with, which its first
/// window's receivers replace ([`Drained::room`]). The grant stays the pump's
/// until then, so a command that ends with no confirm step still answers with
/// it.
#[derive(Debug)]
pub(crate) struct Drained<'w> {
    receipt: DrainedWindow<'w>,
    grant: &'w mut Option<ReplyGrant>,
}

impl<'w> Drained<'w> {
    /// The receipt and the command's own grant, for a canary that confirms
    /// outside the windows.
    #[cfg(any(inf_canary_push_confirm_before_ack, inf_canary_push_unsub_at_dispatch))]
    pub(super) fn split(self) -> (DrainedWindow<'w>, ReplyGrant) {
        (self.receipt, spend(self.grant))
    }

    /// The receipt for one step of a command that takes several, the pump's
    /// window empty under each (ADR-0248 D1).
    pub(super) fn step(&mut self) -> DrainedWindow<'_> {
        DrainedWindow { window: self.receipt.window }
    }

    /// A command's receipt and `grant`, with no pump above them.
    #[cfg(test)]
    pub(super) fn over_no_window(grant: &'w mut Option<ReplyGrant>) -> Drained<'w> {
        Drained { receipt: DrainedWindow::over_no_window(), grant }
    }

    /// The receivers of the command's next window of confirmations, taken
    /// before its first effect (ADR-0249 D2, D8), the grant it was dispatched
    /// with given back for the first. The one wait inside a dispatch on its
    /// connection's own account: the pump owes nothing, so what is in the way
    /// is in the output, and the client's read ends the wait. A slot that
    /// cannot send grants at once, its confirmations dropped; `None` where the
    /// slot is vacant.
    #[must_use = "a window's receivers return to their connection's account"]
    pub(super) async fn room<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        &mut self,
        shared: &Shared<O, F>,
        key: ConnKey,
        wants: Wants,
    ) -> Option<ReplyGrant> {
        let mut held = self.grant.take();
        let mut waited = false;
        loop {
            let asked = shared.with_conn(key, |conn| conn.reserve_window(held.take(), wants))?;
            if let Ok(grant) = asked {
                return Some(grant);
            }
            if !waited {
                let node = &shared.node;
                node.conn_reply_holds.set(node.conn_reply_holds.get() + 1);
            }
            waited = true;
            park().await;
        }
    }
}

/// The barrier's receipt that its connection is owed no earlier reply.
/// Minted over an empty window, which it borrows, so no reply joins the
/// window while it lives, and only for a command the barrier's match holds.
/// A registration enters the delivery lists, and a confirmation the output,
/// only with one.
#[derive(Debug)]
pub(crate) struct DrainedWindow<'w> {
    window: core::marker::PhantomData<&'w mut ()>,
}

impl<'w> DrainedWindow<'w> {
    /// `None` over a window that owes a reply, where the barrier holds the
    /// command, and for a command it does not hold.
    fn mint(named: Named, window_empty: bool) -> Option<DrainedWindow<'w>> {
        // Canary: a receipt whatever the window owes.
        let drained = cfg!(inf_canary_push_no_barrier) || (named.conn_state && window_empty);
        drained.then_some(DrainedWindow { window: core::marker::PhantomData })
    }

    /// A receipt for a registry with no pump above it, or for a canary that
    /// moves a subscription outside the barrier.
    #[cfg(any(test, inf_canary_push_effective_at_dispatch, inf_canary_push_unsub_at_dispatch))]
    pub(crate) fn over_no_window() -> DrainedWindow<'static> {
        DrainedWindow { window: core::marker::PhantomData }
    }
}

/// Counts a subscribe-family command the barrier held (ADR-0248 D1).
fn note_barrier_hold(node: &NodeInfo, held: Named) {
    if held.meta.is_some_and(|meta| pubsub::subscribe_family(meta.id).is_some()) {
        node.pubsub_barrier_holds_cell.set(node.pubsub_barrier_holds_cell.get() + 1);
    }
}

/// The routing pass of both dispatch paths: [`route::beyond_cell`], or `None`
/// on a node that routes every key to its own cell.
#[inline]
fn routed_out<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    meta: &inf_wire::CommandMeta,
    argv: &[&[u8]],
) -> Option<Routed> {
    if shared.route_local_only {
        return None;
    }
    route::beyond_cell(shared.router, shared.cell, meta, argv)
}

/// Outcome of the short dispatch path (ADR-0258).
enum FastDispatch {
    /// Handled synchronously; `pending` updated.
    Handled,
    /// The connection is gone; the pump exits.
    ConnGone,
    /// Not a fast arm (rare shape) or no fabric credit on the first send
    /// attempt: run the async [`dispatch_one`] — the unchanged slow path.
    Fallback,
}

/// The pump's synchronous dispatch path (ADR-0258), which waits for nothing:
/// the arms that dominate the natural-routing mix — the single-owner
/// remote `Apply` and the local mirror — dispatch without constructing
/// the [`dispatch_one`] future, whose send path suspends only on
/// fabric-credit exhaustion. Guard order mirrors `dispatch_one`'s match
/// arms exactly; every other shape falls back to it
/// (`deasync_dispatch_matches_pump_semantics` pins the equivalence).
fn dispatch_one_fast<'u, O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &'u Rc<Shared<O, F>>,
    units: &'u GateUnits,
    key: ConnKey,
    owned: &OwnedCmd,
    named: Named,
    pending: &mut Window<'u>,
) -> FastDispatch {
    let meta = named.meta;
    let argc = owned.argc();
    if argc > ARGV_INLINE {
        // Wide argv (MSET…): rare — keep the heap-argv path async.
        return FastDispatch::Fallback;
    }
    let mut argv_inline: [&[u8]; ARGV_INLINE] = [b""; ARGV_INLINE];
    for (i, slot) in argv_inline[..argc].iter_mut().enumerate() {
        *slot = owned.arg(i);
    }
    let argv: &[&[u8]] = &argv_inline[..argc];
    let Some((proto, id, db, conn_ns, ns_unavailable, restricted)) = shared.with_conn(key, |c| {
        (
            c.cx.proto,
            c.cx.id,
            c.cx.db,
            c.cx.ns.named(),
            c.cx.ns.unavailable(),
            pubsub::subscriber_restricted(&c.cx),
        )
    }) else {
        return FastDispatch::ConnGone;
    };
    let origin = ExecOrigin::Conn(key.slot, key.generation);
    let well_formed = meta.is_some_and(|m| arity_ok(m, argv.len()));
    // ADR-0115: a fabric-program primitive typed by a client is unknown —
    // refused here, before any routing, so it never crosses the fabric.
    if let Some(m) = meta
        && m.flags.contains(CmdFlags::INTERNAL)
    {
        let mut reply = OpenReply::new(shared.take_reply_buf());
        crate::exec::unknown_command_reply(argv, proto, reply.reply());
        pending.push_back(PendingReply::Done(reply.finish()));
        return FastDispatch::Handled;
    }
    if let Some(meta) = meta
        && well_formed
        && ns_unavailable
        && !unavailable_default_allows(meta.id)
    {
        pending.push_back(PendingReply::Done(unavailable_default_reply(proto)));
        return FastDispatch::Handled;
    }
    if let Some(meta) = meta
        && well_formed
        // Canary: the path asks for no restriction.
        && (restricted && !cfg!(inf_canary_short_path_skips_guard))
        && let Some(reply) = restricted_reply(shared, meta, argv, proto)
    {
        // The gate must use the Redis allowlist, not "commands the plane
        // routes to the pub/sub engine": `PUBSUB`/`PUBLISH` are plane
        // pub/sub yet restricted in RESP2 subscriber mode — the old
        // predicate let them through here while `execute`'s fast path
        // refused them (found 2026-09-01 by the INFINITYD_BIN lane).
        pending.push_back(PendingReply::Done(reply));
        return FastDispatch::Handled;
    }
    if let Some(m) = meta
        && well_formed
    {
        // The program/rare arms, in dispatch_one's guard order: pub/sub,
        // NS DDL, ckpt surface, named-namespace dispatch, scatter.
        if pubsub::is_plane_pubsub(m.id)
            || (m.id == CommandId::InfNs && is_ns_ddl_sub(argv.get(1).copied()))
            || matches!(m.id, CommandId::InfCkpt | CommandId::Bgsave | CommandId::Lastsave)
            || (conn_ns.is_some() && !named.conn_state)
            || (is_scatter(m.id, argv.get(1).copied())
                && shared.cells > 1
                && !shared.route_local_only)
        {
            return FastDispatch::Fallback;
        }
        if let Some(routed) = routed_out(shared, m, argv) {
            let split = matches!(
                m.id,
                CommandId::Del
                    | CommandId::Exists
                    | CommandId::Unlink
                    | CommandId::Touch
                    | CommandId::Mget
                    | CommandId::JsonMget
                    | CommandId::Mset
                    | CommandId::Msetnx
            );
            let two_owner =
                matches!(m.id, CommandId::Rename | CommandId::Renamenx | CommandId::Copy)
                    && shared.router.cell_of(SlotRouter::slot_of(argv[1]))
                        != shared.router.cell_of(SlotRouter::slot_of(argv[2]));
            if split || two_owner {
                return FastDispatch::Fallback;
            }
            // Single-owner remote command: the hot arm. A `STREAMED` row
            // takes a stream entry of its connection before its send, which
            // gives it back unsent.
            let streamed = m.flags.contains(CmdFlags::STREAMED);
            let entry = streamed.then(|| HeldEntry::take(shared, key));
            return match try_send_apply(
                shared,
                units,
                routed.into(),
                ApplyOrigin::Client,
                proto,
                db,
                argv,
                entry,
            ) {
                SendNow::Sent(waiter) => {
                    pending.push_back(PendingReply::Remote { waiter, proto });
                    FastDispatch::Handled
                }
                SendNow::Refused(refusal) => {
                    pending.push_back(PendingReply::Done(refusal));
                    FastDispatch::Handled
                }
                SendNow::NoCredit => FastDispatch::Fallback,
            };
        }
    }
    // A name the registry missed is the async path's: its miss arm is the
    // pump's one fork to the table lane (ADR-0143 A1.5).
    if meta.is_none() {
        return FastDispatch::Fallback;
    }
    if dispatch_mirror(shared, key, named, argv, origin, proto, id, db, conn_ns, pending) {
        FastDispatch::Handled
    } else {
        FastDispatch::ConnGone
    }
}

/// A connection's pump (ADR-0177 D2): made in the step that admits the
/// connection, it serves the connection in every occupied state, running
/// the queue to its end at a close (ADR-0123 A2); from a draining slot's
/// last empty read it ends the connection's subscriptions and ships their
/// 1→0 deltas, a slice a turn (ADR-0248 D1), so one task sends the
/// connection's subscribes and their undoing in order, then vacates the
/// slot and returns: the slot and its task free together.
pub(super) async fn pump<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: Rc<Shared<O, F>>,
    key: ConnKey,
    units: GateUnits,
) {
    let Some(notes) = serve_conn(&shared, key, &units).await else { return };
    // Canary: the slot vacates before its deltas are acknowledged, so the
    // stop's barrier stops counting it with its deltas in flight.
    #[cfg(inf_canary_draining_vacates_before_acks)]
    let _ = shared.conns.borrow_mut().remove(key);
    end_closed_conn(&shared, &units, key, notes).await;
    #[cfg(not(inf_canary_draining_vacates_before_acks))]
    let slot = shared.conns.borrow_mut().remove(key);
    #[cfg(not(inf_canary_draining_vacates_before_acks))]
    if let Some(conn) = slot {
        assert!(conn.streams.out() == 0, "a slot retires with its stream budget whole");
    }
    // Canary: the pump keeps a clone of its own waker past its return, so
    // its header stays Retired and holds its class slot for good.
    #[cfg(inf_canary_conn_waker_kept)]
    core::future::poll_fn(|cx| {
        core::mem::forget(cx.waker().clone());
        core::task::Poll::Ready(())
    })
    .await;
}

/// The pump's serving loop: dispatch commands in pipeline order while one
/// of the task's gate `units` is free (a command's first leg takes it;
/// ADR-0177 D4), emit replies strictly in command order. Suspends on the
/// front reply's gate, on fabric credits, and parked when the queue is
/// empty with nothing pending; out-of-order completions
/// park in the gate until their turn. Returns the deltas of a draining
/// slot's first slice once its queue is empty, or `None` when the slot is
/// vacant.
async fn serve_conn<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    key: ConnKey,
    units: &GateUnits,
) -> Option<SubNotes> {
    let shared = Rc::clone(shared);
    let mut pending = Window::new();
    let mut kept = Kept::None;
    loop {
        // ---- dispatch: fill the window in pipeline order.
        while pending.len() < PENDING_REPLIES_MAX && units.free() > 0 {
            let (cmd, named) = match next_step(&shared, key, &mut pending, &mut kept) {
                PumpStep::Dispatch(cmd, named) => (cmd, named),
                PumpStep::Filled => continue,
                PumpStep::Emit => break,
                PumpStep::Park => {
                    park().await;
                    // Canary: the pump sleeps on while a stream of its waits
                    // for its turn, the command it holds with it.
                    #[cfg(inf_canary_reply_pump_parks_at_cursor)]
                    while shared.with_conn(key, |conn| conn.step_waits()) == Some(true) {
                        park().await;
                    }
                    continue;
                }
                PumpStep::TakeWait => {
                    shared.reader_waiters.wait(()).await;
                    shared.reader_waiting.set(shared.reader_waiting.get() - 1);
                    continue;
                }
                PumpStep::Retire(notes) => return Some(notes),
                PumpStep::Finished => return None,
            };
            // The short path (ADR-0258): hot arms dispatch without
            // constructing the `dispatch_one` future; rare shapes and
            // credit exhaustion fall back to the async path unchanged.
            let handled = if shared.deasync_dispatch.get() {
                match dispatch_one_fast(&shared, units, key, &cmd, named, &mut pending) {
                    FastDispatch::Handled => true,
                    FastDispatch::ConnGone => return None,
                    FastDispatch::Fallback => false,
                }
            } else {
                false
            };
            if !handled {
                match dispatch_one(&shared, units, key, &cmd, named, &mut pending).await {
                    Dispatched::Done => {}
                    Dispatched::Held => {
                        kept = Kept::paced(cmd, &mut pending);
                        break;
                    }
                    Dispatched::NoRoom(hold) => {
                        kept = Kept::for_room(&shared.node, cmd, hold);
                        continue;
                    }
                    Dispatched::Vacant => return None,
                }
            }
            debug_assert!(pending.grant.is_none(), "a dispatched command spent its grant");
            // Executed, or its last op staged: its bytes leave the queue's
            // account (ADR-0229 D7) at the next pop, before any await, and a
            // stopped reader at both low waters resumes. Its flat buffer then
            // recycles: an op borrows its arguments until its send alone
            // (ADR-0120 A1), and nothing borrows `cmd` past this point.
            kept = Kept::Done(cmd);
        }
        release_done(&shared, key, &mut kept);

        // ---- emit: the settled replies at the window's front, in one lend of
        // the connection; only an open front suspends the pump. A closing or
        // draining slot drops the replies and the pump goes on; only a vacant
        // slot ends it.
        // The run's end is moved out of whole before a wait: a slot holds one
        // for each connection, and would carry it at every suspension.
        let Some((opened, grant)) = (match lend_run(&shared, key, &mut pending).await {
            RunEnd::Left => continue,
            RunEnd::Vacant => return None,
            RunEnd::Waits => None,
            RunEnd::Opened(opened, grant) => Some((opened, grant)),
        }) else {
            if !emit_front(&shared, key, &mut pending).await {
                return None;
            }
            continue;
        };
        if !emit_stream(&shared, key, opened, grant).await {
            return None;
        }
    }
}

/// What ended a run of replies.
enum RunEnd {
    /// It left its replies in the output, or none was owed: the queue is read
    /// before the next front is waited for, whatever that front is.
    Left,
    /// The front settles in steps of its own, which take it from the window.
    Waits,
    /// The front's op was answered with a stream, which relays at its turn.
    Opened(Opened, ReplyGrant),
    /// The slot is vacant.
    Vacant,
}

/// One run of replies, in one lend of the connection a poll.
fn lend_run<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    key: ConnKey,
    window: &mut Window<'_>,
) -> impl Future<Output = RunEnd> {
    poll_fn(move |cx| {
        let emits = |conn: &mut Conn| emit_run(&Beside::of(shared), conn, window, cx);
        shared.with_conn(key, emits).unwrap_or(Poll::Ready(RunEnd::Vacant))
    })
}

/// Emits the settled replies at the window's front, in command order, in the
/// one lend of `conn` its caller holds. Pending where the front is open and no
/// reply left in this run: its waker then stands at the front's op. A run that
/// left a reply never waits, so no command that could go stays unread behind
/// an open front; so it takes no stream either, whose relay waits.
fn emit_run<'u, O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    beside: &Beside<'_, O, F>,
    conn: &mut Conn,
    window: &mut Window<'u>,
    cx: &mut Context<'_>,
) -> Poll<RunEnd> {
    // Canary: the run ends at an open front with no waker of its own there.
    #[cfg(inf_canary_run_drops_the_wake)]
    let cx = &mut Context::from_waker(core::task::Waker::noop());
    let mut left = false;
    while let Some((front, _)) = window.owed.front_mut() {
        // Looked at in its place, so an open front moves nothing.
        let (reply, grant) = match front {
            PendingReply::Done(_) => {
                let Some((PendingReply::Done(reply), grant)) = window.owed.pop_front() else {
                    break;
                };
                (reply, grant)
            }
            PendingReply::Remote { waiter, proto } => {
                let stays = |outcome: &OwnedOutcome| {
                    (left && matches!(outcome, OwnedOutcome::Stream { .. })).then_some(())
                };
                let Poll::Ready(Ok(outcome)) = waiter.poll_unless(cx, stays) else {
                    // Canary: a settled reply passes the open front.
                    #[cfg(inf_canary_run_emits_any_settled)]
                    if window.a_settled_one_passes(cx) {
                        continue;
                    }
                    // Canary: the run waits at the open front, the queue unread.
                    let reads = left && !cfg!(inf_canary_run_sleeps_unread);
                    return if reads { Poll::Ready(RunEnd::Left) } else { Poll::Pending };
                };
                // The plant: a streamed frame's bulk header written at its
                // open, from the frame's length.
                #[cfg(inf_canary_reply_early_bulk_header)]
                if let OwnedOutcome::Stream { length, .. } = &outcome {
                    conn.early_bulk_header_for_plant(*length);
                }
                let proto = *proto;
                let Some((_, grant)) = window.owed.pop_front() else { break };
                match answered(beside, outcome, proto) {
                    Answered::Whole(reply) => (reply, grant),
                    Answered::Stream(opened) => {
                        return Poll::Ready(RunEnd::Opened(opened, grant));
                    }
                }
            }
            PendingReply::Published { .. }
            | PendingReply::Counted(_)
            | PendingReply::Gather(_)
            | PendingReply::AllOk(_)
            | PendingReply::Durable { .. } => return ends_at_steps(left),
            #[cfg(feature = "query")]
            PendingReply::Opened(_) => return ends_at_steps(left),
            #[cfg(feature = "doc")]
            PendingReply::JsonGather(_) => return ends_at_steps(left),
        };
        conn.emit(grant, &reply);
        beside.recycle_reply_buf(reply.into_bytes());
        left = true;
    }
    Poll::Ready(RunEnd::Left)
}

/// A run's end at a front that settles in steps of its own: the pump takes it
/// next, unless a reply `left` before it.
fn ends_at_steps(left: bool) -> Poll<RunEnd> {
    Poll::Ready(if left { RunEnd::Left } else { RunEnd::Waits })
}

/// What a remote op's first outcome makes its reply.
enum Answered {
    /// The bytes the connection writes next.
    Whole(OwnedReply),
    /// A stream at its owner, whose relay writes them.
    Stream(Opened),
}

/// Reads a remote op's first outcome, at its connection's head.
fn answered<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    beside: &Beside<'_, O, F>,
    outcome: OwnedOutcome,
    proto: Protocol,
) -> Answered {
    match outcome {
        // No byte of the frame enters `out` at the open: its bulk header
        // leads the first chunk, so a stream lost before it answers one whole
        // error (ADR-0249 D4).
        OwnedOutcome::Stream { entry, length: _ } => {
            Answered::Stream(Opened { entry, head: RelayHead::None, proto })
        }
        whole @ (OwnedOutcome::Ok
        | OwnedOutcome::Reply(_)
        | OwnedOutcome::Int(_)
        | OwnedOutcome::Nil
        | OwnedOutcome::Bool(_)
        | OwnedOutcome::Err(_)) => Answered::Whole(render_outcome(beside, whole, proto)),
    }
}

/// The pump's one slot between two reads of its queue. The pop that takes an
/// entry releases the command before it, so the states never coexist.
enum Kept {
    None,
    /// A command executed or staged, its bytes still in the queue's account:
    /// its release is folded into the next pop's borrow, else the window's
    /// end.
    Done(HeldCmd),
    /// A conn-state command behind the barrier, its receiver promised.
    Barrier(HeldCmd, ReplyGrant),
    /// A command that waits for its connection's next reply
    /// ([`Dispatched::Held`]): dispatched again after it.
    Paced(HeldCmd, ReplyGrant),
    /// An entry its connection's reply account had no room for (ADR-0229
    /// D8): nothing of it is sent, executed or taken, it stays charged to the
    /// queue, and nothing behind it is dispatched.
    Held {
        taken: Taken,
        wants: Wants,
    },
}

impl Kept {
    /// The held command with its grant, taken back from the window.
    fn paced(cmd: HeldCmd, window: &mut Window<'_>) -> Kept {
        Kept::Paced(cmd, spend(&mut window.grant))
    }

    /// A gather with no room for its legs, kept as a command popped with none
    /// is, its reservation tried again with the wants of them all.
    fn for_room(node: &NodeInfo, cmd: HeldCmd, hold: Hold) -> Kept {
        node.conn_reply_holds.set(node.conn_reply_holds.get() + 1);
        Kept::Held { taken: Taken::Command(cmd), wants: hold.wants() }
    }

    fn take_done(&mut self) -> Option<HeldCmd> {
        match core::mem::replace(self, Kept::None) {
            Kept::Done(cmd) => Some(cmd),
            other @ (Kept::None | Kept::Barrier(..) | Kept::Paced(..) | Kept::Held { .. }) => {
                *self = other;
                None
            }
        }
    }
}

/// What the pump does next, from its slot and its queue.
enum PumpStep {
    /// Dispatch this command, its name read: the window holds its grant.
    Dispatch(HeldCmd, Named),
    /// A queued reply took its place in the window: read on.
    Filled,
    /// Nothing more is dispatched before an emit.
    Emit,
    /// The pump sleeps until it is woken by id: idle, or with a held entry
    /// and nothing in its window.
    Park,
    TakeWait,
    Retire(SubNotes),
    Finished,
}

/// The pump's next entry in pipeline order: the one its slot keeps, a held
/// one's reservation tried again, else the queue's oldest.
fn next_step<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    key: ConnKey,
    window: &mut Window<'_>,
    kept: &mut Kept,
) -> PumpStep {
    let window_empty = window.is_empty();
    let done = match core::mem::replace(kept, Kept::None) {
        Kept::None => None,
        Kept::Done(cmd) => Some(cmd),
        Kept::Barrier(cmd, grant) => {
            return admit(shared, window, kept, (Taken::Command(cmd), Ok(grant)), false);
        }
        Kept::Paced(cmd, grant) => {
            window.grant = Some(grant);
            let named = is_conn_state(&cmd);
            return PumpStep::Dispatch(cmd, named);
        }
        Kept::Held { taken, wants } => {
            let retry = |conn: &mut Conn| conn.reserve_held(wants, window_empty);
            let Some(granted) = shared.with_conn(key, retry) else { return PumpStep::Finished };
            return admit(shared, window, kept, (taken, granted), true);
        }
    };
    match pop_or_quiesce(shared, key, window_empty, done) {
        // A command that nothing holds goes on from here, not through a call
        // of `admit`: that is every command but a few.
        Popped::Entry(Taken::Command(cmd), Ok(grant)) => {
            let named = is_conn_state(&cmd);
            if named.held_back(window_empty) {
                return admit(shared, window, kept, (Taken::Command(cmd), Ok(grant)), true);
            }
            window.grant = Some(grant);
            PumpStep::Dispatch(cmd, named)
        }
        Popped::Entry(taken, granted) => admit(shared, window, kept, (taken, granted), true),
        Popped::Empty => PumpStep::Emit,
        Popped::Park => PumpStep::Park,
        Popped::TakeWait => PumpStep::TakeWait,
        Popped::Retire(notes) => PumpStep::Retire(notes),
        Popped::Finished => PumpStep::Finished,
    }
}

/// Where an entry goes with its grant, or with the wants its connection's
/// account has no room for; `fresh` where the pump reads it the first time.
#[inline(never)]
fn admit<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    window: &mut Window<'_>,
    kept: &mut Kept,
    entry: (Taken, Result<ReplyGrant, Wants>),
    fresh: bool,
) -> PumpStep {
    let window_empty = window.is_empty();
    match entry {
        (taken, Err(wants)) => {
            *kept = Kept::Held { taken, wants };
            // Canaries: the held command stops the pump's emits.
            let sleeps = window_empty
                || cfg!(inf_canary_reply_wait_inside_dispatch)
                || cfg!(inf_canary_reply_held_sleeps_in_window);
            if sleeps { PumpStep::Park } else { PumpStep::Emit }
        }
        // No barrier: a conn-state command is read from commands.
        (Taken::Reply(reply), Ok(grant)) => {
            window.owed.push_back((PendingReply::Done(reply), grant));
            PumpStep::Filled
        }
        (Taken::Command(cmd), Ok(grant)) => {
            let named = is_conn_state(&cmd);
            if named.held_back(window_empty) {
                if fresh {
                    note_barrier_hold(&shared.node, named);
                }
                debug_assert!(!window_empty, "a command is held behind a reply still owed");
                *kept = Kept::Barrier(cmd, grant);
                return PumpStep::Emit;
            }
            window.grant = Some(grant);
            PumpStep::Dispatch(cmd, named)
        }
    }
}

/// Takes the window's front and emits it once it settled, in pipeline order.
/// False when the slot is vacant.
async fn emit_front<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    key: ConnKey,
    window: &mut Window<'_>,
) -> bool {
    let Some((front, grant)) = window.owed.pop_front() else { return true };
    let mut grant = Some(grant);
    let settled = settle_reply(shared, key, front, &mut grant).await;
    write_settled(shared, key, settled, grant)
}

/// Emits an op's stream at its connection's head (ADR-0249 D4, D5). False when
/// the slot is vacant.
async fn emit_stream<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    key: ConnKey,
    opened: Opened,
    grant: ReplyGrant,
) -> bool {
    let mut grant = Some(grant);
    let settled = relay(shared, key, opened, &mut grant).await;
    write_settled(shared, key, settled, grant)
}

/// Writes what the window's front settled to. False when the slot is vacant.
fn write_settled<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    key: ConnKey,
    settled: Settled,
    grant: Option<ReplyGrant>,
) -> bool {
    let closes = matches!(settled, Settled::Close);
    let vacant = match (settled, grant) {
        (Settled::Reply(reply), Some(grant)) => {
            let emitted = shared.with_conn(key, |conn| conn.emit(grant, &reply));
            shared.recycle_reply_buf(reply.into_bytes());
            return !matches!(emitted, Some(Emitted::Vacant) | None);
        }
        (Settled::Published { count, sequence }, Some(grant)) => {
            let emit = |conn: &mut Conn| conn.emit_published(grant, &count, sequence);
            let emitted = shared.with_conn(key, emit);
            shared.recycle_reply_buf(count.into_bytes());
            matches!(emitted, Some(Emitted::Vacant) | None)
        }
        (Settled::Reply(_) | Settled::Published { .. }, None) => {
            debug_assert!(false, "a reply is settled with its grant");
            return true;
        }
        // A stream that ended before its last chunk gives its grant back.
        (Settled::Done | Settled::Close, Some(grant)) => {
            shared.with_conn(key, |conn| conn.give_back(grant)).is_none()
        }
        (Settled::Done | Settled::Close, None) => false,
        (Settled::Vacant, _) => true,
    };
    if closes && !vacant {
        let _ = shared.with_conn(key, Conn::cut_output);
        close_after_reply(shared, key);
    }
    !vacant
}

/// How a reply slot settled at its connection's head.
pub(super) enum Settled {
    /// The bytes the connection writes next: a reply, or a streamed op's
    /// first outcome that is no stream, or its stream lost before a byte of
    /// it entered `out`.
    Reply(OwnedReply),
    /// A subscribed connection's publish: its count, and after it the own
    /// frames held under `sequence`.
    Published { count: OwnedReply, sequence: u64 },
    /// A streamed reply's bytes are in `out`, or the connection closed and
    /// its stream ended.
    Done,
    /// A byte of a streamed reply entered `out` and its stream was lost:
    /// the connection closes after those bytes (ADR-0229 D4).
    Close,
    /// The slot is vacant: the pump ends.
    Vacant,
}

/// Resolves one reply slot, in pipeline order, at its connection's head: a
/// parked remote outcome is awaited here, so only a genuinely outstanding
/// front suspends the pump, and a streamed op's stream is pulled into `out`
/// (ADR-0229 D4, D5), whose last chunk spends `grant`.
pub(super) async fn settle_reply<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    key: ConnKey,
    front: PendingReply<'_>,
    grant: &mut Option<ReplyGrant>,
) -> Settled {
    let reply = match front {
        PendingReply::Done(reply) => reply,
        PendingReply::Remote { waiter, proto } => {
            match answered(&Beside::of(shared), waiter.await, proto) {
                Answered::Whole(reply) => reply,
                Answered::Stream(opened) => return relay(shared, key, opened, grant).await,
            }
        }
        #[cfg(feature = "query")]
        PendingReply::Opened(opened) => return relay(shared, key, *opened, grant).await,
        PendingReply::Published { count, sequence } => {
            let count = match count {
                PublishCount::Local(legs) => legs.finish(shared).await,
                PublishCount::Remote { waiter, proto } => {
                    render_outcome(&Beside::of(shared), waiter.await, proto)
                }
            };
            // Every cell delivered before it answered, this one too, so the
            // own frames are held by now or there are none.
            return Settled::Published { count, sequence };
        }
        PendingReply::Counted(legs) => legs.finish(shared).await,
        PendingReply::Gather(legs) => legs.finish(shared).await,
        #[cfg(feature = "doc")]
        PendingReply::JsonGather(gather) => {
            #[cfg(inf_canary_reply_leg_by_measured_length)]
            receivers_at_the_answer_for_plant(shared, key, gather.legs_for_plant()).await;
            gather.finish(shared).await
        }
        PendingReply::Durable { seq, reply } => {
            let waiter = {
                let durable = shared.durable.borrow();
                let cell = durable.as_ref().expect("a durable entry implies the durable plane");
                cell.ack_gate.wait_for(seq)
            };
            waiter.await;
            reply
        }
        PendingReply::AllOk(legs) => legs.finish(shared).await,
    };
    Settled::Reply(reply)
}

/// The plant `reply_leg_by_measured_length`: a gather at its connection's
/// head takes a receiver for each leg past its first as that leg is answered,
/// and waits for the client's read where none is free.
#[cfg(all(feature = "doc", inf_canary_reply_leg_by_measured_length))]
async fn receivers_at_the_answer_for_plant<O: PlaneObserver + 'static, F: SegmentFs + Clone>(
    shared: &Shared<O, F>,
    key: ConnKey,
    legs: usize,
) where
    F: 'static,
{
    let mut taken = Vec::new();
    while taken.len() + 1 < legs {
        match shared.with_conn(key, |conn| conn.reserve_or_hold(Wants::ONE, true)) {
            Some(Ok(grant)) => taken.push(grant),
            Some(Err(_)) => park().await,
            None => return,
        }
    }
    for grant in taken {
        let _ = shared.with_conn(key, |conn| conn.give_back(grant));
    }
}

/// Keyspace-wide commands that must scatter across all cells on a
/// multi-cell node (M1-S02). `sub` is argv[1] when present: CONFIG SET /
/// RESETSTAT and INF.NS CREATE / DROP mutate per-cell state (typed config,
/// namespace registries — M1-E3/E4) and fan out AllOk; their read forms
/// stay local.
#[allow(clippy::wildcard_enum_match_arm, reason = "ADR-0143: column scatter")]
pub(super) fn is_scatter(id: CommandId, sub: Option<&[u8]>) -> bool {
    match id {
        CommandId::Dbsize
        | CommandId::Keys
        | CommandId::Scan
        | CommandId::Flushdb
        | CommandId::Flushall
        | CommandId::Randomkey => true,
        CommandId::Config => sub.is_some_and(|s| {
            s.eq_ignore_ascii_case(b"SET") || s.eq_ignore_ascii_case(b"RESETSTAT")
        }),
        // INF.NS DDL is a program (`program_ns_ddl`), routed ahead of the
        // scatter arm on every node shape — never a scatter (L13 style
        // row: the scatter arm's `InfNs` case was dead).
        _ => false,
    }
}

/// Peer legs for one scatter-mutator fan. A variadic `CONFIG SET` chunks
/// its pairs so every leg stays under the fabric codec's `MAX_APPLY_ARGS`
/// (review of 2026-08-30, H1 / F-L13-01: at ≥ 8 pairs every peer leg was
/// refused at the encoder and silently dropped — `+OK` with the peers
/// never told); every other mutator fans its argv whole (bounded arity).
/// Chunks land on each peer in ring-FIFO order and re-validate against
/// the same config table, so a locally-validated command cannot fail a
/// chunk; cross-chunk atomicity per peer matches the fan's existing
/// cross-cell eventual semantics (ADR-0098).
fn scatter_fan_legs<'a>(id: CommandId, argv: &[&'a [u8]]) -> Vec<Vec<&'a [u8]>> {
    const PAIRS_PER_LEG: usize = (MAX_APPLY_ARGS - 2) / 2;
    if id == CommandId::Config
        && argv.len() > MAX_APPLY_ARGS
        && argv.get(1).is_some_and(|s| s.eq_ignore_ascii_case(b"SET"))
    {
        return argv[2..]
            .chunks(2 * PAIRS_PER_LEG)
            .map(|pairs| {
                let mut leg = Vec::with_capacity(2 + pairs.len());
                leg.push(argv[0]);
                leg.push(argv[1]);
                leg.extend_from_slice(pairs);
                leg
            })
            .collect();
    }
    vec![argv.to_vec()]
}

/// `INF.NS` subcommands that ride the pump's DDL program: CREATE, DROP
/// and SET (SET's hot-reload mutates registries on every cell and
/// persists the catalog — DDL semantics exactly).
fn is_ns_ddl_sub(sub: Option<&[u8]>) -> bool {
    sub.is_some_and(|s| {
        s.eq_ignore_ascii_case(b"CREATE")
            || s.eq_ignore_ascii_case(b"DROP")
            || s.eq_ignore_ascii_case(b"SET")
    })
}

/// A command's argv views: in place for the common arity, on the heap for a
/// wide command (`MSET`…). One variant's room, since each connection's pump
/// keeps it (L5).
#[allow(clippy::large_enum_variant, reason = "the inline views save the common command a heap")]
enum ArgvViews<'a> {
    Inline([&'a [u8]; ARGV_INLINE]),
    Wide(Vec<&'a [u8]>),
}

impl<'a> ArgvViews<'a> {
    fn new() -> ArgvViews<'a> {
        ArgvViews::Inline([b""; ARGV_INLINE])
    }

    fn of(&mut self, owned: &'a OwnedCmd) -> &[&'a [u8]] {
        let argc = owned.argc();
        if argc > ARGV_INLINE {
            *self = ArgvViews::Wide(owned.slices());
        }
        match self {
            ArgvViews::Inline(views) => {
                for (i, view) in views[..argc].iter_mut().enumerate() {
                    *view = owned.arg(i);
                }
                &views[..argc]
            }
            ArgvViews::Wide(views) => views,
        }
    }
}

/// Dispatch one command: execute locally into a `Done` slot, or ship its
/// remote ops (suspending only on fabric credits — backpressure, never
/// unbounded queueing) and stage the reply waiter. Multi-key commands split
/// per key; RENAME/RENAMENX/COPY across two owners and keyspace-wide
/// commands run as inline fabric programs (M1-S02).
async fn dispatch_one<'u, O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &'u Rc<Shared<O, F>>,
    units: &'u GateUnits,
    key: ConnKey,
    owned: &OwnedCmd,
    named: Named,
    pending: &mut Window<'u>,
) -> Dispatched {
    let meta = named.meta;
    let mut views = ArgvViews::new();
    let argv = views.of(owned);
    // One slab lookup per command: execution context + subscriber
    // restriction together (was two separate `with_conn` walks).
    let Some((proto, id, db, conn_ns, ns_unavailable, restricted)) = shared.with_conn(key, |c| {
        (
            c.cx.proto,
            c.cx.id,
            c.cx.db,
            c.cx.ns.named(),
            c.cx.ns.unavailable(),
            pubsub::subscriber_restricted(&c.cx),
        )
    }) else {
        return Dispatched::Vacant;
    };
    let origin = ExecOrigin::Conn(key.slot, key.generation);

    let well_formed = meta.is_some_and(|m| arity_ok(m, argv.len()));
    // ADR-0115: as on the fast path — unknown before any routing.
    if let Some(m) = meta
        && m.flags.contains(CmdFlags::INTERNAL)
    {
        let mut reply = OpenReply::new(shared.take_reply_buf());
        crate::exec::unknown_command_reply(argv, proto, reply.reply());
        pending.push_back(PendingReply::Done(reply.finish()));
        return Dispatched::Done;
    }
    if let Some(meta) = meta
        && well_formed
        && ns_unavailable
        && !unavailable_default_allows(meta.id)
    {
        pending.push_back(PendingReply::Done(unavailable_default_reply(proto)));
        return Dispatched::Done;
    }
    // M1-S10: RESP2 subscriber-mode restriction for pump-dispatched
    // commands — the fast path checks inside `execute`, but commands
    // landing here would otherwise run under a synthesized ConnCx without
    // the subscription state (remote Apply, scatter legs). The predicate
    // is the Redis allowlist, not `is_plane_pubsub`: `PUBSUB`/`PUBLISH`
    // are plane pub/sub yet restricted in RESP2 subscriber mode (found
    // 2026-09-01 by the INFINITYD_BIN lane, matrix case `PUBSUB
    // CHANNELS`).
    if let Some(meta) = meta
        && well_formed
        && restricted
        && let Some(reply) = restricted_reply(shared, meta, argv, proto)
    {
        pending.push_back(PendingReply::Done(reply));
        return Dispatched::Done;
    }
    // One routing pass a command, for each arm below: whether a key is
    // another cell's, and the first key's owner and slot.
    let routed = meta.filter(|_| well_formed).and_then(|m| routed_out(shared, m, argv));
    let has_remote_key = routed.is_some();
    let owner_of = |k: &[u8]| shared.router.cell_of(SlotRouter::slot_of(k));
    match meta {
        Some(meta) if well_formed && pubsub::is_plane_pubsub(meta.id) => {
            // Canary: the command takes effect at its dispatch, and its
            // confirmation waits for its turn in the window.
            #[cfg(inf_canary_push_effective_at_dispatch)]
            if let Some((verb, kind)) = pubsub::subscribe_family(meta.id) {
                let step = (verb, kind, &argv[1..]);
                let live = push_plants::effective_at_dispatch(shared, units, key, step, pending);
                return Dispatched::ran(live.await);
            }
            if let Some((verb, kind)) = pubsub::subscribe_family(meta.id)
                && let Some(drained) = pending.drained(named)
            {
                let live = match verb {
                    // Canary: confirmed ahead of its deltas.
                    #[cfg(inf_canary_push_confirm_before_ack)]
                    SubVerb::Subscribe => {
                        push_plants::confirm_before_ack(
                            shared,
                            units,
                            key,
                            kind,
                            &argv[1..],
                            drained,
                        )
                        .await
                    }
                    #[cfg(not(inf_canary_push_confirm_before_ack))]
                    SubVerb::Subscribe => {
                        match subscribe(shared, units, key, kind, &argv[1..], drained).await {
                            Subscribed::Confirmed => true,
                            Subscribed::Vacant => false,
                            Subscribed::Refused(refusal) => {
                                let reply = error_reply(shared, proto, refusal.render());
                                pending.push_back(PendingReply::Done(reply));
                                true
                            }
                        }
                    }
                    // Canary: out of the lists at its dispatch, confirmed
                    // behind its deltas' acks.
                    #[cfg(inf_canary_push_unsub_at_dispatch)]
                    SubVerb::Unsubscribe => {
                        let names = &argv[1..];
                        push_plants::unsub_at_dispatch(shared, units, key, kind, names, drained)
                            .await
                    }
                    #[cfg(not(inf_canary_push_unsub_at_dispatch))]
                    SubVerb::Unsubscribe => {
                        unsubscribe(shared, units, key, kind, &argv[1..], drained).await
                    }
                };
                return Dispatched::ran(live);
            }
            let caller = (&mut *pending, key);
            let answered = dispatch_pubsub(shared, units, caller, meta.id, argv, proto).await;
            return pending.join(answered);
        }
        // Namespace DDL (ADR-0189 D2, D5): each subcommand in its
        // program's order (`program_ns_ddl`, `program_ns_drop`) — on every
        // node shape (1-cell included), which is why `needs_fabric` routes
        // all INF.NS here.
        Some(meta)
            if well_formed
                && meta.id == CommandId::InfNs
                && is_ns_ddl_sub(argv.get(1).copied()) =>
        {
            let Some(own) = pending.own_done(shared, conn_ns) else { return Dispatched::Held };
            let reply = program_ns_ddl(shared, units, own, proto, argv).await;
            pending.push_back(PendingReply::Done(reply));
        }
        // Checkpoint operator surface (M2-S20, ADR-0021 D6).
        Some(meta)
            if well_formed
                && matches!(
                    meta.id,
                    CommandId::InfCkpt | CommandId::Bgsave | CommandId::Lastsave
                ) =>
        {
            let Some(own) = pending.own_done(shared, conn_ns) else { return Dispatched::Held };
            let reply = program_ckpt(shared, own, proto, meta.id, argv).await;
            pending.push_back(PendingReply::Done(reply));
        }
        // Named-namespace commands (ADR-0015 D1): single-owner shape — local
        // execution with durable admission/emission/gating, or a whole-argv
        // `ApplyNs` to the owning cell. Conn-state (SELECT/HELLO/USE) falls
        // through to the mirror arm below. `CONFIG SET`/`RESETSTAT` are
        // node-wide hot-per-cell keys whatever namespace the connection
        // selected — they belong to the scatter arm below (here, a
        // namespace-bound connection would apply them to its own cell
        // only). `FLUSHALL` is node-wide whatever the connection selected,
        // for the same reason (here, it would reply `+OK` having flushed
        // one cell of `cells`); `FLUSHDB` stays here — under a named
        // namespace it means "flush the namespace", which `execute` refuses
        // typed (ADR-0015). `SCAN`/`KEYS`/`RANDOMKEY` stay here too:
        // `dispatch_ns` scatters them namespace-aware.
        Some(meta)
            if well_formed
                && conn_ns.is_some()
                && !named.conn_state
                && !(matches!(meta.id, CommandId::Config | CommandId::Flushall)
                    && is_scatter(meta.id, argv.get(1).copied())) =>
        {
            let ns = conn_ns.expect("guarded");
            return dispatch_ns(shared, units, key, origin, meta, argv, proto, id, db, ns, pending)
                .await;
        }
        Some(meta)
            if well_formed
                && is_scatter(meta.id, argv.get(1).copied())
                && shared.cells > 1
                && !shared.route_local_only =>
        {
            // From a named namespace a node setting comes here, or a refused
            // `FLUSHALL`.
            let Some(own) = pending.own_done(shared, conn_ns) else { return Dispatched::Held };
            let caller = (&mut *pending, key);
            let answered =
                dispatch_scatter(shared, units, own, caller, meta.id, origin, proto, id, db, argv)
                    .await;
            return pending.join(answered);
        }
        Some(meta)
            if well_formed
                && matches!(
                    meta.id,
                    CommandId::Del | CommandId::Exists | CommandId::Unlink | CommandId::Touch
                )
                && has_remote_key =>
        {
            // Per-key split: local keys count at dispatch, remote keys ride
            // typed Apply replies. Applies leave in argv order (per-key
            // order rides the destination ring FIFO).
            let name: &[u8] = argv[0];
            let receivers = pending.fan(shared, key, remote_legs(shared, argv[1..].iter()));
            let mut legs = CountedLegs::new(0, proto, receivers);
            let mut acc: i64 = 0;
            for k in &argv[1..] {
                if shared.router.is_local(k, shared.cell) {
                    acc += shared.apply_counted(origin, name, k, db);
                    continue;
                }
                let leg: [&[u8]; 2] = [name, k];
                if !legs.send(shared, units, owner_of(k), ApplyOrigin::Client, db, &leg).await {
                    break;
                }
            }
            legs.add(acc);
            pending.push_back(PendingReply::Counted(legs));
        }
        Some(meta) if well_formed && meta.id == CommandId::Mget && has_remote_key => {
            let legs = pending.fan(shared, key, remote_legs(shared, argv[1..].iter()));
            pending.push_back(gather_mget(shared, units, origin, proto, id, db, argv, legs).await);
        }
        #[cfg(feature = "doc")]
        Some(meta) if well_formed && meta.id == CommandId::JsonMget && has_remote_key => {
            let target = GatherTarget { origin, proto, id, db, scope: ScatterScope::Db };
            let caller = (&mut *pending, key);
            let answered = json_gather(shared, units, caller, target, meta, argv).await;
            return pending.join(answered);
        }
        Some(meta) if well_formed && meta.id == CommandId::Mset && has_remote_key => {
            let keys = argv[1..].iter().step_by(2);
            let legs = pending.fan(shared, key, remote_legs(shared, keys));
            pending.push_back(program_mset(shared, units, origin, proto, id, db, argv, legs).await);
        }
        Some(meta) if well_formed && meta.id == CommandId::Msetnx && has_remote_key => {
            let reply = program_msetnx(shared, units, origin, proto, id, db, argv).await;
            pending.push_back(PendingReply::Done(reply));
        }
        Some(meta)
            if well_formed
                && matches!(meta.id, CommandId::Rename | CommandId::Renamenx | CommandId::Copy)
                && has_remote_key
                && owner_of(argv[1]) != owner_of(argv[2]) =>
        {
            // Two owners: the read(+delete)/write fabric program. Same-owner
            // pairs fall through to the whole-argv Apply below (atomic at
            // that cell).
            let reply = program_move(shared, units, origin, proto, id, db, meta.id, argv).await;
            pending.push_back(PendingReply::Done(reply));
        }
        Some(meta) if let Some(routed) = routed => {
            // Single-owner remote command: ship the whole argv; the owner
            // executes and returns its raw RESP reply, or a `STREAMED`
            // row's stream.
            let scope = ScatterScope::Db;
            let streamed = meta.flags.contains(CmdFlags::STREAMED);
            let entry = streamed.then(|| HeldEntry::take(shared, key));
            let to = routed.into();
            pending.push_back(send_whole(shared, units, to, proto, db, scope, argv, entry).await);
        }
        // The fork at the pump: a name the registry missed runs in the table
        // lane when the table holds it (ADR-0143 A1.5).
        None => {
            // command-predicate-allow: the fork, the pump's miss arm
            let Some(row) = inf_wire::resolve_name(shared.table_index(), argv[0]) else {
                return Dispatched::ran(dispatch_mirror(
                    shared, key, named, argv, origin, proto, id, db, conn_ns, pending,
                ));
            };
            let Some(own) = pending.own_done(shared, conn_ns) else { return Dispatched::Held };
            let caller = (&mut *pending, key);
            let Some(answered) =
                super::table_lane::dispatch_table(shared, units, own, caller, row, argv).await
            else {
                return Dispatched::Vacant;
            };
            return pending.join(answered);
        }
        Some(_) => {
            return Dispatched::ran(dispatch_mirror(
                shared, key, named, argv, origin, proto, id, db, conn_ns, pending,
            ));
        }
    }
    Dispatched::Done
}

/// The legs of a fan that sends one a key of another cell's, counted up to
/// the most receivers a fan takes.
fn remote_legs<'k, O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static, K>(
    shared: &Shared<O, F>,
    keys: K,
) -> usize
where
    K: Iterator<Item = &'k &'k [u8]>,
{
    let remote = keys.filter(|key| !shared.router.is_local(key, shared.cell));
    remote.take(GATE_UNITS_PER_CONN_TASK as usize).count()
}

/// The keyspace-wide scatter programs of `dispatch_one` (`is_scatter`):
/// a counted `DBSIZE`, the all-or-nothing per-cell mutators, and the
/// `KEYS`/`SCAN`/`RANDOMKEY` folds. Returns the reply slot to stage, or the
/// hold of a `KEYS`.
#[allow(clippy::too_many_arguments, reason = "the dispatch context, not an API surface")]
#[allow(clippy::wildcard_enum_match_arm, reason = "ADR-0143: column scatter")]
pub(super) async fn dispatch_scatter<
    'u,
    O: PlaneObserver + 'static,
    F: SegmentFs + Clone + 'static,
>(
    shared: &'u Rc<Shared<O, F>>,
    units: &'u GateUnits,
    _own: OwnDone,
    (window, key): (&mut Window<'u>, ConnKey),
    cmd: CommandId,
    origin: ExecOrigin,
    proto: Protocol,
    id: u64,
    db: u16,
    argv: &[&[u8]],
) -> Result<PendingReply<'u>, Hold> {
    let scope = ScatterScope::Db;
    Ok(match cmd {
        CommandId::Dbsize => {
            let peers = peer_cells(shared);
            let receivers = window.fan(shared, key, peers.len());
            let mut legs = CountedLegs::new(shared.apply_dbsize(origin, db), proto, receivers);
            for cell in peers {
                // A leg that cannot be sent becomes the reply —
                // never a partial sum (review of 2026-08-30, H1:
                // `if let Ok` silently dropped the cell).
                let leg: [&[u8]; 1] = [b"DBSIZE"];
                if !legs.send(shared, units, cell, ApplyOrigin::Client, db, &leg).await {
                    break;
                }
            }
            PendingReply::Counted(legs)
        }
        CommandId::Flushdb | CommandId::Flushall | CommandId::Config => {
            // Per-cell-state mutators (flush, CONFIG SET/RESETSTAT):
            // the local leg validates and applies; an error reply
            // short-circuits the fan-out.
            // Every command on this arm must therefore be
            // all-or-nothing locally (review of 2026-08-30, H1 /
            // F-L17-12: `CONFIG SET` was not — ADR-0098 split it).
            let local = run_local(shared, origin, proto, id, db, argv);
            if local.is_error() {
                PendingReply::Done(local)
            } else {
                shared.recycle_reply_buf(local.into_bytes());
                // A wide `CONFIG SET` fans in pair-preserving
                // chunks under the codec's argument cap; a leg
                // that still cannot be sent surfaces as the reply
                // instead of being swallowed (H1 / F-L13-01: 8+
                // pairs answered `+OK` while every peer leg was
                // silently refused).
                let fan = scatter_fan_legs(cmd, argv);
                let peers = peer_cells(shared);
                let receivers = window.fan(shared, key, peers.len() * fan.len());
                let mut legs = AllOkLegs::new(proto, receivers);
                'fan: for cell in peers {
                    for leg in &fan {
                        if !legs.send(shared, units, cell, ApplyOrigin::Client, db, leg).await {
                            break 'fan;
                        }
                    }
                }
                PendingReply::AllOk(legs)
            }
        }
        CommandId::Keys => {
            let legs = window.gather(shared, key, u32::from(shared.cells))?;
            let reply = program_keys(shared, units, origin, proto, id, db, scope, argv, legs).await;
            PendingReply::Done(reply)
        }
        CommandId::Scan => {
            let reply = program_scan(shared, units, origin, proto, id, db, scope, argv).await;
            PendingReply::Done(reply)
        }
        CommandId::Randomkey => {
            let reply = program_randomkey(shared, units, origin, proto, id, db, scope, argv).await;
            PendingReply::Done(reply)
        }
        _ => unreachable!("is_scatter covers exactly the arms above"),
    })
}

/// `MGET` with a remote key: every position resolves independently and
/// the replies reassemble into one array in argv order.
#[allow(clippy::too_many_arguments)] // the pump dispatch context
async fn gather_mget<'u, O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &'u Rc<Shared<O, F>>,
    units: &'u GateUnits,
    origin: ExecOrigin,
    proto: Protocol,
    id: u64,
    db: u16,
    argv: &[&[u8]],
    receivers: LegReceivers,
) -> PendingReply<'u> {
    // Gather: every position resolves independently, replies
    // reassemble into one array in argv order (pipelined, not serialized: one
    // fabric op per remote key; per-destination coalescing is not built).
    let mut legs = GatherLegs::new(proto, receivers);
    for k in &argv[1..] {
        let get: [&[u8]; 2] = [b"GET", k];
        if shared.router.is_local(k, shared.cell) {
            let mut reply = OpenReply::new(shared.take_reply_buf());
            shared.execute_owned_into(
                origin,
                &get,
                None,
                proto,
                id,
                db,
                None,
                false,
                reply.reply(),
            );
            legs.push(GatherPart::Done(reply.finish()));
            continue;
        }
        let to = shared.router.cell_of(SlotRouter::slot_of(k));
        let Ok(sent) = send_windowed(&mut legs, shared, async |_| {
            send_apply(shared, units, to.into(), ApplyOrigin::Client, proto, db, &get).await
        })
        .await;
        legs.push(match sent {
            Ok(waiter) => GatherPart::Wait(waiter),
            Err(refused) => GatherPart::Done(refused.into_reply(shared, proto)),
        });
    }
    PendingReply::Gather(legs)
}

/// `MSET` with a remote key: local pairs first (an OOM reply preempts the
/// fan), then one `SET` leg per remote pair under an all-OK fold.
#[allow(clippy::too_many_arguments)] // the pump dispatch context
pub(super) async fn program_mset<'u, O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &'u Rc<Shared<O, F>>,
    units: &'u GateUnits,
    origin: ExecOrigin,
    proto: Protocol,
    id: u64,
    db: u16,
    argv: &[&[u8]],
    receivers: LegReceivers,
) -> PendingReply<'u> {
    if argv.len().is_multiple_of(2) {
        PendingReply::Done(error_reply(
            shared,
            proto,
            "ERR wrong number of arguments for 'mset' command",
        ))
    } else {
        // Local pairs first (an OOM error reply preempts the fan).
        let mut failure: Option<OwnedReply> = None;
        let mut i = 1;
        while i < argv.len() {
            if shared.router.is_local(argv[i], shared.cell) {
                let mut reply = OpenReply::new(shared.take_reply_buf());
                let pair: [&[u8]; 3] = [b"SET", argv[i], argv[i + 1]];
                shared.execute_owned_into(
                    origin,
                    &pair,
                    None,
                    proto,
                    id,
                    db,
                    None,
                    false,
                    reply.reply(),
                );
                let reply = reply.finish();
                if reply.is_error() && failure.is_none() {
                    failure = Some(reply);
                } else {
                    shared.recycle_reply_buf(reply.into_bytes());
                }
            }
            i += 2;
        }
        if let Some(error) = failure {
            PendingReply::Done(error)
        } else {
            let mut legs = AllOkLegs::new(proto, receivers);
            let mut i = 1;
            while i < argv.len() {
                let pair: [&[u8]; 3] = [b"SET", argv[i], argv[i + 1]];
                i += 2;
                if shared.router.is_local(pair[1], shared.cell) {
                    continue;
                }
                let to = shared.router.cell_of(SlotRouter::slot_of(pair[1]));
                // A leg that cannot be sent is the reply, never a `+OK` over
                // an unwritten pair; the fan sends no more.
                if !legs.send(shared, units, to, ApplyOrigin::Client, db, &pair).await {
                    break;
                }
            }
            PendingReply::AllOk(legs)
        }
    }
}

/// What RESP2 subscriber mode answers a pump-dispatched command in its place
/// (M1-S10): an error to one it refuses, `PING`'s array (Redis), and `None` to
/// the rest, which run. Shared verbatim by [`dispatch_one`] and the
/// short path (ADR-0258): both arms must produce identical bytes.
fn restricted_reply<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    meta: &'static inf_wire::CommandMeta,
    argv: &[&[u8]],
    proto: Protocol,
) -> Option<OwnedReply> {
    let ping = meta.id == CommandId::Ping;
    if !ping && pubsub::allowed_in_subscriber_mode(meta.id) {
        return None;
    }
    let mut reply = OpenReply::new(shared.take_reply_buf());
    if ping {
        if argv.len() > 2 {
            RespWriter::new(reply.reply(), proto)
                .error("ERR wrong number of arguments for 'ping' command");
        } else {
            pubsub::subscriber_ping(argv.get(1).copied(), proto, reply.reply());
        }
    } else {
        let sub = argv.get(1).copied();
        pubsub::restricted_error(
            meta.id,
            meta.name,
            sub,
            &mut RespWriter::new(reply.reply(), proto),
        );
    }
    Some(reply.finish())
}

fn unavailable_default_reply(proto: Protocol) -> OwnedReply {
    let mut reply = OpenReply::new(Vec::new());
    RespWriter::new(reply.reply(), proto)
        .error("ERR configured default namespace is unavailable; use SELECT or INF.NS USE");
    reply.finish()
}

/// The pump's local mirror arm: conn-state commands execute under a cx
/// mirroring the live connection with the negotiated state written back
/// (HELLO's proto switch must land on the conn — the M0 temp-cx bug);
/// everything else executes locally. Shared verbatim by [`dispatch_one`]
/// and the short path (ADR-0258). Returns `false` when the
/// connection is gone.
#[allow(clippy::too_many_arguments)] // internal dispatch funnel
fn dispatch_mirror<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    key: ConnKey,
    named: Named,
    argv: &[&[u8]],
    origin: ExecOrigin,
    proto: Protocol,
    id: u64,
    db: u16,
    conn_ns: Option<NsId>,
    pending: &mut Window<'_>,
) -> bool {
    let mut reply = OpenReply::new(shared.take_reply_buf());
    if named.conn_state {
        // Execute under a cx mirroring the live connection, then
        // write the negotiated protocol back — the M0 pump dropped
        // HELLO's proto switch on queued pipelines (temp-cx bug,
        // found extending the surface; ledger entry).
        let Some(mut live) = shared.with_conn(key, |c| ConnCx {
            proto: c.cx.proto,
            id: c.cx.id,
            db: c.cx.db,
            ns: c.cx.ns,
            // Cold path: HELLO/SELECT execute under the live
            // subscription view (the RESP2 subscriber restriction
            // applies to HELLO exactly as in Redis).
            // Lent, and put back below: this step runs to its end.
            #[cfg(not(inf_canary_subs_mirror_copies))]
            subscriptions: core::mem::take(&mut c.cx.subscriptions),
            // Canary: the set copied.
            #[cfg(inf_canary_subs_mirror_copies)]
            subscriptions: c.cx.subscriptions.copied(),
            node: Rc::clone(&shared.node),
            close_requested: Cell::new(false),
            program: false,
            stream: crate::exec::StreamOrigin::default(),
        }) else {
            return false;
        };
        let now = shared.now.get();
        // The scope a conn-state command executed *under* — SELECT / USE
        // change it for every later command, not for themselves.
        let scope = ExecScope::of(&live);
        execute_slices(argv, &mut shared.store.borrow_mut(), &mut live, now, reply.reply());
        shared.observer.execute(
            &shared.store,
            crate::plane::RetainedStep::Command,
            shared.cell,
            (origin, scope),
            (argv, reply.bytes()),
            now,
        );
        shared.with_conn(key, |c| {
            c.cx.proto = live.proto;
            c.cx.db = live.db;
            c.cx.ns = live.ns;
            c.cx.subscriptions = live.subscriptions;
        });
    } else {
        let close = shared.execute_owned_into(
            origin,
            argv,
            None,
            proto,
            id,
            db,
            conn_ns,
            false,
            reply.reply(),
        );
        if let Some(dur) = stall_request(argv) {
            shared.stall_until.set(shared.now.get().saturating_add(dur));
        }
        if close {
            close_after_reply(shared, key);
        }
    }
    pending.push_back(PendingReply::Done(reply.finish()));
    true
}

/// `QUIT` through the pump (review of 2026-08-30, F-L13-08): the
/// connection closes once the replies ahead of it have flushed, and
/// nothing queued behind it runs, in every state — the inline path's
/// `break`, for the pump. The slot is marked: an active one flushes and
/// parses nothing more, a `Peer` parser ends (ADR-0196 D3); a receive the
/// mark owes is RESPOND's to push, as the pump has no loop context.
pub(super) fn close_after_reply<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    key: ConnKey,
) {
    shared.with_conn(key, |conn| {
        if let ConnSlot::Draining { by: ClosedBy::Peer { reader, taken_at: _ } } = conn.slot()
            && !reader.is_open()
        {
            let node = &shared.node;
            node.draining_reader_quits.set(node.draining_reader_quits.get() + 1);
        }
        // Canary: the pump's `QUIT` keeps the queue behind it.
        #[cfg(not(inf_canary_quit_keeps_queue))]
        for entry in conn.queue.drain() {
            entry.recycle(shared);
        }
        if conn.mark(shared.step_at(key)) {
            shared.mark_rearms.borrow_mut().push(key);
        }
    });
}

/// Render an owner's outcome as the reply for a whole-argv `Apply` (buffers
/// come from and return to the cell's reply pool): the one renderer of an
/// [`OwnedOutcome`]. A leg's reply passes through with its outcome; a fabric
/// refusal renders the one refusal text as an error; a typed value renders
/// a success (ADR-0190 D2).
pub(super) fn render_outcome<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    beside: &Beside<'_, O, F>,
    outcome: OwnedOutcome,
    proto: Protocol,
) -> OwnedReply {
    match outcome {
        OwnedOutcome::Reply(reply) => reply,
        OwnedOutcome::Err(_) | OwnedOutcome::Stream { .. } => {
            owned_error(beside.take_reply_buf(), proto, CROSS_CELL_EXECUTION_FAILED)
        }
        other @ (OwnedOutcome::Ok
        | OwnedOutcome::Int(_)
        | OwnedOutcome::Nil
        | OwnedOutcome::Bool(_)) => {
            // Defensive: typed outcomes from a future peer.
            let mut reply = OpenReply::new(beside.take_reply_buf());
            let mut w = RespWriter::new(reply.reply(), proto);
            match other {
                OwnedOutcome::Ok => w.simple("OK"),
                OwnedOutcome::Int(i) => w.int(i),
                OwnedOutcome::Nil => w.null(),
                OwnedOutcome::Bool(b) => w.bool(b),
                OwnedOutcome::Reply(_) | OwnedOutcome::Err(_) | OwnedOutcome::Stream { .. } => {
                    unreachable!("the outer match took Reply and Err")
                }
            }
            reply.finish()
        }
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_types, reason = "test-only: the barrier's table")]
mod barrier_tests {
    use inf_store::{NsMode, NsSpec};

    use super::*;
    use crate::plane::wire_rig::{Rig, frame};

    fn command(argv: &[&[u8]]) -> OwnedCmd {
        let mut block = Vec::new();
        stage_argv_block(&mut block, argv);
        OwnedCmd::from_staged(block)
    }

    /// The barrier's match holds exactly the commands that change connection state by name; of a
    /// container's forms, `INF.NS USE` alone.
    #[test]
    fn the_barrier_holds_the_four_subscribe_commands_hello_and_select_by_name() {
        let held = |names: &[&str], held: &dyn Fn(&inf_wire::CommandMeta) -> bool| {
            let mut found: Vec<&str> =
                inf_wire::COMMANDS.iter().filter(|meta| held(meta)).map(|meta| meta.name).collect();
            found.sort_unstable();
            assert_eq!(found, names);
        };
        held(&["PSUBSCRIBE", "PUNSUBSCRIBE", "SUBSCRIBE", "UNSUBSCRIBE"], &|meta| {
            pubsub::subscribe_family(meta.id).is_some()
        });
        let by_name = ["HELLO", "PSUBSCRIBE", "PUNSUBSCRIBE", "SELECT", "SUBSCRIBE", "UNSUBSCRIBE"];
        for argv in [&[b"x"][..], &[]] {
            held(&by_name, &|meta| {
                let mut command_argv: Vec<&[u8]> = vec![meta.name.as_bytes()];
                command_argv.extend(argv.iter().map(|arg| &arg[..]));
                is_conn_state(&command(&command_argv)).conn_state
            });
        }
        assert!(is_conn_state(&command(&[b"INF.NS", b"use", b"ns"])).conn_state);
        assert!(is_conn_state(&command(&[b"unsubscribe"])).conn_state, "a name in any case");
    }

    /// The commands that change connection state, the barrier's six names and a container's form.
    const HELD: [&[&[u8]]; 8] = [
        &[b"HELLO", b"2"],
        &[b"HELLO", b"3"],
        &[b"SELECT", b"1"],
        &[b"INF.NS", b"USE", b"held"],
        &[b"SUBSCRIBE", b"c"],
        &[b"UNSUBSCRIBE", b"c"],
        &[b"PSUBSCRIBE", b"c*"],
        &[b"PUNSUBSCRIBE", b"c*"],
    ];

    fn held_ns() -> NsSpec {
        NsSpec {
            id: NsId(21),
            name: b"held".to_vec(),
            mode: NsMode::Memory,
            fsync: None,
            policy: None,
            maxmemory: None,
            tier: None,
            path_entries_max: None,
        }
    }

    /// A held command takes a step of its pump for each reply its connection is owed, and one that
    /// dispatches it. The test takes the steps, so a barrier that never lets go ends it by name.
    #[test]
    #[cfg(not(any(inf_canary_push_effective_at_dispatch, inf_canary_push_no_barrier)))]
    fn a_held_command_takes_a_step_for_each_reply_owed_and_one_to_run() {
        for (argv, owed) in HELD.into_iter().flat_map(|argv| [0, 1, 3].map(|owed| (argv, owed))) {
            let mut rig = Rig::new(1);
            rig.accept(0, 7);
            let shared = Rc::clone(&rig.cells[0].plane.shared);
            let key = shared.conns.borrow().key_at(0).expect("the client");
            let queue = |argv: &[&[u8]]| {
                let entry = Queued::Command(command(argv));
                shared.with_conn(key, |conn| conn.queue.push(entry)).expect("the client");
            };
            let (mut window, mut kept) = (Window::new(), Kept::None);
            for _ in 0..owed {
                queue(&[b"PING"]);
                let step = next_step(&shared, key, &mut window, &mut kept);
                let PumpStep::Dispatch(cmd, _) = step else { panic!("a PING is not held") };
                window.push_back(PendingReply::Done(OpenReply::new(Vec::new()).finish()));
                kept = Kept::Done(cmd);
            }
            queue(argv);
            let mut steps = 1;
            loop {
                match next_step(&shared, key, &mut window, &mut kept) {
                    PumpStep::Dispatch(..) => break,
                    PumpStep::Emit => {
                        assert!(window.take_front().is_some(), "THE BARRIER SPINS: {argv:?}");
                    }
                    _ => panic!("THE BARRIER'S STEP: {argv:?} is held or runs"),
                }
                steps += 1;
            }
            assert_eq!((steps, window.len()), (owed + 1, 0), "THE BARRIER'S STEPS: {argv:?}");
        }
    }

    /// A held command's name is read again once the reply it waited for has left. That reply is
    /// any other held command's, which moved the protocol, the scope or the subscriptions: both
    /// leave what they leave sent one at a time, on both paths.
    #[test]
    fn a_held_command_s_second_look_finds_its_first() {
        let spec = held_ns();
        // Each leg's connections come in one order, so a pair has one id in all three.
        let answers = |short: bool, one_take: bool| {
            let mut rig = Rig::with_namespaces(2, core::slice::from_ref(&spec));
            rig.cells[0].plane.shared.deasync_dispatch.set(short);
            let key = rig.key_on(1, "k");
            let pairs = HELD.into_iter().flat_map(|first| HELD.map(|second| (first, second)));
            let answered = pairs.zip(7..).map(|((first, second), fd)| {
                rig.accept(0, fd);
                // The `GET` is the pump's, and so is what stands behind it.
                let set: [&[u8]; 3] = [b"SET", &key, b"v"];
                let get: [&[u8]; 2] = [b"GET", &key];
                let sent: [&[&[u8]]; 7] = [&set, &get, first, second, &get, &set, &[b"PING"]];
                for take in sent.map(frame).chunks(if one_take { sent.len() } else { 1 }) {
                    rig.send(0, fd, &take.concat());
                    rig.rounds(8);
                }
                (first, second, rig.written(0, fd))
            });
            let answered: Vec<_> = answered.collect();
            (answered, rig.cells[0].plane.shared.node.pubsub_barrier_holds_cell.get())
        };
        let (alone, never) = answers(false, false);
        for short in [false, true] {
            let (together, holds) = answers(short, true);
            assert!(never == 0 && holds > 0, "VACUOUS: {never} and {holds} holds, short {short}");
            for (alone, together) in alone.iter().zip(&together) {
                let (first, second, _) = alone;
                assert_eq!(alone, together, "THE SECOND LOOK: {second:?} behind {first:?}");
            }
        }
    }

    /// A command sent back behind its connection's own op (ADR-0255 D3) is dispatched again with
    /// its grant and under its own name: with none it would run at its own cell, as an unknown one.
    #[test]
    fn a_command_sent_back_keeps_its_name() {
        let mut rig = Rig::new(1);
        rig.accept(0, 7);
        let shared = Rc::clone(&rig.cells[0].plane.shared);
        let key = shared.conns.borrow().key_at(0).expect("the client");
        let entry = Queued::Command(command(&[b"DBSIZE"]));
        shared.with_conn(key, |conn| conn.queue.push(entry)).expect("the client");
        let (mut window, mut kept) = (Window::new(), Kept::None);
        for look in 1..=3 {
            let step = next_step(&shared, key, &mut window, &mut kept);
            let PumpStep::Dispatch(cmd, named) = step else {
                panic!("look {look}: not dispatched")
            };
            let name = named.meta.map(|meta| meta.name.as_bytes());
            assert_eq!(name, Some(cmd.arg(0)), "THE NAME IS LOST: look {look}");
            assert!(window.grant.is_some(), "look {look}: a dispatched command holds its grant");
            kept = Kept::paced(cmd, &mut window);
        }
    }

    /// A `SELECT` behind the pump ends its connection's named scope for each command after it, and
    /// leaves the subscriptions as they were, on both paths.
    #[test]
    fn a_select_ends_a_named_scope_and_keeps_the_subscriptions() {
        for short in [false, true] {
            let mut rig = Rig::with_namespaces(2, &[held_ns()]);
            rig.cells[0].plane.shared.deasync_dispatch.set(short);
            rig.accept(0, 7);
            let key = rig.key_on(1, "k");
            let set: [&[u8]; 3] = [b"SET", &key, b"v"];
            let get: [&[u8]; 2] = [b"GET", &key];
            let sent: [&[&[u8]]; 9] = [
                &get,
                &[b"INF.NS", b"USE", b"held"],
                &set,
                &[b"SELECT", b"0"],
                &get,
                &[b"HELLO", b"3"],
                &[b"SUBSCRIBE", b"c"],
                &[b"SELECT", b"0"],
                &[b"SUBSCRIBE", b"d"],
            ];
            rig.send(0, 7, &sent.map(frame).concat());
            rig.rounds(32);
            let answered = rig.written(0, 7);
            let shown = answered.escape_ascii();
            let scope = b"$-1\r\n+OK\r\n+OK\r\n+OK\r\n$-1\r\n";
            assert!(answered.starts_with(scope), "THE SCOPE STAYS: short {short}: {shown}");
            let second = b">3\r\n$9\r\nsubscribe\r\n$1\r\nd\r\n:2\r\n";
            assert!(answered.ends_with(second), "THE NAMES ARE LOST: short {short}: {shown}");
        }
    }

    /// Of the commands the barrier holds, the gauge counts the subscribe family's alone.
    #[test]
    fn a_held_command_of_no_subscription_is_not_counted() {
        let (node, _admission) = NodeInfo::try_default().expect("fixture cache allocation");
        for (argv, holds) in [
            (&[&b"SELECT"[..], b"1"][..], 0),
            (&[b"HELLO", b"3"], 0),
            (&[b"SUBSCRIBE", b"c"], 1),
            (&[b"PUNSUBSCRIBE"], 2),
        ] {
            let named = is_conn_state(&command(argv));
            assert!(named.conn_state, "engagement: the barrier holds {argv:?}");
            note_barrier_hold(&node, named);
            assert_eq!(node.pubsub_barrier_holds_cell.get(), holds, "{argv:?}");
        }
    }

    /// A command's views stand in place up to their room, and on the heap past it.
    #[test]
    fn a_wide_command_alone_takes_a_heap_for_its_views() {
        let words = [&b"MGET"[..]; ARGV_INLINE + 1];
        for argc in 1..=words.len() {
            let owned = command(&words[..argc]);
            let mut views = ArgvViews::new();
            assert_eq!(views.of(&owned), &words[..argc]);
            assert_eq!(matches!(views, ArgvViews::Wide(_)), argc > ARGV_INLINE, "{argc} words");
        }
    }

    /// A receipt is minted for a command the barrier holds, over a window that owes nothing.
    #[test]
    #[cfg(not(inf_canary_push_no_barrier))]
    fn a_receipt_is_a_held_commands_over_an_empty_window() {
        for (conn_state, window_empty) in
            [(false, false), (false, true), (true, false), (true, true)]
        {
            let named = Named { meta: None, conn_state };
            let minted = DrainedWindow::mint(named, window_empty).is_some();
            assert_eq!(minted, conn_state && window_empty, "{conn_state}, {window_empty}");
        }
    }
}

#[cfg(test)]
mod lend_tests {
    use super::*;
    use crate::plane::wire_rig::Rig;

    fn command(argv: &[&[u8]]) -> OwnedCmd {
        let mut block = Vec::new();
        stage_argv_block(&mut block, argv);
        OwnedCmd::from_staged(block)
    }

    /// A pump alone vacates its slot, once its loop has ended (ADR-0123 A2), so no client reaches
    /// this state: a slot vacated under its pump ends the short path at its next lend, with
    /// nothing run and nothing owed. The step that changes the connection asks for the slot
    /// itself, and says the same.
    #[test]
    fn the_short_path_ends_at_a_vacated_slot() {
        let mut rig = Rig::new(2);
        rig.accept(0, 7);
        let (own, other) = (rig.key_on(0, "k"), rig.key_on(1, "k"));
        let shared = Rc::clone(&rig.cells[0].plane.shared);
        let key = shared.conns.borrow().key_at(0).expect("the client");
        let units = shared.gate.borrow().units(1).expect("a unit");
        let rows: [&[&[u8]]; 4] =
            [&[b"SET", &own, b"v"], &[b"GET", &other], &[b"SELECT", b"1"], &[b"NOPE"]];
        let dispatched = |argv: &[&[u8]]| {
            let (cmd, mut window) = (command(argv), Window::new());
            window.grant = Some(ReplyGrant::unlinked(Wants::NONE));
            let ran =
                dispatch_one_fast(&shared, &units, key, &cmd, is_conn_state(&cmd), &mut window);
            (matches!(ran, FastDispatch::ConnGone), window.len())
        };
        let keys = || shared.store.borrow().db(0).map_or(0, |db| db.len());
        assert_eq!(rows.map(dispatched), [(false, 1), (false, 1), (false, 1), (false, 0)]);
        assert_eq!(keys(), 1, "engagement: the short path ran the rows it takes");
        assert!(shared.conns.borrow_mut().remove(key).is_some());
        let del: &[&[u8]] = &[b"DEL", &own];
        assert_eq!([rows[0], rows[1], rows[2], rows[3], del].map(dispatched), [(true, 0); 5]);
        assert_eq!(keys(), 1, "RUN FOR NO ONE: a command of a vacated slot");
        let (cmd, mut window) = (command(rows[2]), Window::new());
        let (origin, resp) = (ExecOrigin::Conn(key.slot, key.generation), Protocol::Resp2);
        let named = is_conn_state(&cmd);
        let ran =
            dispatch_mirror(&shared, key, named, rows[2], origin, resp, 0, 0, None, &mut window);
        assert_eq!((ran, window.len()), (false, 0), "a switch of a vacated slot");
    }

    /// An `always` write's reply is settled bytes that wait for their barrier, so a run stops at it
    /// however often it is polled: what is before it leaves, it and what is behind it stay owed to
    /// the step that waits for the watermark.
    #[test]
    fn a_run_stops_at_a_reply_that_waits_for_its_barrier() {
        let mut rig = Rig::new(1);
        rig.accept(0, 7);
        let shared = Rc::clone(&rig.cells[0].plane.shared);
        let key = shared.conns.borrow().key_at(0).expect("the client");
        let line = |text: &str| {
            let mut reply = OpenReply::new(Vec::new());
            RespWriter::new(reply.reply(), Protocol::Resp2).simple(text);
            reply.finish()
        };
        let mut window = Window::new();
        for owed in [
            PendingReply::Done(line("read")),
            PendingReply::Durable { seq: 1, reply: line("written") },
            PendingReply::Done(line("behind")),
        ] {
            let promised = shared.with_conn(key, |conn| conn.reserve(Wants::ONE));
            window.owed.push_back((owed, promised.expect("a client").expect("room")));
        }
        let mut cx = Context::from_waker(core::task::Waker::noop());
        let mut run = || {
            let emits =
                |conn: &mut Conn| emit_run(&Beside::of(&shared), conn, &mut window, &mut cx);
            shared.with_conn(key, emits).expect("a client")
        };
        assert!(matches!(run(), Poll::Ready(RunEnd::Left)), "a run that left a reply reads on");
        for _ in 0..2 {
            assert!(matches!(run(), Poll::Ready(RunEnd::Waits)), "ACKNOWLEDGED BEFORE ITS BARRIER");
        }
        assert_eq!(window.len(), 2);
        rig.rounds(2);
        assert_eq!(rig.written(0, 7), b"+read\r\n", "ACKNOWLEDGED BEFORE ITS BARRIER");
    }
}
