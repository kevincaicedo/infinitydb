//! Pub/sub plane programs (M1-S10/S11): subscription deltas to owner
//! cells, the owner-side publish pump, local delivery, and the output cap.

use core::convert::Infallible;

use inf_wire::Refusal;

use super::conn::Delivery;
use super::live::{answer_live_leg, program_live};
use super::pumps::YieldOnce;
use super::scatter::{parse_counts, read_leg};
use super::*;
use crate::limits::{NUMSUB_LEG_BYTES, NUMSUB_LEG_NAMES, SUBSCRIPTION_SLICE_NAMES};

// ---- pub/sub plane programs (M1-S10/S11) ----------------------------------------

/// `SUBSCRIBE` and `PSUBSCRIBE` at their place in the pipeline (ADR-0218
/// D1). At dispatch the context gains the names and the cell reserves them,
/// a delivery target of none; the 0→1 deltas are acknowledged; then one step
/// makes them delivery targets and writes the confirmations.
pub(super) async fn subscribe<'u, O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &'u Rc<Shared<O, F>>,
    units: &'u GateUnits,
    key: ConnKey,
    kind: SubKind,
    names: &[&[u8]],
    drained: Drained<'_>,
) -> Subscribed {
    let mut frames = OpenReply::new(shared.take_reply_buf());
    let cells = shared.cells;
    let gained =
        shared.with_conn(key, |conn| conn.subscribe_names(names, kind, cells, frames.reply()));
    let frames = frames.finish();
    let added = match gained {
        Some(Ok(added)) => added,
        Some(Err(refusal)) => {
            shared.recycle_reply_buf(frames.into_bytes());
            return Subscribed::Refused(refusal);
        }
        None => return Subscribed::Vacant,
    };
    shared.names_gained.set(shared.names_gained.get() + added.len());
    let reservation = shared.pubsub.borrow_mut().reserve(kind, added, key);
    // Canary: an ack awaited that no delta asked for.
    #[cfg(inf_canary_push_await_without_delta)]
    if reservation.transitions().next().is_none() {
        core::future::pending::<()>().await;
    }
    let mut legs = Legs::new();
    for name in reservation.transitions() {
        send_sub_delta(shared, units, kind, name, 1, &mut legs).await;
    }
    while legs.oldest().await.is_some() {}
    let step = ConfirmStep::Subscribe { reservation, frames: &frames };
    let (emitted, notes) =
        shared.conns.borrow_mut().confirm(drained, &mut shared.pubsub.borrow_mut(), step);
    shared.recycle_reply_buf(frames.into_bytes());
    if emitted == Emitted::Vacant {
        flush_sub_deltas(shared, units, notes).await;
        return Subscribed::Vacant;
    }
    Subscribed::Confirmed
}

/// How a subscription left its connection.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(super) enum Subscribed {
    /// Every name confirmed, its confirmations written.
    Confirmed,
    /// The connection's bound refused the command whole (ADR-0248 D8): no
    /// name, no reservation, no delta. Its one reply is the caller's, once
    /// the barrier's receipt is spent.
    Refused(Refusal),
    /// The connection is gone.
    Vacant,
}

/// `UNSUBSCRIBE` and `PUNSUBSCRIBE` at their place in the pipeline (ADR-0248
/// D1): one step ends the subscriptions and writes the confirmations; then
/// the 1→0 deltas ship, and their acks are awaited before the pump's next
/// command. A bare form ends [`SUBSCRIPTION_SLICE_NAMES`] a step, each step
/// that rule whole and each past the first on a later turn of the cell, so a
/// push for a name it has not ended may lie between two of its slices'
/// confirmations. The pump runs nothing else meanwhile: no name is gained
/// between two steps, and a slot that stops counting there is read anew.
/// Returns `false` when the connection is gone.
pub(super) async fn unsubscribe<'u, O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &'u Rc<Shared<O, F>>,
    units: &'u GateUnits,
    key: ConnKey,
    kind: SubKind,
    names: &[&[u8]],
    mut drained: Drained<'_>,
) -> bool {
    let bare = names.is_empty();
    let ends = if bare { Ends::First(SUBSCRIPTION_SLICE_NAMES) } else { Ends::Named(names) };
    loop {
        let step = ConfirmStep::Unsubscribe { key, kind, ends };
        let (emitted, notes) = shared.conns.borrow_mut().confirm(
            drained.lend(),
            &mut shared.pubsub.borrow_mut(),
            step,
        );
        flush_sub_deltas(shared, units, notes).await;
        if emitted == Emitted::Vacant {
            return false;
        }
        let names_left = |conn: &mut Conn| !conn.cx.subscriptions.names(kind).is_empty();
        if !bare || shared.with_conn(key, names_left) != Some(true) {
            return true;
        }
        next_slice_turn(shared).await;
    }
}

/// The wait between two slices of a connection's names (ADR-0248 D1): the
/// cell's MAINTAIN ends it, for one connection a turn. A yield would resume
/// in the same iteration, which would then run every slice.
async fn next_slice_turn<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
) {
    // Canary: a slice yields in place of its wait for a turn.
    if cfg!(inf_canary_subs_slice_yields) {
        YieldOnce::default().await;
    } else {
        shared.slice_waiters.wait(()).await;
    }
}

/// Pump-side dispatch for the pub/sub commands off the barrier. PUBLISH
/// routes to the channel's owner; PUBSUB is an introspection program over
/// the owner views.
#[allow(clippy::wildcard_enum_match_arm, reason = "ADR-0143: column pubsub")]
pub(super) async fn dispatch_pubsub<
    'u,
    O: PlaneObserver + 'static,
    F: SegmentFs + Clone + 'static,
>(
    shared: &'u Rc<Shared<O, F>>,
    units: &'u GateUnits,
    key: ConnKey,
    id: CommandId,
    argv: &[&[u8]],
    proto: Protocol,
    pending: &mut Window<'u>,
) -> bool {
    match id {
        CommandId::Publish => {
            let (channel, payload) = (argv[1], argv[2]);
            let owner = if shared.route_local_only {
                shared.cell
            } else {
                shared.router.cell_of(SlotRouter::slot_of(channel))
            };
            if owner.0 == shared.cell.0 {
                // This cell owns the channel: deliver locally, fan one
                // INF.PUBFAN per subscriber-bearing peer, sum the typed
                // per-cell delivery counts (the Counted shape). A publisher
                // subscribed to its own channel gets its frames *after* the
                // count reply (Redis order) via a trailing Done entry.
                let (acc, self_frames) = deliver_local(shared, channel, payload, Some(key));
                let own = self_frames.map(|own| charge_own(shared, key, own));
                let targets = shared.pubsub.borrow().fan_targets(channel, shared.cell.0);
                let mut legs = CountedLegs::new(acc, proto);
                for cell in targets {
                    let fan = PubFanArgv::new(channel, payload, None);
                    let (to, origin) = (CellId(cell), ApplyOrigin::Program);
                    let Ok(sent) = send_windowed(&mut legs, shared, async |_| {
                        send_apply(shared, units, to, origin, Protocol::Resp2, 0, fan.argv()).await
                    })
                    .await;
                    match sent {
                        Ok(waiter) => {
                            note_fan(&shared.node);
                            legs.push(waiter);
                        }
                        // Derived never: a leg's five slices are within the
                        // codec's cap, and a command with no leg out has a
                        // unit. A fan short of a cell is the refusal, never a
                        // count that leaves out that cell's subscribers.
                        Err(refused) => {
                            debug_assert!(false, "a publish fan's leg is sent");
                            let reply = refused.into_reply(shared, proto);
                            legs.refuse(shared, reply);
                            break;
                        }
                    }
                }
                pending.push_back(PendingReply::Counted(legs));
                if let Some(own) = own {
                    pending.push_frames(own);
                }
            } else {
                // ADR-0101 D1: a subscribed publisher tags the forward
                // with `(conn, seq)` so the owner's fan leg back to this
                // cell defers the publisher's own frames to the reply
                // (Redis: reply, then push). Subscription commands are
                // conn-state barriers, so the set cannot change while the
                // publish is in flight; unsubscribed publishers pay
                // nothing and keep the three-arg form.
                let seq = shared
                    .with_conn(key, |conn| {
                        let subscribed = !conn.cx.subscriptions.is_empty();
                        subscribed.then(|| {
                            conn.publish_seq += 1;
                            conn.publish_seq
                        })
                    })
                    .flatten();
                let mut conn_buf = [0u8; 20];
                let mut seq_buf = [0u8; 20];
                let mut publ: [&[u8]; 5] = [&b"INF.PUB"[..], channel, payload, b"", b""];
                let argc = match seq {
                    Some(seq) => {
                        publ[3] = u64_decimal(&mut conn_buf, key.packed());
                        publ[4] = u64_decimal(&mut seq_buf, seq);
                        5
                    }
                    None => 3,
                };
                let origin = ApplyOrigin::Program;
                match send_apply(shared, units, owner, origin, Protocol::Resp2, 0, &publ[..argc])
                    .await
                {
                    Ok(waiter) => {
                        pending.push_back(match seq {
                            Some(seq) => PendingReply::Publish { waiter, proto, seq },
                            None => PendingReply::Remote { waiter, proto },
                        });
                    }
                    Err(refused) => {
                        pending.push_back(PendingReply::Done(refused.into_reply(shared, proto)));
                    }
                }
            }
        }
        CommandId::Pubsub => {
            let reply = program_pubsub(shared, units, key, proto, argv).await;
            pending.push_back(PendingReply::Done(reply));
        }
        _ => unreachable!("the barrier drains the subscribe family's window"),
    }
    true
}

/// A publisher's own frames charged to its connection in the step that
/// rendered them, before its fan can suspend (ADR-0229 D8).
fn charge_own<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    key: ConnKey,
    own: SelfFrames,
) -> (OwnedReply, ReplyGrant) {
    let frames = own.into_reply();
    let grant = shared.with_conn(key, |conn| conn.hold_frames(&frames));
    (frames, grant.unwrap_or_else(|| ReplyGrant::unlinked(Wants::NONE)))
}

/// Ships one subscription transition: channel deltas go to the owner cell,
/// pattern deltas replicate to every cell (plus this cell's slot directly).
async fn send_sub_delta<'u, O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &'u Rc<Shared<O, F>>,
    units: &'u GateUnits,
    kind: SubKind,
    name: &[u8],
    delta: i32,
    legs: &mut Legs<'u>,
) {
    let delta_arg: &[u8] = if delta < 0 { b"-1" } else { b"1" };
    let subd = &[&b"INF.SUBD"[..], kind.wire_tag(), name, delta_arg];
    match kind {
        SubKind::Channel => {
            let owner = if shared.route_local_only {
                shared.cell
            } else {
                shared.router.cell_of(SlotRouter::slot_of(name))
            };
            if owner.0 == shared.cell.0 {
                shared.pubsub.borrow_mut().apply_delta(kind, name, shared.cell.0, delta);
            } else {
                send_delta_leg(shared, units, owner, subd, legs).await;
            }
        }
        SubKind::Pattern => {
            shared.pubsub.borrow_mut().apply_delta(kind, name, shared.cell.0, delta);
            if !shared.route_local_only {
                for cell in peer_cells(shared) {
                    send_delta_leg(shared, units, cell, subd, legs).await;
                }
            }
        }
    }
}

/// One delta leg to `to`, its oldest sibling settled first while the task
/// has every unit out: a subscription's legs run in windows. Nothing reads
/// a delta's ack, but every fabric op replies, so each is awaited.
async fn send_delta_leg<'u, O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &'u Rc<Shared<O, F>>,
    units: &'u GateUnits,
    to: CellId,
    subd: &[&[u8]],
    legs: &mut Legs<'u>,
) {
    let Ok(sent) = send_windowed(legs, shared, async |_| {
        send_apply(shared, units, to, ApplyOrigin::Program, Protocol::Resp2, 0, subd).await
    })
    .await;
    match sent {
        Ok(waiter) => legs.push(waiter),
        // A delta the codec refuses is skipped: the subscription's reply is
        // its own frames, and a delta's four slices are within the cap.
        Err(SendRefused::Reply(_)) => {}
        Err(SendRefused::NoUnit) => debug_assert!(false, "a task with no leg out has a unit"),
    }
}

/// A connection's cell-level 1→0 transitions: kind, name and delta.
pub(super) type SubNotes = Vec<(SubKind, Vec<u8>, i32)>;

/// The 1→0 deltas of an unsubscription, or of a closed connection, shipped
/// by the connection's own pump, which consumes their acks: every fabric op
/// replies (credit and orphan-tripwire hygiene), and no later command of the
/// connection overtakes them.
pub(super) async fn flush_sub_deltas<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    units: &GateUnits,
    notes: SubNotes,
) {
    let mut legs = Legs::new();
    for (kind, name, delta) in &notes {
        send_sub_delta(shared, units, *kind, name, *delta, &mut legs).await;
    }
    while legs.oldest().await.is_some() {}
}

/// Takes a draining connection's first `SUBSCRIPTION_SLICE_NAMES` names out
/// of its context and the local registries (ADR-0248 D1), once its queue is
/// empty: nothing reads or sends for it any more, so no name is gained
/// between two steps. The names move, the ones that went 1→0 into the notes,
/// so nothing is copied.
pub(super) fn unsubscribe_closed_conn<
    O: PlaneObserver + 'static,
    F: SegmentFs + Clone + 'static,
>(
    shared: &Shared<O, F>,
    key: ConnKey,
    conn: &mut Conn,
) -> SubNotes {
    let mut notes = Vec::new();
    let side = conn.side();
    let subscriptions = &mut conn.cx.subscriptions;
    let mut ps = shared.pubsub.borrow_mut();
    let kinds = [SubKind::Channel, SubKind::Pattern];
    subscriptions.end_first(&kinds, SUBSCRIPTION_SLICE_NAMES, |kind, name, _| {
        if ps.release(kind, &name, key, side) {
            notes.push((kind, name, -1));
        }
    });
    notes
}

/// Ends a draining connection's subscriptions, whose first slice's `notes`
/// these are: each slice's 1→0 deltas are acknowledged before the next slice
/// is taken, on a later turn of the cell.
pub(super) async fn end_closed_conn<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    units: &GateUnits,
    key: ConnKey,
    mut notes: SubNotes,
) {
    loop {
        flush_sub_deltas(shared, units, notes).await;
        let names_left = shared.with_conn(key, |conn| !conn.cx.subscriptions.is_empty());
        // Canary: the removal ran at `Closed` and is not run again here.
        if names_left != Some(true) || cfg!(inf_canary_registry_dropped_at_closed) {
            return;
        }
        next_slice_turn(shared).await;
        let slice = shared.with_conn(key, |conn| unsubscribe_closed_conn(shared, key, conn));
        let Some(slice) = slice else { return };
        notes = slice;
    }
}

/// The owner-side publish pump: fabric-origin PUBLISHes drain strictly in
/// arrival order — local delivery, one INF.PUBFAN per subscriber-bearing
/// peer, then the receiver-count reply to the publisher's cell. Sends leave
/// in queue order, so per-publisher delivery order holds end-to-end; reply
/// aggregation is awaited inline, making publish throughput per owner cell
/// RTT-bound — a recorded M1 simplification (no gate measures sustained
/// publish throughput; revisit with evidence per L4 if a workload demands
/// overlap).
///
/// The reply waits on the fan's legs, so the legs draw on the credit every
/// general send leaves free toward each peer, through the cell's one fan
/// reserve: one fan open at a time, one leg toward each peer, so a leg
/// never waits for a credit an unanswered `INF.PUB` holds and every reply
/// it waits on is sent at a peer's drain (ADR-0192 D3). An overlapping pump
/// must keep one leg in flight per peer.
pub(super) async fn owner_pub_pump<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: Rc<Shared<O, F>>,
    units: GateUnits,
) {
    // The cell's one owner pump, made at plane start and never ending,
    // takes the reserve at its first poll and holds it across every park
    // (ADR-0192 D3: the owner pump holds it while it runs).
    let mut reserve = shared.fan_reserve.take();
    debug_assert!(reserve.is_some(), "the cell's one owner pump holds its fan reserve");
    loop {
        // The origins in rotation, each one's publishes in arrival order.
        let next = shared.owner_pubs.borrow_mut().pop_rotating(&shared.node);
        let Some((origin, item)) = next else {
            // Parked in the step that read every origin empty:
            // FABRIC-IN wakes it when it queues a publish.
            shared.pub_pump_parked.set(true);
            park().await;
            continue;
        };
        let (mut total, _) = deliver_local(&shared, item.channel(), item.payload(), None);
        let mut fold = |outcome: OwnedOutcome| {
            if let OwnedOutcome::Int(n) = outcome {
                total += n;
            }
        };
        let fanned = match reserve.as_mut() {
            Some(reserve) => {
                let mut legs = FanLegs::open(reserve, &shared.node.fabric_reserve_refused_cell);
                let fanned = fan_legs(&shared, &units, origin, &item, &mut legs, &mut fold).await;
                legs.settle(&mut fold).await;
                fanned
            }
            None => fan_unreserved(&shared, &units, origin, &item, &mut fold).await,
        };
        // A fan short of a cell is the refusal, never a count that leaves
        // out that cell's subscribers.
        let outcome = match fanned {
            Ok(()) => Outcome::Int(total),
            Err(_) => staged_outcome(&[], &StagedReply::Refused),
        };
        // Publish the reply now — the origin's pump is suspended on it.
        let mut fabric = shared.fabric.borrow_mut();
        fabric.reply(origin, item.token, &outcome);
        fabric.flush();
        drop(fabric);
        shared.recycle_cmd_buf(item.frame.into_buf());
    }
}

/// An owner pump's fan as a send's window: each settled leg's outcome goes
/// to the fan's fold.
struct Folded<'a, L, G> {
    legs: &'a mut L,
    fold: &'a mut G,
}

/// A fan's legs as a [`Folded`] window reads them: the oldest leg's
/// outcome, awaited, `None` when no leg is out.
trait OldestLeg {
    async fn oldest(&mut self) -> Option<OwnedOutcome>;
}

impl OldestLeg for Legs<'_> {
    async fn oldest(&mut self) -> Option<OwnedOutcome> {
        Legs::oldest(self).await
    }
}

impl OldestLeg for FanLegs<'_, '_> {
    async fn oldest(&mut self) -> Option<OwnedOutcome> {
        FanLegs::oldest(self).await
    }
}

impl<L: OldestLeg, G: FnMut(OwnedOutcome)> LegWindow for Folded<'_, L, G> {
    type Stop = Infallible;

    async fn settle_oldest<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        &mut self,
        _shared: &Shared<O, F>,
    ) -> Result<bool, Infallible> {
        let Some(outcome) = self.legs.oldest().await else { return Ok(false) };
        (self.fold)(outcome);
        Ok(true)
    }
}

/// One fan's legs, one per subscriber-bearing peer in ascending order
/// (`fan_targets`), each on the reserved credit. `Err` is a leg that could
/// not be sent, derived never: the pump has a unit per peer and one leg
/// toward each, and a leg's five slices are within the codec's cap. The fan
/// sends no more, and the publisher reads the refusal.
async fn fan_legs<'u, O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &'u Rc<Shared<O, F>>,
    units: &'u GateUnits,
    origin: CellId,
    item: &OwnerPub,
    legs: &mut FanLegs<'_, 'u>,
    fold: &mut impl FnMut(OwnedOutcome),
) -> Result<(), SendRefused> {
    let targets = shared.pubsub.borrow().fan_targets(item.channel(), shared.cell.0);
    let mut window = Folded { legs, fold };
    for cell in targets {
        let tag = leg_tag(item, origin, cell);
        let Ok(sent) = send_windowed(&mut window, shared, async |window| {
            #[cfg(not(inf_canary_fan_draws_general))]
            let sent = send_fan_leg(
                shared,
                units,
                window.legs,
                CellId(cell),
                item.channel(),
                item.payload(),
                tag,
            )
            .await;
            // Canary: every leg a general send that waits for a credit, as if
            // no credit were kept for the fan.
            #[cfg(inf_canary_fan_draws_general)]
            let sent = {
                let fan = PubFanArgv::new(item.channel(), item.payload(), tag);
                let (to, origin) = (CellId(cell), ApplyOrigin::Program);
                send_apply(shared, units, to, origin, Protocol::Resp2, 0, fan.argv())
                    .await
                    .map(|waiter| window.legs.push(waiter))
            };
            sent
        })
        .await;
        if let Err(refused) = sent {
            debug_assert!(false, "an owner pump's fan leg is sent");
            return Err(refused);
        }
        note_fan(&shared.node);
    }
    Ok(())
}

/// The fan without the cell's reserve, derived never (the running pump
/// holds it): each leg a general send and its wait, counted as a refused
/// leg, the replies folded in leg order. `Err` is a leg that could not be
/// sent, as [`fan_legs`] has it, once every leg out has settled.
async fn fan_unreserved<'u, O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &'u Rc<Shared<O, F>>,
    units: &'u GateUnits,
    origin: CellId,
    item: &OwnerPub,
    fold: &mut impl FnMut(OwnedOutcome),
) -> Result<(), SendRefused> {
    let targets = shared.pubsub.borrow().fan_targets(item.channel(), shared.cell.0);
    let mut legs = Legs::new();
    let mut window = Folded { legs: &mut legs, fold };
    let mut fanned = Ok(());
    for cell in targets {
        let fan = PubFanArgv::new(item.channel(), item.payload(), leg_tag(item, origin, cell));
        let (to, origin) = (CellId(cell), ApplyOrigin::Program);
        let refused = &shared.node.fabric_reserve_refused_cell;
        refused.set(refused.get() + 1);
        let Ok(sent) = send_windowed(&mut window, shared, async |_| {
            send_apply(shared, units, to, origin, Protocol::Resp2, 0, fan.argv()).await
        })
        .await;
        match sent {
            Ok(waiter) => {
                note_fan(&shared.node);
                window.legs.push(waiter);
            }
            Err(refused) => {
                debug_assert!(false, "an owner pump's fan leg is sent");
                fanned = Err(refused);
                break;
            }
        }
    }
    while let Ok(true) = window.settle_oldest(shared).await {}
    fanned
}

/// ADR-0101 D2: the origin cell's leg echoes the publisher tag; every other
/// leg keeps the three-arg form.
fn leg_tag(item: &OwnerPub, origin: CellId, cell: u16) -> Option<(&[u8], &[u8])> {
    item.tag().filter(|_| cell == origin.0)
}

/// PUBSUB introspection over the cell registries: CHANNELS merges the owner
/// views (KEYS-style header arithmetic), NUMSUB sums every cell's counts,
/// NUMPAT counts the patterns live on some cell.
pub(super) async fn program_pubsub<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    units: &GateUnits,
    key: ConnKey,
    proto: Protocol,
    argv: &[&[u8]],
) -> OwnedReply {
    let sub = argv[1];
    if sub.eq_ignore_ascii_case(b"CHANNELS") && argv.len() <= 3 {
        let pattern = argv.get(2).copied();
        let local = shared.pubsub.borrow().live_owned_channels(pattern);
        let mut legs = OrderedLegs::new();
        if shared.cells > 1 && !shared.route_local_only {
            let mut request: Vec<&[u8]> = vec![b"INF.PUBSUB", b"CHANNELS"];
            if let Some(p) = pattern {
                request.push(p);
            }
            for cell in peer_cells(shared) {
                match send_ordered(shared, units, cell, &request, &mut legs).await {
                    Ok(()) => {}
                    Err(refused) => return refused.into_reply(shared, proto),
                }
            }
        }
        merge_channels(shared, proto, &local, legs).await
    } else if sub.eq_ignore_ascii_case(b"NUMSUB") {
        let answer = program_numsub(shared, units, key, proto, &argv[2..]);
        #[cfg(test)]
        let answer = poll_meter::each_poll(answer);
        answer.await
    } else if sub.eq_ignore_ascii_case(b"NUMPAT") && argv.len() == 2 {
        let answer = program_live(shared, units, proto, SubKind::Pattern);
        #[cfg(test)]
        let answer = poll_meter::each_poll(answer);
        answer.await
    } else {
        let mut reply = OpenReply::new(shared.take_reply_buf());
        pubsub::pubsub_subcommand_error(sub, &mut RespWriter::new(reply.reply(), proto));
        reply.finish()
    }
}

/// `PUBSUB NUMSUB` (ADR-0218 A2): each distinct name is asked once of every cell, the asking one
/// included, and its total is the sum of what a `PUBLISH` run on each would count for it. A leg
/// holds at most `NUMSUB_LEG_NAMES` names and one is out a peer, so a round's legs are settled
/// before the next round's are sent. A leg that did not answer its counts is the reply's error;
/// the legs out are dropped, as every read's are.
async fn program_numsub<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    units: &GateUnits,
    key: ConnKey,
    proto: Protocol,
    names: &[&[u8]],
) -> OwnedReply {
    let distinct = DistinctNames::of(names).await;
    let mut peers = if shared.route_local_only { Vec::new() } else { peer_cells(shared) };
    // Canary: a cell is not asked.
    if cfg!(inf_canary_numsub_skips_a_cell) && !peers.is_empty() {
        peers.remove(0);
    }
    let mut window = CountsWindow::new(proto, names.len());
    let mut leg: Vec<&[u8]> = vec![b"INF.PUBSUB", b"NUMSUB"];
    let mut unasked = &distinct.sorted[..];
    while !unasked.is_empty() {
        let (round, later) = unasked.split_at(leg_names(names, unasked));
        unasked = later;
        leg.truncate(2);
        leg.extend(round.iter().map(|&at| names[usize::from(at)]));
        if let Err(answer) = window.begin(shared, round, key, &leg[2..]) {
            return answer;
        }
        // A leg past the byte limit is one name, out to one peer at a time.
        let apart = leg.iter().skip(2).map(|name| name.len()).sum::<usize>() > NUMSUB_LEG_BYTES;
        for &cell in &peers {
            let sent = send_windowed(&mut window, shared, async |_| {
                send_apply(shared, units, cell, ApplyOrigin::Program, Protocol::Resp2, 0, &leg)
                    .await
            });
            match sent.await {
                Ok(Ok(waiter)) => window.legs.push(waiter),
                Ok(Err(refused)) => return refused.into_reply(shared, proto),
                Err(answer) => return answer,
            }
            if apart && let Err(answer) = window.settle(shared).await {
                return answer;
            }
        }
        if let Err(answer) = window.settle(shared).await {
            return answer;
        }
        // Canary: a lone cell answers its first round alone.
        if cfg!(inf_canary_numsub_lone_one_round) && peers.is_empty() {
            break;
        }
        // With no leg to wait for, the next names are the next poll's.
        let alone = peers.is_empty() && !unasked.is_empty();
        // Canary: a lone cell's rounds are one poll's.
        if alone && !cfg!(inf_canary_numsub_lone_one_poll) {
            YieldOnce::default().await;
        }
    }
    let mut reply = OpenReply::new(shared.take_reply_buf());
    let mut w = RespWriter::new(reply.reply(), proto);
    w.array_header(names.len() * 2);
    for (name, &first) in names.iter().zip(&distinct.first) {
        w.bulk(name);
        w.int(window.totals[usize::from(first)]);
    }
    reply.finish()
}

/// A test's meter of an introspection's polls: for `NUMSUB` the most names any of them placed and
/// the most of their bytes past its first, and the most it counted for the asking cell; for a list
/// the most names a poll merged and the most pages it read of its own cell. A poll's end is read
/// from the poll itself, not from what yields.
#[cfg(test)]
pub(in crate::plane) mod poll_meter {
    use core::cell::Cell;
    use core::future::{Future, poll_fn};
    use core::pin::pin;

    /// What one poll took, or the most any of them did.
    #[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
    pub(in crate::plane) struct PollReads {
        pub(in crate::plane) placed: usize,
        pub(in crate::plane) placed_bytes: usize,
        pub(in crate::plane) counted: usize,
        pub(in crate::plane) merged: usize,
        pub(in crate::plane) pages: usize,
    }

    const NOTHING: PollReads =
        PollReads { placed: 0, placed_bytes: 0, counted: 0, merged: 0, pages: 0 };

    thread_local! {
        static POLL: Cell<PollReads> = const { Cell::new(NOTHING) };
        static MOST: Cell<PollReads> = const { Cell::new(NOTHING) };
    }

    pub(in crate::plane) async fn each_poll<T>(answer: impl Future<Output = T>) -> T {
        let mut answer = pin!(answer);
        poll_fn(|cx| {
            POLL.set(NOTHING);
            answer.as_mut().poll(cx)
        })
        .await
    }

    fn read(poll: PollReads) {
        let most = MOST.get();
        POLL.set(poll);
        MOST.set(PollReads {
            placed: most.placed.max(poll.placed),
            placed_bytes: most.placed_bytes.max(poll.placed_bytes),
            counted: most.counted.max(poll.counted),
            merged: most.merged.max(poll.merged),
            pages: most.pages.max(poll.pages),
        });
    }

    pub(super) fn placed(name: &[u8]) {
        let poll = POLL.get();
        let bytes = if poll.placed == 0 { 0 } else { name.len() };
        read(PollReads {
            placed: poll.placed + 1,
            placed_bytes: poll.placed_bytes + bytes,
            ..poll
        });
    }

    pub(super) fn counted(names: usize) {
        let poll = POLL.get();
        read(PollReads { counted: poll.counted + names, ..poll });
    }

    pub(in crate::plane) fn merged(names: usize) {
        let poll = POLL.get();
        read(PollReads { merged: poll.merged + names, ..poll });
    }

    pub(in crate::plane) fn paged() {
        let poll = POLL.get();
        read(PollReads { pages: poll.pages + 1, ..poll });
    }

    /// The most of any poll of this thread since the last call.
    pub(in crate::plane) fn take_most() -> PollReads {
        MOST.take()
    }
}

/// A run of names taken together by a leg, or by a poll of their sort: at most `NUMSUB_LEG_NAMES`
/// of them, and past its first name at most `NUMSUB_LEG_BYTES` bytes.
#[derive(Default)]
struct NameRun {
    names: usize,
    bytes: usize,
}

impl NameRun {
    /// Takes `name` too, if the run has room for it.
    fn takes(&mut self, name: &[u8]) -> bool {
        let bytes = self.bytes + name.len();
        if self.names == NUMSUB_LEG_NAMES || (self.names > 0 && bytes > NUMSUB_LEG_BYTES) {
            return false;
        }
        self.names += 1;
        self.bytes = bytes;
        true
    }
}

/// How many of `unasked`, places in `names`, the next leg takes.
fn leg_names(names: &[&[u8]], unasked: &[u16]) -> usize {
    let mut run = NameRun::default();
    unasked.iter().take_while(|&&at| run.takes(names[usize::from(at)])).count()
}

/// A command's names by their places in it, 1,022 at most (the parser's 1,024 arguments): each
/// distinct one is asked once, so a repeated name reads one number.
struct DistinctNames {
    /// The first place of each distinct name, in the order of the names' bytes.
    sorted: Vec<u16>,
    /// For each place, the first place of its name, where the name's total is kept.
    first: Vec<u16>,
}

impl DistinctNames {
    /// Each name placed by a binary search, a run of them a poll.
    async fn of(names: &[&[u8]]) -> DistinctNames {
        let mut sorted: Vec<u16> = Vec::with_capacity(names.len());
        let mut first = Vec::with_capacity(names.len());
        let mut run = NameRun::default();
        for (at, name) in (0u16..).zip(names) {
            // Canary: the sort's run takes no bytes.
            let taken = if cfg!(inf_canary_numsub_sort_any_bytes) { &[] } else { *name };
            if !run.takes(taken) {
                // Canary: the sort is one poll's.
                if !cfg!(inf_canary_numsub_sort_one_poll) {
                    YieldOnce::default().await;
                }
                run = NameRun::default();
                run.takes(taken);
            }
            #[cfg(test)]
            poll_meter::placed(name);
            match sorted.binary_search_by(|&held| names[usize::from(held)].cmp(name)) {
                Ok(held) => first.push(sorted[held]),
                Err(place) => {
                    sorted.insert(place, at);
                    first.push(at);
                }
            }
        }
        DistinctNames { sorted, first }
    }
}

/// A `NUMSUB`'s legs out, at most one a peer, and the totals they are folded into: a settled leg
/// leaves its counts and its buffer goes back to the pool, so no outcome is kept (ADR-0218 A2).
struct CountsWindow<'a, 'u> {
    legs: Legs<'u>,
    /// The places of the names the legs out asked, in the legs' order.
    asked: &'a [u16],
    /// A total a place of the command, kept at a name's first.
    totals: Vec<i64>,
    proto: Protocol,
}

impl<'a> CountsWindow<'a, '_> {
    fn new(proto: Protocol, places: usize) -> Self {
        CountsWindow { legs: Legs::new(), asked: &[], totals: vec![0; places], proto }
    }

    /// The next round: `names`, at the places `asked`, counted on this cell first.
    fn begin<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        &mut self,
        shared: &Shared<O, F>,
        asked: &'a [u16],
        asker: ConnKey,
        names: &[&[u8]],
    ) -> Result<(), OwnedReply> {
        debug_assert!(self.legs.is_empty(), "a round's legs are settled before the next");
        self.asked = asked;
        #[cfg(test)]
        poll_meter::counted(names.len());
        let mut counts = [0u32; NUMSUB_LEG_NAMES];
        let counts = &mut counts[..asked.len()];
        match count_receivers(shared, names, Some(asker), counts) {
            Some(()) => {
                self.add(counts);
                Ok(())
            }
            None => Err(error_reply(shared, self.proto, CROSS_CELL_EXECUTION_FAILED)),
        }
    }

    /// Every leg out folded, the first that answered no counts ending the command.
    async fn settle<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        &mut self,
        shared: &Shared<O, F>,
    ) -> Result<(), OwnedReply> {
        while let Some(outcome) = self.legs.oldest().await {
            self.fold(shared, outcome)?;
        }
        Ok(())
    }

    fn fold<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        &mut self,
        shared: &Shared<O, F>,
        outcome: OwnedOutcome,
    ) -> Result<(), OwnedReply> {
        let mut counts = [0u32; NUMSUB_LEG_NAMES];
        let counts = &mut counts[..self.asked.len()];
        let answered = match outcome {
            OwnedOutcome::Reply(reply) => {
                read_leg(shared, self.proto, reply, |view| parse_counts(view, counts))
            }
            OwnedOutcome::Ok
            | OwnedOutcome::Int(_)
            | OwnedOutcome::Nil
            | OwnedOutcome::Bool(_)
            | OwnedOutcome::Err(_)
            | OwnedOutcome::Stream { .. } => {
                Err(error_reply(shared, self.proto, CROSS_CELL_EXECUTION_FAILED))
            }
        };
        // Canary: a leg that did not answer its counts is counted 0.
        #[cfg(inf_canary_numsub_failed_leg_is_zero)]
        if answered.is_err() {
            return Ok(());
        }
        let (reply, ()) = answered?;
        shared.recycle_reply_buf(reply.into_bytes());
        self.add(counts);
        Ok(())
    }

    /// Adds one cell's part of the round. A sum of 2^16 cells' counts, each below 2^24, fits.
    fn add(&mut self, counts: &[u32]) {
        for (&at, &count) in self.asked.iter().zip(counts) {
            self.totals[usize::from(at)] += i64::from(count);
        }
    }
}

impl LegWindow for CountsWindow<'_, '_> {
    /// A leg that answered no counts: the reply.
    type Stop = OwnedReply;

    async fn settle_oldest<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        &mut self,
        shared: &Shared<O, F>,
    ) -> Result<bool, OwnedReply> {
        let Some(outcome) = self.legs.oldest().await else { return Ok(false) };
        // Canary: the outcome settled is lost.
        if !cfg!(inf_canary_window_drops_settled) {
            self.fold(shared, outcome)?;
        }
        // Canary: the legs out behind it are lost.
        #[cfg(inf_canary_window_settle_drops_younger)]
        {
            self.legs = Legs::new();
        }
        Ok(true)
    }
}

/// One program leg whose outcome is read in leg order, its oldest sibling
/// settled first while the task has every unit out.
async fn send_ordered<'u, O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &'u Rc<Shared<O, F>>,
    units: &'u GateUnits,
    to: CellId,
    argv: &[&[u8]],
    legs: &mut OrderedLegs<'u>,
) -> Result<(), SendRefused> {
    let Ok(sent) = send_windowed(legs, shared, async |_| {
        send_apply(shared, units, to, ApplyOrigin::Program, Protocol::Resp2, 0, argv).await
    })
    .await;
    legs.push(sent?);
    Ok(())
}

/// `PUBSUB CHANNELS`' merge: this cell's names, then each peer's array
/// body, under one header (KEYS-style header arithmetic). Each peer leg is
/// read by `read_array_leg`, as `KEYS`'s are: its error is the reply, and a
/// success without an array header is a malformed peer reply, never the
/// client's whole answer (ADR-0190 D2, A1.2).
async fn merge_channels<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    proto: Protocol,
    local: &[Vec<u8>],
    mut legs: OrderedLegs<'_>,
) -> OwnedReply {
    let mut total = local.len();
    let mut bodies = Vec::new();
    // A fan of reads that has its answer returns it and drops the legs still out: each wait
    // gives its unit back at the drop and leaves its holder, Orphaned, until that request's one
    // reply (ADR-0177 D4). A fan that writes settles every leg it sent before it answers, so a
    // stop's barrier, which waits for no connection to be left, finds no write in flight
    // (ADR-0124 D2).
    while let Some(outcome) = legs.next_outcome().await {
        match outcome {
            OwnedOutcome::Reply(reply) => match read_array_leg(shared, proto, reply) {
                Ok(leg) => {
                    total += leg.count();
                    bodies.push(leg);
                }
                Err(answer) => return answer,
            },
            OwnedOutcome::Ok
            | OwnedOutcome::Int(_)
            | OwnedOutcome::Nil
            | OwnedOutcome::Bool(_)
            | OwnedOutcome::Err(_)
            | OwnedOutcome::Stream { .. } => {
                return error_reply(shared, proto, CROSS_CELL_EXECUTION_FAILED);
            }
        }
    }
    let mut reply = OpenReply::new(shared.take_reply_buf());
    {
        let mut w = RespWriter::new(reply.reply(), proto);
        w.array_header(total);
        for name in local {
            w.bulk(name);
        }
        for body in &bodies {
            w.encoded(body.body());
        }
    }
    for body in bodies {
        shared.recycle_reply_buf(body.into_reply().into_bytes());
    }
    reply.finish()
}

/// Owner-side handling of the internal pub/sub Apply vocabulary. Returns
/// false when `argv` is not pub/sub plumbing (the caller falls through to
/// normal Apply execution).
pub(super) fn handle_pubsub_apply<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    from: CellId,
    token: FabricToken,
    argv: &[&[u8]],
    scratch: &mut ReplyStream,
    staged: &mut Vec<(CellId, FabricToken, StagedReply)>,
) -> bool {
    let name = argv[0];
    if name.eq_ignore_ascii_case(b"INF.PUBFAN") && matches!(argv.len(), 3 | 5) {
        // Subscriber-cell delivery leg: append frames locally, reply the
        // typed per-cell receiver count. A tagged leg (ADR-0101 D3 — the
        // publisher's own cell) writes the tagged connection's frames
        // into its stash instead of its output, still counted; the
        // pump emits them right after that publish's reply.
        let tag = (argv.len() == 5).then(|| parse_publisher_tag(argv[3], argv[4])).flatten();
        // Canary: the tag unread, so the publisher's own frames are written
        // like any subscriber's.
        let own = if cfg!(inf_canary_push_self_direct) { None } else { tag };
        let (delivered, self_frames) =
            deliver_local(shared, argv[1], argv[2], own.map(|(conn, _)| conn));
        if let (Some((_, seq)), Some(own)) = (tag, self_frames)
            && let Some(dropped) = shared.conns.borrow_mut().stash_self_push(seq, own)
        {
            shared.recycle_reply_buf(dropped);
        }
        staged.push((from, token, StagedReply::Int(delivered)));
        true
    } else if name.eq_ignore_ascii_case(b"INF.PUB") && matches!(argv.len(), 3 | 5) {
        // Owner leg of a remote PUBLISH: park for the owner pump (the
        // fabric is mutably borrowed by this drain; fan-out needs sends),
        // its origin's deque reserving before the frame's one flat copy
        // (ADR-0177 D6); a full deque, derived never, refuses before any
        // effect.
        let parked = shared.owner_pubs.borrow_mut().publish_with(from, &shared.node, || {
            let mut buf = shared.take_cmd_buf();
            buf.clear();
            stage_argv_block(&mut buf, &argv[1..]);
            OwnerPub { token, frame: OwnedCmd::from_staged(buf) }
        });
        if let Err(ParkedFull) = parked {
            staged.push((from, token, StagedReply::Refused));
        }
        true
    } else if name.eq_ignore_ascii_case(b"INF.SUBD") && argv.len() == 4 {
        match SubKind::from_wire_tag(argv[1]) {
            Some(kind) => {
                let delta: i32 = if argv[3] == b"-1" { -1 } else { 1 };
                shared.pubsub.borrow_mut().apply_delta(kind, argv[2], from.0, delta);
                staged.push((from, token, StagedReply::Int(0)));
            }
            None => staged.push((from, token, StagedReply::Refused)),
        }
        true
    } else if name.eq_ignore_ascii_case(b"INF.PUBSUB") && argv.len() >= 2 {
        if argv[1].eq_ignore_ascii_case(b"NUMSUB")
            && (3..=2 + NUMSUB_LEG_NAMES).contains(&argv.len())
        {
            staged.push((from, token, answer_numsub_leg(shared, &argv[2..], scratch)));
        } else if argv[1].eq_ignore_ascii_case(b"LIVE") {
            staged.push((from, token, answer_live_leg(shared, &argv[2..], scratch)));
        } else if argv[1].eq_ignore_ascii_case(b"CHANNELS") && argv.len() <= 3 {
            let names = shared.pubsub.borrow().live_owned_channels(argv.get(2).copied());
            let start = scratch.len();
            let reply = scratch.open();
            let mut w = RespWriter::new(reply, Protocol::Resp2);
            w.array_header(names.len());
            for name in &names {
                w.bulk(name);
            }
            let outcome = reply.outcome();
            staged.push((from, token, StagedReply::Bytes(start, scratch.len(), outcome)));
        } else {
            staged.push((from, token, StagedReply::Refused));
        }
        true
    } else {
        false
    }
}

/// A `NUMSUB` leg's answer: an array of this cell's counts in the names' order, or a refusal where
/// a list's number is past its members, never a count.
fn answer_numsub_leg<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    names: &[&[u8]],
    scratch: &mut ReplyStream,
) -> StagedReply {
    let mut counts = [0u32; NUMSUB_LEG_NAMES];
    let counts = &mut counts[..names.len()];
    if count_receivers(shared, names, None, counts).is_none() {
        return StagedReply::Refused;
    }
    let start = scratch.len();
    let reply = scratch.open();
    let mut w = RespWriter::new(reply, Protocol::Resp2);
    w.array_header(counts.len());
    for &count in counts.iter() {
        w.int(i64::from(count));
    }
    let outcome = reply.outcome();
    StagedReply::Bytes(start, scratch.len(), outcome)
}

/// How many connections of each name's delivery list here a `PUBLISH` run at this step counts for
/// the name (ADR-0218 A2): the count its list keeps, and `asker`'s own subscription where its slot
/// is not counted and its own `PUBLISH`'s arm is (a slot flushing with its stream ended). `None`
/// where a list's number is past its members.
fn count_receivers<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    names: &[&[u8]],
    asker: Option<ConnKey>,
    counts: &mut [u32],
) -> Option<()> {
    debug_assert_eq!(names.len(), counts.len());
    let mut conns = shared.conns.borrow_mut();
    let registry = shared.pubsub.borrow();
    let own = asker.filter(|key| conns.get_mut(*key).is_some_and(|conn| conn.counts_itself_only()));
    registry.count_begins();
    for (count, name) in counts.iter_mut().zip(names) {
        *count = registry.receivers(name)?;
        // The oracle of debug builds, off where a plant breaks the number: there the wire judges.
        #[cfg(all(
            debug_assertions,
            not(inf_canary_numsub_close_stays_counted),
            not(inf_canary_numsub_commit_ignores_slot),
            not(inf_canary_numsub_leave_ignores_side),
        ))]
        {
            let counted = |key| conns.get_mut(key).is_some_and(|conn| conn.side() == Side::Counted);
            let recounted = registry.recounts_to(name, *count, counted);
            debug_assert!(recounted, "a list's number is its members no PUBLISH counts");
        }
        // Canary: the list is recounted by its members' slots.
        #[cfg(inf_canary_numsub_walks_slots)]
        {
            let counted = |key| conns.get_mut(key).is_some_and(|conn| conn.side() == Side::Counted);
            *count = registry.receivers_walked(name, counted);
        }
        // Canary: the as-built count, which the owner of a name alone answers.
        #[cfg(inf_canary_numsub_owner_flags)]
        {
            *count = registry.owner_flags(name);
        }
        // Canary: a reservation is counted.
        #[cfg(inf_canary_numsub_counts_reserved)]
        {
            *count += registry.reserved_for(name);
        }
        // Canary: the asker's own subscription is not counted for it.
        if !cfg!(inf_canary_numsub_own_uncounted)
            // Canary: it is counted in a name it does not hold.
            && own.is_some_and(|key| {
                cfg!(inf_canary_numsub_own_any_name) || registry.receives(name, key)
            })
        {
            *count += 1;
        }
    }
    registry.count_ends(names);
    Some(())
}

/// Delivers one published message to this cell's local subscribers:
/// complete frames append to each subscriber connection's staged output
/// (per-connection protocol — RESP3 push, RESP2 array), channel
/// subscriptions before pattern subscriptions, then the output cap
/// (M1-S11) is enforced. Returns the receiver count and — when `defer`
/// names the publishing connection — its own frames, held back so they
/// follow the publish reply (the Redis self-delivery order).
fn deliver_local<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    channel: &[u8],
    payload: &[u8],
    defer: Option<ConnKey>,
) -> (i64, Option<SelfFrames>) {
    let mut delivered: i64 = 0;
    // Canary: a publish that met a reservation is not counted.
    if !cfg!(inf_canary_push_skips_uncounted) && shared.pubsub.borrow().meets_reserved(channel) {
        let skips = &shared.node.pubsub_reserved_skips_cell;
        skips.set(skips.get() + 1);
    }
    // The publisher's own frames, held back to follow the publish reply:
    // pushes, whose outcome nothing reads. The common publisher is not
    // itself subscribed and opens none.
    let mut deferred = None;
    shared.pubsub.borrow().each_target(channel, |target, matched| {
        let write = |frame: MessageFrame<'_>| {
            pubsub::write_message(frame, matched, channel, payload);
        };
        delivered += i64::from(deliver_one(shared, target, defer, &mut deferred, write));
    });
    let node = &shared.node;
    node.pubsub_delivered.set(node.pubsub_delivered.get() + delivered.unsigned_abs());
    (delivered, deferred)
}

fn deliver_one<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    target: PushTarget<'_, ConnKey>,
    defer: Option<ConnKey>,
    deferred: &mut Option<SelfFrames>,
    write: impl FnOnce(MessageFrame<'_>),
) -> bool {
    let now_ms = shared.now.get().as_millis();
    let caps = shared.knobs.get().cob_pubsub;
    let mut conns = shared.conns.borrow_mut();
    let Some(receiver) = conns.receiver(target) else { return false };
    let delivery = receiver.delivery(defer);
    match delivery {
        Delivery::Gone => {}
        Delivery::HoldOwn => receiver.hold_own(deferred, write),
        Delivery::Push => {
            let id = receiver.client_id();
            if let Some(link) = receiver.push(write) {
                enforce_output_cap(&shared.node, link, id, now_ms, caps);
            }
        }
        Delivery::CountedUnwritten | Delivery::UncountedUnwritten => {
            let dropped = &shared.node.flushing_deliveries_dropped;
            dropped.set(dropped.get() + 1);
        }
    }
    delivery.counted()
}

/// `client-output-buffer-limit pubsub` (M1-S11): the hard cap kills at
/// once; the soft cap kills once more than `soft_s` whole seconds of the
/// clock have passed continuously over it, seconds counted as Redis counts
/// them: a cap of N kills in the second after them, and one of 0 in the
/// first. Back under it, the count starts afresh, where Redis keeps the
/// first time over of a client whose output drained whole. The kill is
/// the CLIENT KILL handshake (registry mark + MAINTAIN sweep close) —
/// delivery never touches another connection's I/O state directly, and the
/// connection (with its buffered output) frees on close.
pub(super) fn enforce_output_cap(
    node: &NodeInfo,
    conn: &mut Link,
    id: u64,
    now_ms: u64,
    caps: (u64, u64, u64),
) {
    let (hard, soft, soft_s) = caps;
    if conn.cob_kill_sent {
        return;
    }
    let used = conn.out_len() as u64;
    let over_hard = hard > 0 && used > hard;
    let soft_expired = if soft > 0 && used > soft {
        if conn.cob_soft_since_ms == 0 {
            conn.cob_soft_since_ms = now_ms.max(1);
        }
        (now_ms / 1_000).saturating_sub(conn.cob_soft_since_ms / 1_000) > soft_s
    } else {
        conn.cob_soft_since_ms = 0;
        false
    };
    if (over_hard || soft_expired) && node.clients.borrow_mut().request_kill(id) {
        conn.cob_kill_sent = true;
        node.cob_disconnections.set(node.cob_disconnections.get() + 1);
    }
}

fn note_fan(node: &NodeInfo) {
    node.pubsub_fan_msgs.set(node.pubsub_fan_msgs.get() + 1);
}
