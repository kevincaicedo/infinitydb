//! Pub/sub plane programs (M1-S10/S11): subscription deltas to owner
//! cells, the owner-side publish pump, local delivery, and the output cap.

use core::convert::Infallible;
#[cfg(test)]
use core::pin::pin;

use inf_wire::Refusal;

use super::conn::{Delivery, ask_room, confirm_window};
use super::dispatch::PublishCount;
use super::live::{answer_live_leg, program_live};
use super::pumps::YieldOnce;
use super::scatter::{parse_counts, read_leg};
use super::*;
use crate::limits::{NUMSUB_LEG_BYTES, NUMSUB_LEG_NAMES, SUBSCRIPTION_SLICE_NAMES};
use crate::pubsub::{Admitted, Listing};

// ---- pub/sub plane programs (M1-S10/S11) ----------------------------------------

/// `SUBSCRIBE` and `PSUBSCRIBE` at their place in the pipeline (ADR-0248
/// D1), refused whole or run a window at a time ([`confirm_window`]), each
/// window [`subscribe_window`] once its receivers are taken. So a client that
/// names more than its account confirms and does not read is held between two
/// of them, subscribed to the names before it alone.
pub(super) async fn subscribe<'u, O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &'u Rc<Shared<O, F>>,
    units: &'u GateUnits,
    key: ConnKey,
    kind: SubKind,
    names: &[&[u8]],
    mut drained: Drained<'_>,
) -> Subscribed {
    let cells = shared.cells;
    let admission = shared.with_conn(key, |conn| {
        Ok((conn.admit_names(names, kind, cells)?, window_receivers(shared, conn)))
    });
    let (mut admitted, receivers) = match admission {
        Some(Ok(admission)) => admission,
        Some(Err(refusal)) => return Subscribed::Refused(refusal),
        None => return Subscribed::Vacant,
    };
    debug_assert!(!admitted.names().is_empty(), "a subscription names one at the least");
    while !admitted.names().is_empty() {
        let window = confirm_window(admitted.names().iter().copied(), receivers);
        let Some(grant) = drained.room(shared, key, window.wants).await else {
            return Subscribed::Vacant;
        };
        let names = (admitted.take_first(window.count), window.bytes);
        let emitted = subscribe_window(shared, units, key, names, (drained.step(), grant)).await;
        if emitted == Emitted::Vacant {
            return Subscribed::Vacant;
        }
    }
    Subscribed::Confirmed
}

/// One window of a subscription, its receivers taken: the context gains the
/// `names` and the cell reserves them, a delivery target of none; the 0→1
/// deltas are acknowledged; then one step makes them delivery targets and
/// writes the confirmations, of `bytes` at most.
async fn subscribe_window<'u, O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &'u Rc<Shared<O, F>>,
    units: &'u GateUnits,
    key: ConnKey,
    (names, bytes): (Admitted<'_>, usize),
    permit: (DrainedWindow<'_>, ReplyGrant),
) -> Emitted {
    let (kind, cells) = (names.kind(), shared.cells);
    let mut frames = OpenReply::new(shared.take_reply_buf());
    ask_room(frames.reply(), bytes);
    let gained = shared.with_conn(key, |conn| conn.subscribe_names(names, cells, frames.reply()));
    let frames = frames.finish();
    debug_assert!(
        bytes > permit.1.bytes() || frames.capacity() <= permit.1.bytes(),
        "confirm-grown: a window's confirmations wait in more than its receivers"
    );
    let Some(added) = gained else { return Emitted::Vacant };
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
        shared.conns.borrow_mut().confirm(permit, &mut shared.pubsub.borrow_mut(), step);
    shared.recycle_reply_buf(frames.into_bytes());
    if emitted == Emitted::Vacant {
        flush_sub_deltas(shared, units, notes).await;
    }
    emitted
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
/// D1), a window at a time: its receivers taken, one step ends its
/// subscriptions and writes their confirmations; then the 1→0 deltas ship,
/// and their acks are awaited before the next window and before the pump's
/// next command. Named, a command whose confirmations its account holds is
/// one window. A bare form ends [`SUBSCRIPTION_SLICE_NAMES`] a window at the
/// most, each past the first on a later turn of the cell, so a push for a
/// name it has not ended may lie between two of its slices' confirmations.
/// The receivers come before the turn: a slice that has its turn never sleeps
/// on its client. The pump runs nothing else meanwhile: no name is gained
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
    let (mut names, mut later) = (names, false);
    loop {
        let Some(window) = shared.with_conn(key, |conn| {
            let receivers = window_receivers(shared, conn);
            let held = conn.cx.subscriptions.names(kind).first(SUBSCRIPTION_SLICE_NAMES);
            match bare {
                true => confirm_window(held.map(|(name, _)| name), receivers),
                false => confirm_window(names.iter().copied(), receivers),
            }
        }) else {
            return false;
        };
        let turns = bare && later;
        let taken = window_room(shared, key, &mut drained, (window.wants, turns)).await;
        let Some(grant) = taken else { return false };
        let ends = match bare {
            true => Ends::First(window.count),
            false => {
                let (ends, rest) = names.split_at(window.count);
                names = rest;
                Ends::Named(ends)
            }
        };
        let step = ConfirmStep::Unsubscribe { key, kind, ends, bytes: window.bytes };
        let (emitted, notes) = shared.conns.borrow_mut().confirm(
            (drained.step(), grant),
            &mut shared.pubsub.borrow_mut(),
            step,
        );
        flush_sub_deltas(shared, units, notes).await;
        if emitted == Emitted::Vacant {
            return false;
        }
        let held = |conn: &mut Conn| !conn.cx.subscriptions.names(kind).is_empty();
        let left = if bare { shared.with_conn(key, held) == Some(true) } else { !names.is_empty() };
        if !left {
            return true;
        }
        later = true;
    }
}

/// The most receivers a window of `conn`'s confirmations wants: its own
/// account's bound, for a wider want fits no empty account and waits for
/// ever (ADR-0249 D8). A slot that cannot send waits for none: its cell's.
fn window_receivers<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    conn: &mut Conn,
) -> u32 {
    conn.receivers().unwrap_or_else(|| shared.conn_receivers.get())
}

/// What an unsubscription's window takes before its step: its receivers,
/// then, where it `turns`, a bare form's slice past its first, the cell's
/// turn. `None` where the connection is gone.
#[must_use = "a window's receivers return to their connection's account"]
async fn window_room<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    key: ConnKey,
    drained: &mut Drained<'_>,
    (wants, turns): (Wants, bool),
) -> Option<ReplyGrant> {
    // Canary: a slice takes its turn, then asks for its receivers.
    if turns && cfg!(inf_canary_reply_turn_before_room) {
        next_slice_turn(shared).await;
        return drained.room(shared, key, wants).await;
    }
    // Canary: a later slice writes with no receiver taken for it.
    let grant = if turns && cfg!(inf_canary_reply_slice_unreserved) {
        ReplyGrant::unlinked(Wants::NONE)
    } else {
        drained.room(shared, key, wants).await?
    };
    if turns {
        next_slice_turn(shared).await;
    }
    Some(grant)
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
/// the owner views, whose lists may be held (ADR-0249 D8).
#[allow(clippy::wildcard_enum_match_arm, reason = "ADR-0143: column pubsub")]
pub(super) async fn dispatch_pubsub<
    'u,
    O: PlaneObserver + 'static,
    F: SegmentFs + Clone + 'static,
>(
    shared: &'u Rc<Shared<O, F>>,
    units: &'u GateUnits,
    (window, key): (&mut Window<'u>, ConnKey),
    id: CommandId,
    argv: &[&[u8]],
    proto: Protocol,
) -> Result<PendingReply<'u>, Hold> {
    Ok(match id {
        CommandId::Publish => {
            let (channel, payload) = (argv[1], argv[2]);
            let own = own_sequence(shared, key);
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
                // count reply (Redis order): they wait at its account.
                let own_frames = own.map(|sequence| (key, sequence));
                let acc = deliver_local(shared, channel, payload, own_frames);
                let targets = shared.pubsub.borrow().fan_targets(channel, shared.cell.0);
                let mut legs = CountedLegs::new(acc, proto, LegReceivers::acks());
                for cell in targets {
                    let fan = PubFanArgv::new(channel, payload, None);
                    let (to, origin) = (CellId(cell).into(), ApplyOrigin::Program);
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
                match own {
                    Some(sequence) => {
                        PendingReply::Published { count: PublishCount::Local(legs), sequence }
                    }
                    None => PendingReply::Counted(legs),
                }
            } else {
                // ADR-0101 D1: a subscribed publisher tags the forward
                // with `(conn, seq)` so the owner's fan leg back to this
                // cell defers the publisher's own frames to the reply
                // (Redis: reply, then push). Subscription commands are
                // conn-state barriers, so the set cannot change while the
                // publish is in flight; unsubscribed publishers pay
                // nothing and keep the three-arg form.
                let mut conn_buf = [0u8; 20];
                let mut seq_buf = [0u8; 20];
                let mut publ: [&[u8]; 5] = [&b"INF.PUB"[..], channel, payload, b"", b""];
                let argc = match own {
                    Some(sequence) => {
                        publ[3] = u64_decimal(&mut conn_buf, key.packed());
                        publ[4] = u64_decimal(&mut seq_buf, sequence);
                        5
                    }
                    None => 3,
                };
                let (to, origin) = (owner.into(), ApplyOrigin::Program);
                match send_apply(shared, units, to, origin, Protocol::Resp2, 0, &publ[..argc]).await
                {
                    Ok(waiter) => match own {
                        Some(sequence) => PendingReply::Published {
                            count: PublishCount::Remote { waiter, proto },
                            sequence,
                        },
                        None => PendingReply::Remote { waiter, proto },
                    },
                    Err(refused) => PendingReply::Done(refused.into_reply(shared, proto)),
                }
            }
        }
        CommandId::Pubsub => {
            PendingReply::Done(program_pubsub(shared, units, (window, key), proto, argv).await?)
        }
        _ => unreachable!("the barrier drains the subscribe family's window"),
    })
}

/// The sequence a subscribed connection's `PUBLISH` holds its own frames
/// under, whoever owns the channel; `None` for a publisher that has none.
fn own_sequence<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    key: ConnKey,
) -> Option<u64> {
    let next = |conn: &mut Conn| {
        let subscribed = !conn.cx.subscriptions.is_empty();
        subscribed.then(|| {
            conn.publish_seq += 1;
            conn.publish_seq
        })
    };
    shared.with_conn(key, next).flatten()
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
        send_apply(shared, units, to.into(), ApplyOrigin::Program, Protocol::Resp2, 0, subd).await
    })
    .await;
    match sent {
        Ok(waiter) => legs.push(waiter),
        // A delta the codec refuses is skipped: the subscription's reply is
        // its own frames, and a delta's four slices are within the cap.
        Err(SendRefused::Reply(_)) => {}
        Err(SendRefused::NoUnit | SendRefused::Follows) => {
            debug_assert!(false, "a task with no leg out has a unit, and a delta follows none");
        }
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
        let mut total = deliver_local(&shared, item.channel(), item.payload(), None);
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
    receivers: LegReceivers,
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

    fn receivers(&self) -> &LegReceivers {
        &self.receivers
    }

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
    let mut window = Folded { legs, fold, receivers: LegReceivers::acks() };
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
                let (to, origin) = (CellId(cell).into(), ApplyOrigin::Program);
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
    let mut window = Folded { legs: &mut legs, fold, receivers: LegReceivers::acks() };
    let mut fanned = Ok(());
    for cell in targets {
        let fan = PubFanArgv::new(item.channel(), item.payload(), leg_tag(item, origin, cell));
        let (to, origin) = (CellId(cell).into(), ApplyOrigin::Program);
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

/// PUBSUB introspection over the cell registries, each cell answering for its
/// own subscribers (ADR-0248 D4): CHANNELS lists the channels live on some
/// cell, NUMPAT counts the patterns that are, NUMSUB sums every cell's counts.
pub(super) async fn program_pubsub<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    units: &GateUnits,
    (window, key): (&mut Window<'_>, ConnKey),
    proto: Protocol,
    argv: &[&[u8]],
) -> Result<OwnedReply, Hold> {
    let sub = argv[1];
    // A cell's page stands until its names are merged: a receiver each.
    let cells = if shared.route_local_only { 1 } else { shared.cells };
    Ok(if sub.eq_ignore_ascii_case(b"CHANNELS") && argv.len() <= 3 {
        let listing = Listing { kind: SubKind::Channel, pattern: argv.get(2).copied() };
        let legs = window.gather(shared, key, u32::from(cells))?;
        program_list(shared, units, key, proto, listing, legs).await
    } else if sub.eq_ignore_ascii_case(b"NUMSUB") {
        let legs = window.fan(shared, key, usize::from(cells) - 1);
        let answer = program_numsub(shared, units, key, proto, &argv[2..], legs);
        #[cfg(test)]
        let answer = pin!(answer);
        #[cfg(test)]
        let answer = poll_meter::each_poll(answer);
        answer.await
    } else if sub.eq_ignore_ascii_case(b"NUMPAT") && argv.len() == 2 {
        let listing = Listing { kind: SubKind::Pattern, pattern: None };
        let legs = window.gather(shared, key, u32::from(cells))?;
        program_list(shared, units, key, proto, listing, legs).await
    } else {
        let mut reply = OpenReply::new(shared.take_reply_buf());
        pubsub::pubsub_subcommand_error(sub, &mut RespWriter::new(reply.reply(), proto));
        reply.finish()
    })
}

/// One list's program: [`program_live`], its polls metered under test.
async fn program_list<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    units: &GateUnits,
    asker: ConnKey,
    proto: Protocol,
    listing: Listing<'_>,
    receivers: LegReceivers,
) -> OwnedReply {
    let answer = program_live(shared, units, asker, proto, listing, receivers);
    #[cfg(test)]
    let answer = pin!(answer);
    #[cfg(test)]
    let answer = poll_meter::each_poll(answer);
    answer.await
}

/// `PUBSUB NUMSUB` (ADR-0248 D4): each distinct name is asked once of every cell, the asking one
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
    receivers: LegReceivers,
) -> OwnedReply {
    let distinct = DistinctNames::of(names).await;
    let mut peers = if shared.route_local_only { Vec::new() } else { peer_cells(shared) };
    // Canary: a cell is not asked.
    if cfg!(inf_canary_numsub_skips_a_cell) && !peers.is_empty() {
        peers.remove(0);
    }
    let mut window = CountsWindow::new(proto, names.len(), receivers);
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
                let to = cell.into();
                send_apply(shared, units, to, ApplyOrigin::Program, Protocol::Resp2, 0, &leg).await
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
    use core::pin::Pin;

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

    /// Awaits `answer`, whose task holds it once: the strides a test build reads are the shipped
    /// build's.
    pub(in crate::plane) async fn each_poll<T>(mut answer: Pin<&mut impl Future<Output = T>>) -> T {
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
/// leaves its counts and its buffer goes back to the pool, so no outcome is kept (ADR-0248 D4).
struct CountsWindow<'a, 'u> {
    legs: Legs<'u>,
    /// The places of the names the legs out asked, in the legs' order.
    asked: &'a [u16],
    /// A total a place of the command, kept at a name's first.
    totals: Vec<i64>,
    proto: Protocol,
}

impl<'a> CountsWindow<'a, '_> {
    fn new(proto: Protocol, places: usize, receivers: LegReceivers) -> Self {
        CountsWindow { legs: Legs::over(receivers), asked: &[], totals: vec![0; places], proto }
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

    fn receivers(&self) -> &LegReceivers {
        self.legs.receivers()
    }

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
        // publisher's own cell) holds the tagged connection's frames at
        // its account instead of its output, still counted; the pump
        // emits them right after that publish's reply.
        let tag = (argv.len() == 5).then(|| parse_publisher_tag(argv[3], argv[4])).flatten();
        // Canary: the tag unread, so the publisher's own frames are written
        // like any subscriber's.
        let own = if cfg!(inf_canary_push_self_direct) { None } else { tag };
        let delivered = deliver_local(shared, argv[1], argv[2], own);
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
/// the name (ADR-0248 D4): the count its list keeps, and `asker`'s own subscription where its slot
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
/// (M1-S11) is enforced at each. The frames of the publishing connection,
/// which `own` names with its publish's sequence, are held at its account
/// until the publish reply (the Redis self-delivery order), and judged as
/// they are held: once one passes its limit no other is written. Returns the
/// receiver count.
fn deliver_local<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    channel: &[u8],
    payload: &[u8],
    own: Option<(ConnKey, u64)>,
) -> i64 {
    let mut delivered: i64 = 0;
    // Canary: a publish that met a reservation is not counted.
    if !cfg!(inf_canary_push_skips_uncounted) && shared.pubsub.borrow().meets_reserved(channel) {
        let skips = &shared.node.pubsub_reserved_skips_cell;
        skips.set(skips.get() + 1);
    }
    shared.pubsub.borrow().each_target(channel, |target, matched| {
        let write = |frame: MessageFrame<'_>| {
            pubsub::write_message(frame, matched, channel, payload);
        };
        delivered += i64::from(deliver_one(shared, target, own, write));
    });
    // Canary: the publisher's own frames are judged once, behind the last.
    #[cfg(inf_canary_reply_own_judged_whole)]
    if let Some((publisher, _)) = own {
        judge_own_for_plant(shared, publisher);
    }
    let node = &shared.node;
    node.pubsub_delivered.set(node.pubsub_delivered.get() + delivered.unsigned_abs());
    delivered
}

#[cfg(inf_canary_reply_own_judged_whole)]
fn judge_own_for_plant<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    publisher: ConnKey,
) {
    let (now_ms, caps) = (shared.now.get().as_millis(), shared.knobs.get().cob_pubsub);
    let _ = shared.with_conn(publisher, |conn| {
        let id = conn.cx.id;
        if let Some(link) = conn.link_mut() {
            enforce_output_cap(&shared.node, link, id, now_ms, caps);
        }
    });
}

fn deliver_one<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    target: PushTarget<'_, ConnKey>,
    own: Option<(ConnKey, u64)>,
    write: impl FnOnce(MessageFrame<'_>),
) -> bool {
    let now_ms = shared.now.get().as_millis();
    let caps = shared.knobs.get().cob_pubsub;
    let mut conns = shared.conns.borrow_mut();
    let Some(receiver) = conns.receiver(target) else { return false };
    let mut delivery = receiver.delivery(own.map(|(publisher, _)| publisher));
    let written = matches!(delivery, Delivery::Push | Delivery::HoldOwn);
    // The client closes at the sweep of its mark: nothing more is held for
    // it, and it counts until then, as Redis counts a client to be closed
    // (ADR-0249 D10).
    if written && to_be_killed(&shared.node, &receiver) {
        delivery = Delivery::CountedUnwritten;
    }
    let id = receiver.client_id();
    let charged = match delivery {
        Delivery::Gone => None,
        Delivery::HoldOwn => {
            debug_assert!(own.is_some(), "a frame is held for the publisher it names");
            own.and_then(|(_, sequence)| receiver.hold_own(sequence, write))
                // Canaries: the frame is not judged, or behind the last alone.
                .filter(|_| {
                    !cfg!(inf_canary_reply_own_frames_unjudged)
                        && !cfg!(inf_canary_reply_own_judged_whole)
                })
        }
        Delivery::Push => receiver.push(write),
        Delivery::CountedUnwritten | Delivery::UncountedUnwritten => {
            let dropped = &shared.node.flushing_deliveries_dropped;
            dropped.set(dropped.get() + 1);
            None
        }
    };
    if let Some((link, charged)) = charged {
        judge_message(&shared.node, link, charged, id, now_ms, caps);
    }
    delivery.counted()
}

/// Whether `receiver`'s client has a kill's mark, `CLIENT KILL`'s or an
/// output limit's.
#[inline]
fn to_be_killed(node: &NodeInfo, receiver: &conn::Receiver<'_, '_>) -> bool {
    // Canary: a push after the mark is written.
    !cfg!(inf_canary_reply_push_after_kill)
        && node.clients.borrow().kill_marked(receiver.client_id())
}

/// A message charged to `conn` meets its output limit where it is charged,
/// whether it is in the output or waits (ADR-0249 D10).
#[inline]
fn judge_message(
    node: &NodeInfo,
    conn: &mut Link,
    _: Charged,
    id: u64,
    now_ms: u64,
    caps: (u64, u64, u64),
) {
    enforce_output_cap(node, conn, id, now_ms, caps);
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
    let most = &node.conn_output_unsent_bytes_max;
    most.set(most.get().max(used));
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

#[cfg(test)]
#[allow(clippy::disallowed_types, reason = "test-only: std containers in test code (ADR-0163 D2)")]
mod tests {
    use core::task::{Context, Poll, Waker};

    use super::*;
    use crate::plane::wire_rig::{Rig, frame};

    /// The fan of a pump that holds no reserve sends every subscriber's cell its own leg.
    #[test]
    fn a_fan_without_the_reserve_reaches_each_cell_once() {
        const SUBSCRIBER: RawFd = 7;
        let mut rig = Rig::new(3);
        let channel = rig.key_on(0, "c");
        for cell in [1, 2] {
            rig.accept(cell, SUBSCRIBER);
            rig.send(cell, SUBSCRIBER, &frame(&[b"SUBSCRIBE", &channel]));
        }
        rig.rounds(8);
        let confirmed = [1, 2].map(|cell| rig.written(cell, SUBSCRIBER).len());
        let shared = Rc::clone(&rig.cells[0].plane.shared);
        let units = shared.gate.borrow().units(8).expect("a task's units");
        let mut buf = Vec::new();
        stage_argv_block(&mut buf, &[&channel, b"m"]);
        let item = OwnerPub { token: FabricToken(0), frame: OwnedCmd::from_staged(buf) };
        let mut receivers = 0;
        let mut fold = |outcome: OwnedOutcome| {
            let OwnedOutcome::Int(count) = outcome else { panic!("a leg answers a count") };
            receivers += count;
        };
        {
            let mut fan = pin!(fan_unreserved(&shared, &units, CellId(0), &item, &mut fold));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(fan.as_mut().poll(&mut cx).is_pending(), "engagement: the legs are out");
            rig.rounds(8);
            assert!(matches!(fan.as_mut().poll(&mut cx), Poll::Ready(Ok(()))), "every leg settled");
        }
        assert_eq!(receivers, 2, "each cell counts its subscriber");
        for (cell, confirmed) in [1, 2].into_iter().zip(confirmed) {
            let read = rig.written(cell, SUBSCRIBER)[confirmed..].to_vec();
            assert_eq!(read, frame(&[b"message", &channel, b"m"]), "cell {cell} reads it once");
        }
    }
}
