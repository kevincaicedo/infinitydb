//! Maintenance pumps: namespace apply (flat and tiered), the `gated` task
//! that publishes `always` verdicts (ADR-0177 D3), the shadow-slot settle
//! pump (ADR-0093), and the compaction pump — each a resumable future that
//! yields between bounded slices (L6).

use core::future::Future;
use core::pin::Pin;
use core::task::{Context, Poll};

use super::*;
use crate::limits::GATED_REPLIES_PER_POLL;

/// One origin cell's namespace-apply pump (M4-S26; generalized by
/// M4.5-S27): applies arrive in fabric FIFO order and execute strictly
/// in that order — a suspended cold read (tiered) or a staging park
/// (flat under pressure, ADR-0083 D1) holds the queue behind it, which
/// is exactly what preserves the origin's per-connection command
/// ordering. Made at plane start and never ending (ADR-0177 D2): it parks
/// when its queue drains (the flag and the emptiness check share one
/// borrow, so an enqueue after it always finds the flag and wakes it).
pub(super) async fn ns_apply_pump<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: Rc<Shared<O, F>>,
    origin: u16,
) {
    let from = CellId(origin);
    loop {
        let next = {
            let mut queues = shared.ns_applies.borrow_mut();
            let item = queues.pop_front(from, &shared.node);
            if item.is_none() {
                shared.ns_pump_parked.borrow_mut()[usize::from(origin)] = true;
            }
            item
        };
        let Some(item) = next else {
            park().await;
            continue;
        };
        apply_parked(&shared, from, &item).await;
        shared.recycle_cmd_buf(item.args.into_buf());
    }
}

/// One parked apply of `from`'s, on its pump: the scattered `DBSIZE` leg,
/// an ordinary apply, or a tiered one, whose verdict, when it is an
/// `always` write's, waits in the origin's gated deque (ADR-0177 D3).
async fn apply_parked<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    from: CellId,
    item: &NsApply,
) {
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
        return;
    }
    // Flat durable applies ride the same FIFO under staging pressure
    // (M4.5-S27, ADR-0083 D1); the tier is re-resolved here because
    // the owner stays authoritative and DDL can retier a namespace
    // while an apply is queued. A keyspace-level command on a tiered
    // namespace takes the ordinary path here exactly as it does on
    // the connection's cell (`keyspace_level` — ADR-0108).
    let read = NsApplyRead::of(shared, item.ns, &argv);
    let ordinary = !shared.store.borrow().is_tiered(item.ns)
        || read.meta().is_some_and(|meta| keyspace_level(meta, &argv));
    if ordinary {
        apply_flat_one(shared, from, item, &argv, read).await;
        return;
    }
    // The verdict's slot before the tiered apply's first effect, its ticket
    // held across the cold reads (ADR-0177 D6).
    let gate = match shared.gate_open(from, read) {
        Ok(gate) => gate,
        Err(ParkedFull) => return refuse_parked(shared, from, item.token),
    };
    let applied = match tiered_meta(shared, read, &argv, item.proto) {
        Ok(meta) => {
            let origin = ExecOrigin::Fabric(from);
            tiered::dispatch_tiered(shared, origin, item.ns, meta, &argv, item.proto, gate).await
        }
        Err(reply) => {
            drop(gate);
            tiered::TieredReply::Done(reply)
        }
    };
    match applied {
        tiered::TieredReply::Done(reply) => {
            shared.fabric.borrow_mut().reply(
                from,
                item.token,
                &wire_reply(reply.bytes(), reply.outcome()),
            );
            shared.recycle_reply_buf(reply.into_bytes());
        }
        // M4.5-S29: the durability wait leaves the pump. Holding the
        // FIFO across it serialized each origin to one `always` write
        // per fsync window — the flat-scaling defect. Staging already
        // happened (in FIFO order, no await since), so apply order is
        // intact; the `gated` task ships the reply once the watermark
        // covers `seq`, and the origin matches it by token —
        // per-connection reply order is the origin's pending-FIFO's job,
        // not this queue's.
        tiered::TieredReply::Gated { reply, seq, gate: ticket } => {
            shared
                .durable
                .borrow_mut()
                .as_mut()
                .expect("tiered implies the durable plane")
                .note_gated_ack();
            let verdict = GatedVerdict::new(shared, item.token, seq, reply);
            ticket.fill(verdict);
        }
    }
}

/// An op whose verdict a full gated deque refused before any effect:
/// answered `Refused`, the cross-cell error its client reads (derived
/// never, ADR-0177 D6).
fn refuse_parked<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    from: CellId,
    token: FabricToken,
) {
    shared.fabric.borrow_mut().reply(from, token, &staged_outcome(&[], &StagedReply::Refused));
}

/// One fabric-origin flat-namespace apply on the pump (M4.5-S27,
/// ADR-0083 D1): admission parks on `drained` — pacing, the same shape
/// the local pump has always had — and on admission success execution
/// and staging run with no await between, so apply order is the pump's
/// FIFO. A gated `always` verdict fills the placeholder it took before
/// that effect, for the `gated` task, exactly like the tiered arm
/// (ADR-0082: never awaited in FIFO custody); a parked attempt gives its
/// placeholder back before it waits. `execute_ns_owned` counts the gated
/// ack itself.
async fn apply_flat_one<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    from: CellId,
    item: &NsApply,
    argv: &[&[u8]],
    read: NsApplyRead,
) {
    let (ns, proto, token, program) = (item.ns, item.proto, item.token, item.program);
    loop {
        let gate = match shared.gate_open(from, read) {
            Ok(gate) => gate,
            Err(ParkedFull) => return refuse_parked(shared, from, token),
        };
        let mut reply = OpenReply::new(shared.take_reply_buf());
        let applied =
            shared.execute_ns_owned(from, argv, read, gate, proto, ns, program, reply.reply());
        let reply = reply.finish();
        match applied {
            NsApplyOutcome::Park => {
                shared.recycle_reply_buf(reply.into_bytes());
                let wait = {
                    let mut durable = shared.durable.borrow_mut();
                    let cell = durable.as_mut().expect("durable admission parked");
                    cell.note_parked();
                    cell.drained.wait(())
                };
                // `read` crosses this wait and serves the retry: a
                // namespace's id is never reused (ADR-0015 D2) and its class
                // is fixed at its creation, so on resume the reading is
                // still this namespace's, never a successor's under its id.
                wait.await;
            }
            NsApplyOutcome::Reply => {
                let outcome = wire_reply(reply.bytes(), reply.outcome());
                shared.fabric.borrow_mut().reply(from, token, &outcome);
                shared.recycle_reply_buf(reply.into_bytes());
                return;
            }
            NsApplyOutcome::Gated(seq, ticket) => {
                let verdict = GatedVerdict::new(shared, token, seq, reply);
                ticket.fill(verdict);
                return;
            }
        }
    }
}

/// The cell's `gated` task (ADR-0177 D3): it publishes every verdict this
/// cell's fsync watermark covers, front by front in each origin's `seq`
/// order and the origins in rotation, at most `GATED_REPLIES_PER_POLL` a
/// poll, then yields; with verdicts above the watermark it awaits the
/// smallest of them (a later fill only adds a larger `seq`, its effect
/// having run after); with none it parks, and FABRIC-IN wakes it when a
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

/// One compaction read chain (M4-S26 driving ADR-0059 D2): chunked cold
/// reads of the candidate through `ColdReads` (`ReadClass::Maintain`),
/// each chunk fed to `TieredTable::compaction_apply` at the exact scan
/// cursor. The chain ends on slice exhaustion, a tail stall, scan
/// completion, a pinned walk (relocating mid-walk is the D9-1 duplicate
/// hazard), or a read refusal/error — the cursor persists and the next
/// MAINTAIN resumes it — or on a stale chunk, whose file a checkpoint
/// retired during the read. No borrow is held across an await (§3.3).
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
                    break 'chain;
                };
                (wait, frames, skip)
            };
            let done = wait.await;
            if done.outcome().is_err() {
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
                None => break 'chain,
            }
            if need == 0 || chunk.len() >= need {
                break;
            }
        }
        let applied = {
            let mut ks = shared.store.borrow_mut();
            let Some(table) = ks.tiered_store_mut(read.ns) else { break 'chain };
            // A walk pinned itself between chunks: relocating now would
            // let one walk emit a ref and an image for the same key
            // (ADR-0059 D9-1) — pause; the cursor resumes post-walk.
            if table.space().walk_watermark().is_some() {
                break 'chain;
            }
            let Some(addr) = inf_store::LogicalAddr::from_raw(cursor) else { break 'chain };
            table.compaction_apply(read.file_id, addr, &chunk)
        };
        if applied.consumed > 0 {
            cursor += applied.consumed;
            budget = budget.saturating_sub(applied.consumed);
            need = 0;
        }
        if applied.file_scanned || applied.stalled || applied.stale {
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
