//! Maintenance pumps: namespace apply (flat and tiered), the `gated` task
//! that publishes `always` verdicts (ADR-0177 D3), the shadow-slot settle
//! pump (ADR-0093), and the compaction pump — each a resumable future that
//! yields between bounded slices (L6).

use core::future::Future;
use core::pin::Pin;
use core::task::{Context, Poll};

use super::ns_applies::{LaneStep, TakenApply};
use super::tiered::{LeftBy, MayWait, OnPump, Seat};
use super::*;
use crate::limits::GATED_REPLIES_PER_POLL;
use crate::tier_cell::TierScan;

/// What an origin's apply pump does.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) enum PumpState {
    /// It runs its queue, or a cold read of the command at its head.
    Runs,
    /// It read its queue empty and parked: FABRIC-IN wakes it when it queues
    /// an apply.
    Idle,
    /// The command at its head waits for staging room (ADR-0083 D1), and what
    /// stands behind it waits too.
    Room,
}

/// Waits until the staging buffer drained once. `pump` is the pump the
/// command runs on, which says so meanwhile.
pub(super) async fn staging_room<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    pump: Option<OnPump>,
) {
    // Canary: the pump does not say what it waits for.
    let pump = pump.filter(|_| !cfg!(inf_canary_pump_room_unsaid));
    let wait = shared.durable.borrow().as_ref().map(|cell| cell.drained.wait(()));
    let say = |state| {
        if let Some(pump) = pump {
            shared.ns_pumps.borrow_mut()[usize::from(pump.origin().0)] = state;
        }
    };
    if let Some(wait) = wait {
        say(PumpState::Room);
        wait.await;
        say(PumpState::Runs);
    }
}

/// One origin cell's namespace-apply pump (M4-S26; generalized by
/// M4.5-S27): applies arrive in fabric FIFO order and it runs its queue
/// in that order — a suspended cold read (tiered) or a staging park (flat
/// under pressure, ADR-0083 D1) holds the queue behind it. It waits for no
/// extent (ADR-0255 D2): a command that would leaves for a lane, with
/// nothing done, and the next entry is taken in the same step; what its
/// connection sent after it joins the lane as the pump meets it, so one
/// connection's commands take effect in the order it sent them. A plain
/// `SET` of a cold key leaves so to read its record, while a lane is free for
/// that (ADR-0278 D9). Made at
/// plane start and never ending (ADR-0177 D2): it parks
/// when its queue drains (the flag and the emptiness check share one
/// borrow, so an enqueue after it always finds the flag and wakes it).
pub(super) async fn ns_apply_pump<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: Rc<Shared<O, F>>,
    origin: u16,
) {
    let from = CellId(origin);
    loop {
        let next = {
            let mut applies = shared.ns_applies.borrow_mut();
            let taken = applies.take(from, &shared.node);
            if taken.is_none() {
                shared.ns_pumps.borrow_mut()[usize::from(origin)] = PumpState::Idle;
            }
            taken
        };
        let Some(taken) = next else {
            park().await;
            continue;
        };
        match apply_parked(&shared, from, &taken.item, OnPump::serving(from)).await {
            Ok(()) => answered(&shared, from, taken),
            Err(by) => leave_pump(&shared, from, taken, by),
        }
    }
}

/// An apply was answered: its slot is free, its arguments' buffer recycled.
fn answered<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    from: CellId,
    taken: TakenApply,
) {
    let args = shared.ns_applies.borrow_mut().done(from, taken);
    shared.recycle_cmd_buf(args.into_buf());
}

/// The one refusal of a lane (ADR-0255 D3), before any effect.
const ERR_BLOB_WRITES: &str = "TRYAGAIN too many blob writes wait at this key's cell";

/// A command left its pump with nothing done: it opens its connection's lane,
/// which MAINTAIN gives a task, or is refused as one judged here too many. For
/// one that left to read its cold record a lane was free in this step (ADR-0278
/// D9).
fn leave_pump<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    from: CellId,
    taken: TakenApply,
    by: LeftBy,
) {
    // Its origin paced it by its row alone (ADR-0255 D3).
    debug_assert!(
        by != LeftBy::Extent || states_its_read(shared, &taken),
        "read-not-stated: a command that read an extent is paced as one that reads no value"
    );
    if by == LeftBy::Read {
        shared.ns_applies.borrow_mut().leave_to_read(from, &shared.node, taken);
        return;
    }
    let judged = by == LeftBy::Judged;
    let left = shared.ns_applies.borrow_mut().leave(from, &shared.node, taken, judged);
    let Err(taken) = left else { return };
    shared.node.blob_writes_refused.set(shared.node.blob_writes_refused.get() + 1);
    reply_now(
        shared,
        from,
        taken.item.token,
        error_reply(shared, taken.item.proto, ERR_BLOB_WRITES),
    );
    answered(shared, from, taken);
}

/// Whether the row of a parked apply says that it needs its key's value.
fn states_its_read<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    taken: &TakenApply,
) -> bool {
    let argv = taken.item.args.slices();
    let read = NsApplyRead::of(shared, taken.item.ns, &argv);
    read.meta().is_some_and(|meta| meta.reads.of_value(&argv))
}

/// Answers `token` now, and recycles the reply's buffer.
fn reply_now<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    to: CellId,
    token: FabricToken,
    reply: OwnedReply,
) {
    shared.fabric.borrow_mut().reply(to, token, &wire_reply(reply.bytes(), reply.outcome()));
    shared.recycle_reply_buf(reply.into_bytes());
}

/// A task of the `blob-lane` class (ADR-0255 D3): it runs the lane that has
/// waited longest, then the next, and ends when none waits. A lane's commands
/// run in order, each to its reply; what one waits for holds that lane alone.
pub(super) async fn lane_task<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: Rc<Shared<O, F>>,
) {
    loop {
        let Some(lane) = shared.ns_applies.borrow_mut().next_lane() else { return };
        loop {
            let next = shared.ns_applies.borrow_mut().lane_command(lane, &shared.node);
            let Some((from, taken)) = next else {
                debug_assert!(false, "an open lane has a command to run");
                return;
            };
            let extents = shared.node.blob_extents_made.get();
            let mut suspended = false;
            {
                let apply = apply_parked(&shared, from, &taken.item, MayWait::own_task());
                let mut apply = core::pin::pin!(apply);
                let Ok(()) = core::future::poll_fn(|cx| {
                    let polled = apply.as_mut().poll(cx);
                    suspended |= polled.is_pending();
                    polled
                })
                .await;
            }
            // It waited for the device if it suspended, or, in its one poll,
            // which no other task shares, made an extent by calls.
            let waited = suspended || shared.node.blob_extents_made.get() != extents;
            answered(&shared, from, taken);
            let step = shared.ns_applies.borrow_mut().lane_answered(lane, &shared.node, waited);
            match step {
                LaneStep::Next => {}
                LaneStep::Over => break,
            }
        }
    }
}

/// One parked apply of `from`'s, on its pump or in its connection's lane: the
/// scattered `DBSIZE` leg, an ordinary apply, or a tiered one, whose verdict,
/// when it is an `always` write's, waits in the origin's gated deque (ADR-0177
/// D3). `Err` gives it back to the pump unanswered, with nothing done.
async fn apply_parked<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static, S: Seat>(
    shared: &Rc<Shared<O, F>>,
    from: CellId,
    item: &NsApply,
    seat: S,
) -> Result<(), S::Leave> {
    let argv = item.args.slices();
    // A scattered `DBSIZE` leg (the origin's `Counted` shape): this
    // cell's exact count as a typed integer — the tiered drain runs
    // here, on the pump, exactly as a local `DBSIZE` would — or the
    // drain's error reply, tagged from its outcome (ADR-0190 D3), for
    // the origin to relay.
    if argv.len() == 1 && argv[0].eq_ignore_ascii_case(b"DBSIZE") {
        let origin_cell = ExecOrigin::Fabric(from);
        match ns_dbsize_local(shared, origin_cell, item.ns, item.proto).await {
            Ok(n) => {
                shared.fabric.borrow_mut().reply(from, item.token, &Outcome::Int(n));
            }
            Err(reply) => {
                shared.fabric.borrow_mut().reply(
                    from,
                    item.token,
                    &wire_reply(reply.bytes(), reply.outcome()),
                );
                shared.recycle_reply_buf(reply.into_bytes());
            }
        }
        return Ok(());
    }
    // Flat durable applies ride the same FIFO under staging pressure
    // (M4.5-S27, ADR-0083 D1); a namespace is tiered for its life, so
    // what its id answers here it answered at the queue. A keyspace-level command on a tiered
    // namespace takes the ordinary path here exactly as it does on
    // the connection's cell (`keyspace_level` — ADR-0108).
    let read = NsApplyRead::of(shared, item.ns, &argv);
    let tiered = TieredNs::of(&shared.store.borrow(), item.ns);
    let ns = match tiered {
        Some(ns) if !read.meta().is_some_and(|meta| keyspace_level(meta, &argv)) => ns,
        _ => {
            apply_flat_one(shared, from, item, &argv, read, seat.pump()).await;
            return Ok(());
        }
    };
    let applied = match tiered_meta(shared, read, &argv, item.proto) {
        Ok(meta) => {
            let origin = ExecOrigin::Fabric(from);
            let gate = ApplyGate::on_watermark(read);
            // Canary: the verdict's slot opens before the apply's cold reads.
            #[cfg(inf_canary_gated_slot_before_read)]
            let _open = read.gates().then(|| shared.gated.open_slot());
            tiered::dispatch_tiered(shared, origin, ns, meta, &argv, item.proto, gate, seat).await?
        }
        Err(reply) => tiered::TieredReply::Done(reply),
    };
    match applied {
        tiered::TieredReply::Done(reply) => reply_now(shared, from, item.token, reply),
        // M4.5-S29: the durability wait leaves the pump. Holding the
        // FIFO across it serialized each origin to one `always` write
        // per fsync window — the flat-scaling defect. Staging already
        // happened (in FIFO order, no await since), so apply order is
        // intact; the `gated` task ships the reply once the watermark
        // covers `seq`, and the origin matches it by token —
        // per-connection reply order is the origin's pending-FIFO's job,
        // not this queue's.
        tiered::TieredReply::Gated { reply, seq, gate: Watermark } => {
            shared
                .durable
                .borrow_mut()
                .as_mut()
                .expect("tiered implies the durable plane")
                .note_gated_ack();
            shared.gated.settle(from, GatedVerdict::new(shared, item.token, seq, reply));
        }
    }
    Ok(())
}

/// One fabric-origin flat-namespace apply on the pump (M4.5-S27,
/// ADR-0083 D1), or in a lane, whose wait is said of no `pump`: admission
/// parks on `drained` — pacing, the same shape
/// the local pump has always had — and on admission success execution
/// and staging run with no await between, so apply order is the pump's
/// FIFO. A gated `always` verdict goes to the `gated` task, exactly like
/// the tiered arm (ADR-0082: never awaited in FIFO custody). `execute_ns_owned` counts the gated
/// ack itself.
async fn apply_flat_one<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    from: CellId,
    item: &NsApply,
    argv: &[&[u8]],
    read: NsApplyRead,
    pump: Option<OnPump>,
) {
    let (ns, proto, token, program) = (item.ns, item.proto, item.token, item.program);
    // Canary: a wait in a lane is said of its origin's pump.
    #[cfg(inf_canary_lane_speaks_for_pump)]
    let pump = pump.or(Some(OnPump::serving(from)));
    loop {
        let gate = ApplyGate::on_watermark(read);
        let mut reply = OpenReply::new(shared.take_reply_buf());
        let applied = shared.execute_ns_owned(
            from,
            argv,
            None,
            read,
            gate,
            proto,
            ns,
            program,
            reply.reply(),
        );
        let reply = reply.finish();
        match applied {
            NsApplyOutcome::Park => {
                shared.recycle_reply_buf(reply.into_bytes());
                shared
                    .durable
                    .borrow_mut()
                    .as_mut()
                    .expect("durable admission parked")
                    .note_parked();
                // `read` crosses this wait and serves the retry: a
                // namespace's id is never reused (ADR-0015 D2) and its class
                // is fixed at its creation, so on resume the reading is
                // still this namespace's, never a successor's under its id.
                staging_room(shared, pump).await;
            }
            NsApplyOutcome::Reply => {
                let outcome = wire_reply(reply.bytes(), reply.outcome());
                shared.fabric.borrow_mut().reply(from, token, &outcome);
                shared.recycle_reply_buf(reply.into_bytes());
                return;
            }
            NsApplyOutcome::Gated(seq) => {
                shared.gated.settle(from, GatedVerdict::new(shared, token, seq, reply));
                return;
            }
        }
    }
}

/// The cell's `gated` task (ADR-0177 D3): it publishes every verdict this
/// cell's fsync watermark covers, front by front in each origin's `seq`
/// order and the origins in rotation, at most `GATED_REPLIES_PER_POLL` a
/// poll, then yields; with verdicts above the watermark it awaits the
/// smallest of them (one settled meanwhile from a lane may have a smaller
/// `seq`: it leaves with the one awaited, later than it could, never
/// earlier); with none it parks, and FABRIC-IN wakes it when a
/// verdict waits. Made at plane start, it never ends (ADR-0177 D2).
/// ADR-0015 D6: the client-visible ack never precedes this cell's fsync.
/// One task holds one watermark wait, never one a verdict.
pub(super) async fn gated_pump<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: Rc<Shared<O, F>>,
) {
    loop {
        let watermark =
            shared.durable.borrow().as_ref().map(|durable| durable.ack_gate.watermark());
        // A verdict is gated only by a durable plane; without one nothing
        // waits, as the deques read.
        let Some(watermark) = watermark else {
            debug_assert!(!shared.gated.waits(), "a gated verdict implies a durable plane");
            shared.gated_pump_parked.set(true);
            park().await;
            continue;
        };
        let (published, pending) = {
            let mut fabric = shared.fabric.borrow_mut();
            shared.gated.take_covered(watermark, GATED_REPLIES_PER_POLL, |to, verdict| {
                fabric.reply(to, verdict.token, &wire_reply(&verdict.reply, verdict.outcome));
            })
        };
        if published == GATED_REPLIES_PER_POLL {
            YieldOnce::default().await;
            continue;
        }
        let Some(seq) = pending else {
            shared.gated_pump_parked.set(true);
            park().await;
            continue;
        };
        let wait = shared.durable.borrow().as_ref().map(|durable| durable.ack_gate.wait_for(seq));
        if let Some(wait) = wait {
            wait.await;
        }
    }
}

/// Yields once: the task wakes itself and returns `Pending`, so the
/// executor polls it again behind every task already queued.
#[derive(Default)]
pub(super) struct YieldOnce {
    yielded: bool,
}

impl Future for YieldOnce {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.yielded {
            return Poll::Ready(());
        }
        self.yielded = true;
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

/// One fabric-origin tiered apply's validation before the tiered arm runs
/// it, in the pump's own future (no second frame holds the gate): its
/// registry row, from the apply's one reading, and its arity, else the
/// error reply. An `always` write's gated verdict goes to the caller, which
/// queues it for the deferred-reply future (§8.2: the client-visible ack
/// never precedes the owner's fsync), never awaiting it in FIFO custody.
fn tiered_meta<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    read: NsApplyRead,
    argv: &[&[u8]],
    proto: Protocol,
) -> Result<&'static inf_wire::CommandMeta, OwnedReply> {
    let Some(meta) = read.meta() else {
        return Err(error_reply(shared, proto, "ERR unknown command"));
    };
    if !arity_ok(meta, argv.len()) {
        return Err(error_reply(shared, proto, "ERR wrong number of arguments"));
    }
    Ok(meta)
}

/// One shadow reconciliation read (M4.5-S37, ADR-0093 D4): the ticket's
/// cold record through `ColdReads` (`Maintain`, or `Foreground` when
/// the pinned suffix asks), then — inside one borrow, after the
/// suspension — the store re-validates the ticket and applies the
/// verdict. A failed read leaves the ticket for the next round. No
/// borrow is held across the await (§3.3).
pub(super) async fn shadow_pump<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: Rc<Shared<O, F>>,
    ns: NsId,
    read: inf_store::ShadowRead,
) {
    let class = if read.foreground {
        inf_runtime::ReadClass::Foreground
    } else {
        inf_runtime::ReadClass::Maintain
    };
    // The reconciler's own device error (ADR-0093 D4.3), distinct from
    // `shadow_twin_read_fail` so a harness can hold every ticket open
    // while `DBSIZE` and `DEL` still read (F-L07-01's rebuilt shape).
    let image = if inf_foundation::fault::fire(crate::fault::SHADOW_RECONCILE_READ_FAIL) {
        Err("injected reconciler read failure (fault point shadow_reconcile_read_fail)")
    } else {
        tiered::read_cold_record(&shared, ns, read.ticket.cold, class).await
    };
    let mut ks = shared.store.borrow_mut();
    // A dropped namespace took its tickets with it.
    let Some(table) = ks.tiered_store_mut(ns) else { return };
    let ticket = read.ticket;
    match image {
        Ok(image) => {
            let _ = table.resolve_shadow(ticket.hash, ticket.cold, &image);
        }
        Err(_) => table.shadow_read_failed(ticket.cold),
    }
}

/// Enqueues one compaction-chain read; either refusal ends the chain, its
/// cursor persisted for the next MAINTAIN. A full queue is backpressure,
/// counted in INFO's `cold_queue_full`. An unrepresentable read cannot come
/// from the chain's 48-bit `LogicalAddr` (ADR-0167 D2); its `debug_assert!`
/// fires only where debug assertions are compiled in. A release build, the
/// release-built DST campaigns included, ends the chain with no trace: no
/// counter moves and no violation is raised (ADR-0167 D3).
fn chain_enqueue(
    cold: &inf_runtime::ColdReads,
    fd: inf_runtime::RawFd,
    key: inf_runtime::PinKey,
    offset: u64,
    len: usize,
    now_us: u64,
) -> Result<inf_runtime::ColdWait, inf_runtime::ColdRefused> {
    let asked = cold.enqueue(fd, key, offset, len, inf_runtime::ReadClass::Maintain, now_us);
    if let Err(inf_runtime::ColdRefused::Unrepresentable(read)) = &asked {
        debug_assert!(false, "compaction planned an unaddressable read at {offset}: {read:?}");
    }
    asked
}

/// The chunk of `read`'s scan at `cursor` came back bad. The measure gives a
/// file up after a few (ADR-0058 A1.4); compaction asks again at its next turn.
fn chunk_came_back_bad<O: PlaneObserver, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    read: &crate::tier_cell::CompactRead,
    cursor: u64,
) {
    let mut ks = shared.store.borrow_mut();
    if read.scan == TierScan::Measure
        && let Some(table) = ks.tiered_store_mut(read.ns)
        && let Some(addr) = inf_store::LogicalAddr::from_raw(cursor)
    {
        table.measure_read_bad(read.file_id, addr);
    }
}

/// One compaction read chain (M4-S26 driving ADR-0059 D2): chunked cold
/// reads of the candidate through `ColdReads` (`ReadClass::Maintain`),
/// each chunk fed at the exact scan cursor to `TieredTable::compaction_apply`,
/// or to `measure_apply` where the turn is the measure's (ADR-0058 A1.4).
/// The chain ends on slice exhaustion, a tail stall, scan
/// completion, a stale chunk (a checkpoint retired its file during the
/// read), a checkpoint's walk begun meanwhile (nothing unlogged moves under
/// one, ADR-0260 D8), or a read refusal/error — the cursor persists and the next
/// MAINTAIN resumes it. No borrow is held across an await (§3.3).
pub(super) async fn compact_pump<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: Rc<Shared<O, F>>,
    read: crate::tier_cell::CompactRead,
) {
    let mut cursor = read.addr.to_raw();
    let mut budget = read.len;
    // Oversized-record assembly target (0 = one pool window).
    let mut need: usize = 0;
    'chain: while budget > 0 {
        let mut chunk: Vec<u8> = Vec::new();
        loop {
            let (wait, frames, skip) = {
                let tier = shared.tier.borrow();
                let Some(t) = tier.as_ref().and_then(|t| t.ns(read.ns)) else { break 'chain };
                let Some(cold) = tier.as_ref().and_then(|t| t.cold.clone()) else { break 'chain };
                let at = cursor + chunk.len() as u64;
                let want = if need > 0 { need - chunk.len() } else { 1 };
                let Some(addr) = inf_store::LogicalAddr::from_raw(at) else { break 'chain };
                // A retired-file miss re-resolves next round, never errors.
                let Some((fd, key, offset, frames, skip)) = t.plan_cold_read(addr, want) else {
                    break 'chain;
                };
                let len = frames as usize * inf_log::TIER_FRAME_BYTES;
                // Same-clock stamp as `on_completion` (the
                // `cold_read_p99_us` pair).
                let now_us = shared.now.get().as_micros();
                let Ok(wait) = chain_enqueue(&cold, fd, key, offset, len, now_us) else {
                    // The planted canary has a full queue for a bad read.
                    if cfg!(inf_canary_measure_counts_refused) {
                        chunk_came_back_bad(&shared, &read, cursor);
                    }
                    break 'chain;
                };
                (wait, frames, skip)
            };
            let done = wait.await;
            if done.outcome().is_err() {
                chunk_came_back_bad(&shared, &read, cursor);
                break 'chain; // typed read failure: cursor persists, retried
            }
            let extracted = done.bytes(|window| {
                let window_data = frames as usize * inf_log::TIER_FRAME_DATA - skip;
                let take = if need > 0 { window_data.min(need - chunk.len()) } else { window_data };
                let mut piece = Vec::new();
                inf_log::tier_extract(window, skip, take, &mut piece).ok().map(|()| piece)
            });
            drop(done);
            match extracted {
                Some(piece) => chunk.extend_from_slice(&piece),
                // Frame CRC failure: the chain ends here. A foreground read
                // surfaces it typed when the failure is in the record's first
                // window; in a later window it retries without a bound.
                None => {
                    chunk_came_back_bad(&shared, &read, cursor);
                    break 'chain;
                }
            }
            if need == 0 || chunk.len() >= need {
                break;
            }
        }
        let applied = {
            let mut ks = shared.store.borrow_mut();
            let Some(table) = ks.tiered_store_mut(read.ns) else { break 'chain };
            let Some(addr) = inf_store::LogicalAddr::from_raw(cursor) else { break 'chain };
            match read.scan {
                TierScan::Copy => table.compaction_apply(read.file_id, addr, &chunk),
                TierScan::Measure => table.measure_apply(read.file_id, addr, &chunk),
            }
        };
        if applied.consumed > 0 {
            cursor += applied.consumed;
            budget = budget.saturating_sub(applied.consumed);
            need = 0;
        }
        if applied.ends_chain() {
            break 'chain;
        }
        if applied.need > 0 {
            // A record length from an on-disk header: a typed stop, not
            // an assert (the decoder-bounds rule; the cursor persists).
            let Ok(n) = usize::try_from(applied.need) else {
                debug_assert!(false, "record length {} exceeds usize", applied.need);
                break 'chain;
            };
            need = n;
            continue;
        }
        if applied.consumed == 0 {
            debug_assert!(false, "compaction_apply made no progress without a verdict");
            break 'chain;
        }
    }
    // The chain's end resolves its owner by position and id, Live or
    // Draining, so a dropped namespace's drain sees its chain back.
    if let Some(tier) = shared.tier.borrow_mut().as_mut() {
        tier.chain_back(read.pos, read.ns);
    }
}
