//! Namespace DDL and checkpoint programs: `INF.NS CREATE/DROP/SET`, the
//! catalog fan to every cell (`CREATE` and `DROP` persist before they
//! fan, and every cell applies one only after the writer's answer,
//! ADR-0103 and ADR-0189 D5; `SET` fans first, ADR-0015 D3),
//! rollback, and the apply-send path with its credit wait. Each DDL reads
//! the catalog writer's answer through its own token and owes the writer
//! a notice once its fan is done (ADR-0189 D2, D5).

use inf_store::ddl::{
    Answer, CreatePersisted, DdlRefusal, DropPersisted, Receipt, Requested, TieredHeld,
    TombstoneHeld,
};
use inf_wire::{Domain, Refusal};

#[cfg(feature = "doc")]
use super::json_gather::{GatherTarget, json_gather};
#[cfg(test)]
use super::pair::Line;
use super::pair_wait::PairWait;
use super::route::Destination;
use super::scatter::send_to_owner;
use super::stream_consumer::HeldEntry;
use super::*;
use crate::control::{CkptCredit, CkptTarget, DdlNotice, DdlTicket};

/// Why a checkpoint producer could not reserve its units.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum CkptRefusal {
    /// No control plane is wired: a node without a data dir.
    NoPlane,
    /// This cell's quota cannot cover the reservation (ADR-0159 D1): every
    /// checkpoint producer answers `IdentityExhausted(Checkpoint)`
    /// (ADR-0159 A1.2, ADR-0163 D5.3) before any effect.
    Exhausted,
}

impl CkptRefusal {
    fn reply<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        self,
        shared: &Rc<Shared<O, F>>,
        proto: Protocol,
    ) -> OwnedReply {
        match self {
            CkptRefusal::NoPlane => error_reply(shared, proto, CKPT_NO_PLANE),
            CkptRefusal::Exhausted => {
                error_reply(shared, proto, Refusal::IdentityExhausted(Domain::Checkpoint).render())
            }
        }
    }
}

const CKPT_NO_PLANE: &str = "ERR checkpointing requires a durable node (no data dir)";

/// Reserves `K` checkpoint units from this cell's quota — every unit the
/// program will issue, before its first effect (ADR-0159 D1, A1.2).
fn reserve_ckpt<const K: usize, O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
) -> Result<[CkptCredit; K], CkptRefusal> {
    let mut quota = shared.ckpt_quota.borrow_mut();
    let Some(quota) = quota.as_mut() else { return Err(CkptRefusal::NoPlane) };
    quota.reserve::<K>().map_err(|inf_foundation::issue::IssueExhausted| CkptRefusal::Exhausted)
}

/// A namespace DDL's post-fan duty (ADR-0189 D6, ADR-0159 D2). One value
/// decides both whether the drop carries a tombstone and the credit that
/// stamps it, so a durable drop without its stamp cannot be represented.
enum NsCleanup {
    /// Not durable: no tombstone, no checkpoint request.
    NoTombstone,
    /// Durable: the drop carries a tombstone, stamped after the fan with
    /// this credit, reserved before the DDL's first effect.
    Tombstone(CkptCredit),
}

impl NsCleanup {
    fn has_tombstone(&self) -> bool {
        match self {
            NsCleanup::NoTombstone => false,
            NsCleanup::Tombstone(_) => true,
        }
    }

    /// Every cell applied the drop: the checkpoint requested now
    /// publishes MANIFESTs without the namespace and retires its
    /// tombstone; its epoch rides the drop's notice. `None` with no
    /// tombstone.
    fn stamp_epoch(self) -> Option<u64> {
        match self {
            NsCleanup::NoTombstone => None,
            NsCleanup::Tombstone(credit) => Some(credit.issue(CkptTarget::All).get()),
        }
    }
}

/// Reserves a namespace DDL's checkpoint units before its first effect
/// (ADR-0159 D2): a durable namespace's two, the tombstone-pacing request
/// and the cleanup; none for any other mode. A refusal changes nothing.
/// A namespace's mode is fixed at its CREATE, and the DDL ticket holds its
/// name, so the mode read here is the one the program applies.
fn reserve_ns_units<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    mode: NsMode,
) -> Result<(Option<CkptCredit>, NsCleanup), CkptRefusal> {
    match mode {
        NsMode::Durable => {
            let [pacing, cleanup] = reserve_ckpt::<2, O, F>(shared)?;
            Ok((Some(pacing), NsCleanup::Tombstone(cleanup)))
        }
        NsMode::Memory | NsMode::Topic => Ok((None, NsCleanup::NoTombstone)),
    }
}

/// A CREATE's admission, before any effect: a durable namespace needs this
/// node's durable storage and reserves its two units, the pacing unit the
/// tombstone cap may spend (ADR-0189 D6) and the rollback's cleanup
/// (ADR-0159 D2).
fn admit_ns_create<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    proto: Protocol,
    mode: NsMode,
) -> Result<(Option<Admission>, NsCleanup), OwnedReply> {
    if mode == NsMode::Durable && shared.durable.borrow().is_none() {
        let refusal = "ERR this node has no durable storage (start infinityd with a data dir)";
        return Err(error_reply(shared, proto, refusal));
    }
    match reserve_ns_units(shared, mode) {
        Ok((pacing, cleanup)) => Ok((pacing.map(Admission::First), cleanup)),
        Err(refusal) => Err(refusal.reply(shared, proto)),
    }
}

/// A durable DDL's tombstone admission (ADR-0189 D6, N14): `First` holds
/// the pacing unit reserved before any effect, and the pacing transition
/// exists only from it, on the writer's `Paceable` verdict; once spent it
/// is `Paced`, and a second `Paceable` is answered as `Busy`.
enum Admission {
    First(CkptCredit),
    Paced,
}

impl Admission {
    /// The pace on a `Paceable` refusal: in `First`, issue the pacing unit
    /// as one all-cell checkpoint and wait until every cell published it,
    /// as `INF.CKPT WAIT` waits, so every paceable tombstone is ready when
    /// the program asks again; `false` once already paced (counted, never
    /// reached: one pace suffices, ADR-0189 D6).
    async fn pace<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        admission: &mut Option<Admission>,
        shared: &Rc<Shared<O, F>>,
        control: &ControlHandle,
    ) -> bool {
        let unit = match admission.take() {
            Some(Admission::First(unit)) => unit,
            Some(Admission::Paced) => {
                control.note_ddl_repaced();
                *admission = Some(Admission::Paced);
                return false;
            }
            // A memory DDL holds no pacing unit, and the writer answers it
            // `Paceable` never: no pace, and no repace counted.
            None => {
                debug_assert!(false, "a DDL with no tombstone admission paced");
                return false;
            }
        };
        *admission = Some(Admission::Paced);
        control.note_ddl_paced();
        let epoch = unit.issue(CkptTarget::All);
        while shared.ckpt_sweep.borrow().observed().min_published < epoch.get() {
            shared.ckpt_waiters.wait(0).await;
        }
        true
    }

    /// The planted canary's pace before the first request, on the gauge
    /// word's counts (the shape the writer's verdict replaces): a pace the
    /// writer's own fold may not need.
    async fn pace_on_gauges<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        admission: &mut Option<Admission>,
        shared: &Rc<Shared<O, F>>,
        control: &ControlHandle,
    ) {
        // The canary's test first: a plain build never reads the gauge word,
        // since the cap is the writer's verdict and the word has no decision
        // reader (ADR-0189 D6, D11).
        if !cfg!(inf_canary_ns_cap_from_gauges) || admission.is_none() {
            return;
        }
        let gauges = control.tombstone_gauges();
        let after_ready = usize::from(gauges.live - gauges.ready.min(gauges.live));
        if after_ready >= crate::control::DROPPED_NS_MAX {
            Admission::pace(admission, shared, control).await;
        }
    }
}

/// One command on this cell's namespace `ns`, executed into a pool reply
/// that carries its outcome (ADR-0190 D2); the flag is `QUIT`'s close. `first`
/// is the pair [`Shared::durable_first`] made, if any.
fn execute_ns_local<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    origin: ExecOrigin,
    (argv, first): (&[&[u8]], Option<HashedKey<'_>>),
    proto: Protocol,
    id: u64,
    db: u16,
    ns: NsId,
) -> (OwnedReply, bool) {
    let mut reply = OpenReply::new(shared.take_reply_buf());
    let close = shared.execute_owned_into(
        origin,
        argv,
        first,
        proto,
        id,
        db,
        Some(ns),
        false,
        reply.reply(),
    );
    (reply.finish(), close)
}

/// One named-namespace command on the pump.
#[allow(clippy::too_many_arguments)] // the pump dispatch context
#[allow(clippy::wildcard_enum_match_arm, reason = "ADR-0143: column ns_program")]
pub(super) async fn dispatch_ns<'u, O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &'u Rc<Shared<O, F>>,
    units: &'u GateUnits,
    key: ConnKey,
    origin: ExecOrigin,
    meta: &'static inf_wire::CommandMeta,
    argv: &[&[u8]],
    proto: Protocol,
    id: u64,
    db: u16,
    ns: NsId,
    pending: &mut Window<'u>,
) -> Dispatched {
    // The registry is authoritative: a dropped namespace answers a typed
    // error before any routing.
    let (class, tiered) = {
        let ks = shared.store.borrow();
        let Some(spec) = ks.ns_get_by_id(ns) else {
            pending.push_back(PendingReply::Done(error_reply(
                shared,
                proto,
                "ERR the selected namespace was dropped (INF.NS USE again)",
            )));
            return Dispatched::Done;
        };
        (spec.log_class(), TieredNs::of(&ks, ns))
    };
    // In a namespace of extents a command that sends to more than one cell
    // goes once nothing of its connection is un-replied elsewhere (ADR-0255
    // D3): each of its ops is then its connection's first at that owner,
    // whatever fills the pairs between them.
    let behind_own = || tiered.is_some() && pending.unreplied(&shared.fabric.borrow());
    let keys = extract_keys_slices(meta, argv);
    if !keys.is_empty() && !shared.route_local_only {
        let Some(routed) = route::one_owner(shared.router, &keys) else {
            // A `JSON.MGET` over two owners is the gather, as in a numbered
            // database (ADR-0173 D4).
            #[cfg(feature = "doc")]
            if meta.id == CommandId::JsonMget {
                if behind_own() {
                    return Dispatched::Held;
                }
                let target = GatherTarget { origin, proto, id, db, scope: ScatterScope::Ns(ns) };
                let caller = (&mut *pending, key);
                let answered = json_gather(shared, units, caller, target, meta, argv).await;
                return pending.join(answered);
            }
            // Every other multi-key command that spans cells is refused in
            // a named namespace (ADR-0015 deviations).
            pending.push_back(PendingReply::Done(error_reply(
                shared,
                proto,
                "ERR multi-key commands spanning cells are not supported in named namespaces",
            )));
            return Dispatched::Done;
        };
        let owner = routed.owner();
        if owner != shared.cell {
            // A `STREAMED` row takes its connection's stream entry before
            // its send, as in a numbered database (ADR-0229 D5).
            let scope = ScatterScope::Ns(ns);
            let streamed = meta.flags.contains(CmdFlags::STREAMED);
            let sent = loop {
                let paced = pace::to_owner(&shared.fabric, pending, owner, tiered, (meta, argv));
                let Some(pace) = paced else { return Dispatched::Held };
                let entry = streamed.then(|| HeldEntry::take(shared, key));
                let to = (routed.into(), pace);
                // Sent back at half taken, it is asked again, which is exact
                // there: one that was taken for a follower unasked, or whose
                // connection's op here was answered as it waited, has no reply
                // of this owner to wait for.
                match send_to_owner(shared, units, to, proto, db, scope, argv, entry).await {
                    Err(SendRefused::Follows) => {}
                    sent => break sent,
                }
            };
            pending.push_back(match sent {
                Ok(waiter) => PendingReply::Remote { waiter, proto },
                Err(refused) => PendingReply::Done(refused.into_reply(shared, proto)),
            });
            return Dispatched::Done;
        }
    }
    // `DBSIZE` on a namespace-bound connection is the node-wide count
    // (review of 2026-08-28, M4.5-S37 finding 2 — it answered this cell's
    // table alone while the compat matrix declared it `full`): the local
    // leg — the tiered drain (ADR-0093 A3) or the memory table's count —
    // plus every peer's typed contribution through `ApplyNs`, the
    // `Counted` shape the default database's scatter uses. A leg that
    // errors or cannot be sent makes the reply that error, never a
    // partial sum.
    if meta.id == CommandId::Dbsize && shared.cells > 1 && !shared.route_local_only {
        // The connection's own first: a fan takes its receivers after it.
        if behind_own() {
            return Dispatched::Held;
        }
        let peers = peer_cells(shared);
        let receivers = pending.fan(shared, key, peers.len());
        let acc = match ns_dbsize_local(shared, origin, ns, proto).await {
            Ok(n) => n,
            Err(reply) => {
                pending.push_back(PendingReply::Done(reply));
                return Dispatched::Done;
            }
        };
        let mut legs = CountedLegs::new(acc, proto, receivers);
        for cell in peers {
            let (leg, origin): ([&[u8]; 1], _) = ([b"DBSIZE"], ApplyOrigin::Client);
            let Ok(sent) = send_windowed(&mut legs, shared, async |_| {
                let to = (cell.into(), Pace::First);
                send_apply_ns(shared, units, to, origin, proto, ns, &leg).await
            })
            .await;
            match sent {
                Ok(waiter) => legs.push(waiter),
                Err(refused) => {
                    let reply = refused.into_reply(shared, proto);
                    legs.refuse(shared, reply);
                    break;
                }
            }
        }
        pending.push_back(PendingReply::Counted(legs));
        return Dispatched::Done;
    }
    // Node-wide iteration + the random probe (review of 2026-08-30, C1 /
    // F-L13-07): a namespace-bound connection reaches the same scatter
    // programs the default database uses, with `ApplyNs` legs — before
    // this arm they fell through to local execution and served one cell
    // of `cells` while reporting a complete answer (`SCAN` cursor 0,
    // `KEYS` with no marker). Single-cell nodes keep the local path
    // below — there the cell is the node.
    if matches!(meta.id, CommandId::Keys | CommandId::Scan | CommandId::Randomkey)
        && shared.cells > 1
        && !shared.route_local_only
    {
        if behind_own() {
            return Dispatched::Held;
        }
        let scope = ScatterScope::Ns(ns);
        let reply = match meta.id {
            CommandId::Keys => {
                let legs = match pending.gather(shared, key, u32::from(shared.cells)) {
                    Ok(legs) => legs,
                    Err(hold) => return Dispatched::NoRoom(hold),
                };
                program_keys(shared, units, origin, proto, id, db, scope, argv, legs).await
            }
            CommandId::Scan => {
                program_scan(shared, units, origin, proto, id, db, scope, argv).await
            }
            _ => program_randomkey(shared, units, origin, proto, id, db, scope, argv).await,
        };
        pending.push_back(PendingReply::Done(reply));
        return Dispatched::Done;
    }
    // Tiered namespaces execute through the async tiered arm (M4-S26):
    // suspension-capable resolution with its own admission + staging.
    // Keyspace-level commands (INFO, CONFIG, INF.NS, SELECT, pub/sub)
    // stay on the ordinary path — `execute` owns them regardless of the
    // selected namespace — and so does every command that addresses
    // nothing in the keyspace (`KeyspaceScope::None`: `PING`, `ECHO`,
    // `HELLO`, `QUIT`, `CLIENT`, `COMMAND`, `LOLWUT`, `DEBUG SLEEP`, …).
    // ADR-0108, review of 2026-08-30 (the batch-8 residual): the arm
    // below used to see them and answer its string-family refusal — a
    // hand-kept list is exactly the shape Theme 3 forbids, so the class
    // is read from the registry (`inf_wire::keyspace_scope`) and its
    // totality is asserted by a table-iterating test.
    let keyspace_level = keyspace_level(meta, argv);
    if let Some(ns) = tiered.filter(|_| !keyspace_level) {
        let gate = ApplyGate::on_watermark(NsApplyRead::new(meta, class));
        let seat = tiered::MayWait::own_task();
        let Ok(reply) =
            tiered::dispatch_tiered(shared, origin, ns, meta, argv, proto, gate, seat).await;
        match reply {
            tiered::TieredReply::Done(reply) => pending.push_back(PendingReply::Done(reply)),
            tiered::TieredReply::Gated { reply, seq, gate: Watermark } => {
                shared
                    .durable
                    .borrow_mut()
                    .as_mut()
                    .expect("tiered implies the durable plane")
                    .note_gated_ack();
                pending.push_back(PendingReply::Durable { seq, reply });
            }
        }
        return Dispatched::Done;
    }
    // Local path: durable admission parks on the drain waitlist instead of
    // erroring — with ADR-0083 the fabric path paces the same way, so the
    // typed verdict is shared and the two paths cannot drift (M4.5-S27).
    let is_write = meta.flags.contains(CmdFlags::WRITE);
    if class.is_some() && is_write {
        loop {
            match shared.durable_admission(ns, meta, argv) {
                DurableAdmission::Admit => break,
                DurableAdmission::Refuse(refusal) => {
                    pending.push_back(PendingReply::Done(error_reply(shared, proto, refusal)));
                    return Dispatched::Done;
                }
                DurableAdmission::Park => {
                    let wait = {
                        let mut durable = shared.durable.borrow_mut();
                        let cell = durable.as_mut().expect("durable admission ran");
                        cell.note_parked();
                        cell.drained.wait(())
                    };
                    wait.await;
                }
            }
        }
    }
    // Maintenance bracket, local pump named-ns row (ADR-0072 D3 /
    // ADR-0139 D3 row 2): pre-half after the admission loop, before
    // execute; commit-half after the staging window. A keyspace-level
    // command brackets itself, as `db_bracket` says.
    #[cfg(feature = "doc")]
    let bracket: Option<Option<inf_store::PathMutation>> =
        if is_write && !keyspace_level && !keys.is_empty() && shared.opens_ns_bracket(ns) {
            Some(shared.json_mutation_path(meta.id, argv))
        } else {
            None
        };
    #[cfg(feature = "doc")]
    let begun = match bracket.map(|path| shared.begin_local_ns_bracket(ns, &keys, path.as_ref())) {
        Some(Err(refusal)) => {
            pending.push_back(PendingReply::Done(error_reply(shared, proto, refusal.render())));
            return Dispatched::Done;
        }
        begun => begun.and_then(Result::ok),
    };
    let first = shared.durable_first(Some(meta), class.is_some(), argv);
    let (reply, close) = execute_ns_local(shared, origin, (argv, first), proto, id, db, ns);
    if close {
        close_after_reply(shared, key);
    }
    let staged = if is_write
        && stages(reply.outcome(), meta.id)
        && let Some(class) = class
    {
        shared.stage_durable_effects(ns, meta, argv, first, class)
    } else {
        None
    };
    #[cfg(feature = "doc")]
    if !cfg!(inf_measure_no_index_guard) {
        shared.end_bracket(ns, begun);
    }
    if let Some((seq, Watermark)) =
        ApplyGate::on_watermark(NsApplyRead::new(meta, class)).settle(staged)
    {
        shared.durable.borrow_mut().as_mut().expect("staged above").note_gated_ack();
        pending.push_back(PendingReply::Durable { seq, reply });
        return Dispatched::ran(shared.with_conn(key, |_| ()).is_some());
    }
    pending.push_back(PendingReply::Done(reply));
    Dispatched::Done
}

/// `INF.CKPT [CELL k] [WAIT]` + `BGSAVE`/`LASTSAVE` (M2-S20, ADR-0021
/// D6): a request issues one epoch from this cell's quota into the
/// board (cells run checkpoints in their own MAINTAIN slices — L1);
/// `WAIT` parks the pump until the target's **published** epoch covers
/// the request. Publication happens at the MANIFEST swap's dir-fsync
/// commit, so `WAIT` returns only after durability — a swap abort does
/// not publish; the retried swap does (fault-injection verified).
/// `LASTSAVE` = unix seconds of the newest publication this cell has
/// observed (ADR-0159 A1.4): the cell's `LastSave`, which INFO's
/// `rdb_last_save_time` reads too. It is 0 before the first (deviation
/// documented; Redis reports process-start time).
pub(super) async fn program_ckpt<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    proto: Protocol,
    id: CommandId,
    argv: &[&[u8]],
) -> OwnedReply {
    let control = shared.control.borrow().clone();
    let Some(control) = control else {
        return error_reply(shared, proto, CKPT_NO_PLANE);
    };
    if shared.durable.borrow().is_none() {
        return error_reply(shared, proto, CKPT_NO_PLANE);
    }
    if id == CommandId::Lastsave {
        return int_reply(shared, proto, shared.node.lastsave.unix_s() as i64);
    }
    let args = match parse_ckpt_args(shared.cells, id, argv) {
        Ok(args) => args,
        Err(message) => return error_reply(shared, proto, message),
    };
    // ADR-0159 D1: one unit, after parsing and the `CELL` check, before
    // any request — a refusal changes nothing.
    let credit = match reserve_ckpt::<1, O, F>(shared) {
        Ok([credit]) => credit,
        Err(refusal) => return refusal.reply(shared, proto),
    };
    let target = args.cell.map_or(CkptTarget::All, |k| CkptTarget::Cell(CellId(k)));
    let epoch = credit.issue(target);
    if args.wait {
        wait_for_ckpt(shared, &control, args.cell, epoch).await;
    }
    if id == CommandId::Bgsave {
        simple_reply(shared, proto, "Background saving started")
    } else {
        simple_reply(shared, proto, "OK")
    }
}

/// The parsed `INF.CKPT [CELL k] [WAIT]` / `BGSAVE [SCHEDULE]` arguments.
struct CkptArgs {
    /// `CELL k`, validated below the cell count.
    cell: Option<u16>,
    wait: bool,
}

fn parse_ckpt_args(cells: u16, id: CommandId, argv: &[&[u8]]) -> Result<CkptArgs, &'static str> {
    let mut args = CkptArgs { cell: None, wait: false };
    if id == CommandId::InfCkpt {
        let mut i = 1;
        while i < argv.len() {
            if argv[i].eq_ignore_ascii_case(b"WAIT") {
                args.wait = true;
                i += 1;
            } else if argv[i].eq_ignore_ascii_case(b"CELL") && i + 1 < argv.len() {
                let parsed = core::str::from_utf8(argv[i + 1]).ok().and_then(|s| s.parse().ok());
                let Some(k) = parsed.filter(|&k: &u16| k < cells) else {
                    return Err("ERR CELL wants an index below the cell count");
                };
                args.cell = Some(k);
                i += 2;
            } else {
                return Err("ERR syntax: INF.CKPT [CELL k] [WAIT]");
            }
        }
    } else if argv.len() > 2 || (argv.len() == 2 && !argv[1].eq_ignore_ascii_case(b"SCHEDULE")) {
        // BGSAVE [SCHEDULE]: SCHEDULE is accepted and moot — checkpoints
        // never fork, so there is nothing to defer (deviation documented).
        return Err("ERR syntax: BGSAVE [SCHEDULE]");
    }
    Ok(args)
}

/// Parks until the target published `epoch`. `CELL k` reads slot `k`
/// through the sweep's confirmation, which raises this cell's `LastSave`
/// in the same step (ADR-0159 A1.4); an all-cell wait reads this
/// cell's completed sweep, a lower bound that is never early (D4). The
/// sweep's completion wakes the waitlist.
async fn wait_for_ckpt<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    control: &Arc<ControlHandle>,
    cell: Option<u16>,
    epoch: crate::control::CheckpointEpoch,
) {
    loop {
        let satisfied = match cell {
            Some(k) => {
                let slot = control.ckpt_board().slot(k);
                let lastsave = &shared.node.lastsave;
                shared.ckpt_sweep.borrow_mut().confirm_cell_wait(slot, epoch, lastsave)
            }
            None => shared.ckpt_sweep.borrow().observed().min_published >= epoch.get(),
        };
        if satisfied {
            return;
        }
        shared.ckpt_waiters.wait(0).await;
    }
}

/// The namespace-DDL program, one per node at a time (ADR-0108
/// D1): `CREATE` in `program_ns_create`, `SET` in `program_ns_set`, `DROP`
/// in `program_ns_drop`. Each asks the catalog writer for its `META` and
/// reads the writer's answer through its own token (ADR-0189 D2).
pub(super) async fn program_ns_ddl<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    units: &GateUnits,
    origin: ExecOrigin,
    proto: Protocol,
    id: u64,
    db: u16,
    argv: &[&[u8]],
) -> OwnedReply {
    let _ = (origin, id, db);
    let Some(control) = shared.control.borrow().clone() else {
        return error_reply(
            shared,
            proto,
            "ERR namespace DDL requires the node control plane (planeless tier is read-only here)",
        );
    };
    // ADR-0108 D1: one namespace DDL program per node at a time. Two
    // programs whose fans crossed left a namespace on some cells only
    // (a `DROP` landing between two `CREATE` legs — the `m2-ns-ddl-race`
    // DST's phantom); the ticket serializes them from before the first
    // effect to after the reply, on every exit path (it is a guard).
    // Parked programs wake on the release edge MAINTAIN detects. A
    // program's notice is bound after it, so it is posted first.
    let ticket = loop {
        if let Some(ticket) = control.ddl_try_acquire(shared.cell.0) {
            break ticket;
        }
        shared.ddl_waiters.wait(0).await;
    };
    if argv[1].eq_ignore_ascii_case(b"CREATE") {
        return program_ns_create(shared, units, &control, &ticket, proto, argv).await;
    }
    if argv[1].eq_ignore_ascii_case(b"SET") {
        return program_ns_set(shared, units, &control, proto, argv).await;
    }
    if argv.len() != 3 {
        return error_reply(shared, proto, "ERR wrong number of arguments for 'INF.NS|DROP'");
    }
    program_ns_drop(shared, units, &control, proto, argv[2]).await
}

/// The reply of a namespace error.
fn ns_error_reply<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    proto: Protocol,
    e: inf_store::NsError,
) -> OwnedReply {
    let mut reply = OpenReply::new(shared.take_reply_buf());
    crate::admin::ns_error(e, &mut RespWriter::new(reply.reply(), proto));
    reply.finish()
}

/// The `INF.NSFAN CREATE` leg of `spec`: its fields as the peer parses
/// them (`-` = none), its path entry limit last (ADR-0244 D3).
fn create_fan(spec: &inf_store::NsSpec) -> Vec<Vec<u8>> {
    let fsync = spec.fsync.map_or("-", |f| match f {
        FsyncClass::Everysec => "everysec",
        FsyncClass::Always => "always",
    });
    let policy = spec.policy.map_or("-", inf_store::EvictionPolicy::name);
    let maxmemory = spec.maxmemory.map_or_else(|| "-".to_string(), |b| b.to_string());
    // The planted canary drops the limit from the leg, so the peers build
    // the namespace at the ceiling.
    let path_limit =
        if cfg!(inf_canary_ns_limit_leg_dropped) { None } else { spec.path_entries_max };
    let leg = vec![
        b"INF.NSFAN".to_vec(),
        b"CREATE".to_vec(),
        spec.name.clone(),
        spec.mode.name().as_bytes().to_vec(),
        fsync.as_bytes().to_vec(),
        policy.as_bytes().to_vec(),
        maxmemory.into_bytes(),
        spec.id.0.to_string().into_bytes(),
        tier_to_fan(spec.tier.as_ref()),
        path_limit_to_fan(path_limit),
    ];
    debug_assert_eq!(leg.len(), CREATE_LEG_ARGS, "the leg the peer's guard reads");
    leg
}

/// The `INF.NSFAN DROP name epoch id mode` leg of an accepted drop
/// (ADR-0189 D5): the peer builds its own receipt from the epoch, checks
/// the id and the mode against the namespace the name holds there, and
/// applies.
fn drop_fan(name: &[u8], receipt: &DropPersisted, mode: NsMode) -> [Vec<u8>; 6] {
    [
        b"INF.NSFAN".to_vec(),
        b"DROP".to_vec(),
        name.to_vec(),
        receipt.fan_epoch().to_string().into_bytes(),
        receipt.id().0.to_string().into_bytes(),
        mode.name().as_bytes().to_vec(),
    ]
}

/// Fans an accepted drop's leg to every peer, one at a time, every leg
/// awaited (ADR-0189 D5, ADR-0108 D2), and returns once every leg applied
/// (`Removed` and `Absent` alike). A leg read as refused is ADR-0189 D4's fail-stop:
/// `META` already drops the namespace, and a peer left serving it would
/// export it, so the node stops rather than answer.
async fn fan_drop<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    units: &GateUnits,
    proto: Protocol,
    name: &[u8],
    receipt: &DropPersisted,
    mode: NsMode,
) {
    let fan = drop_fan(name, receipt, mode);
    let fan_argv: Vec<&[u8]> = fan.iter().map(Vec::as_slice).collect();
    for cell in peer_cells(shared) {
        let mut outcome = fan_leg(shared, units, proto, cell, &fan_argv).await;
        // Crash-matrix point: the origin reads an applied leg as refused
        // (test builds only).
        if inf_foundation::fault::fire(crate::fault::NS_LEG_READ_REFUSED) {
            outcome = LegOutcome::Refused(error_reply(shared, proto, "ERR fault: leg read"));
        }
        if let LegOutcome::Refused(reply) = outcome {
            let detail = format!(
                "cell {}'s leg of namespace {} at epoch {} answered {}",
                cell.0,
                receipt.id().0,
                receipt.fan_epoch(),
                String::from_utf8_lossy(reply.bytes()).trim_end()
            );
            super::ddl_fail_stop("DROP leg read", &detail);
        }
    }
}

/// The notice a DDL owes the catalog writer once its fan is done
/// (ADR-0189 D5): the writer keeps the DDL's effect in every payload until
/// it arrives. Built only from an accepted answer's receipt or by
/// [`NoticeDue::roll_back`]; [`NoticeDue::post`] sends it, and on every
/// other exit dropping the value sends it with no stamp, a blocking send
/// like every catalog request. Bound after the DDL ticket, it drops first,
/// so the notice reaches the writer before the next DDL's request.
#[must_use = "a dropped notice posts at once, with no stamp"]
struct NoticeDue<'c> {
    /// The program's own handle, borrowed: the notice is bound and dropped
    /// inside the program that holds it.
    control: &'c ControlHandle,
    id: NsId,
    /// `None` once posted or rolled back.
    kind: Option<NoticeKind>,
}

/// Which notice a [`NoticeDue`] posts.
#[derive(Copy, Clone, Debug)]
enum NoticeKind {
    CreateApplied,
    DropFanned,
}

impl<'c> NoticeDue<'c> {
    /// The notice an accepted `CREATE` owes.
    fn created(control: &'c ControlHandle, receipt: &CreatePersisted) -> NoticeDue<'c> {
        NoticeDue { control, id: receipt.id(), kind: Some(NoticeKind::CreateApplied) }
    }

    /// The notice an accepted `DROP` owes.
    fn dropped(control: &'c ControlHandle, receipt: &DropPersisted) -> NoticeDue<'c> {
        NoticeDue { control, id: receipt.id(), kind: Some(NoticeKind::DropFanned) }
    }

    /// The rollback's send consumes the `CREATE`'s notice, posting nothing
    /// (the rollback's `DROP` replaces its pending `CREATE`), and returns
    /// the notice the rollback owes.
    fn roll_back(mut self) -> NoticeDue<'c> {
        // Canaries `inf_canary_ns_notice_at_replacement` and
        // `inf_canary_ns_notice_posted_at_replacement`: the `CREATE`'s
        // notice posts as the rollback replaces it, instead of being
        // consumed by the rollback's send.
        if cfg!(inf_canary_ns_notice_at_replacement)
            || cfg!(inf_canary_ns_notice_posted_at_replacement)
        {
            self.send(None);
        }
        self.kind = None;
        NoticeDue { control: self.control, id: self.id, kind: Some(NoticeKind::DropFanned) }
    }

    /// Posts the notice; `stamp` is the epoch of the checkpoint that
    /// retires a durable drop's tombstone, `None` for any other.
    fn post(mut self, stamp: Option<u64>) {
        self.send(stamp);
    }

    fn send(&mut self, stamp: Option<u64>) {
        let id = self.id;
        let notice = match self.kind.take() {
            None => return,
            Some(NoticeKind::CreateApplied) => DdlNotice::CreateApplied { id },
            Some(NoticeKind::DropFanned) => DdlNotice::DropFanned { id, stamp },
        };
        self.control.post_notice(notice);
    }
}

impl Drop for NoticeDue<'_> {
    fn drop(&mut self) {
        self.send(None);
    }
}

/// The reply a DDL renders for the writer's refusal: `NameExists` as the
/// namespace error every `CREATE` path answers; `PendingConflict` and
/// `IdNotNext`, which the ticket makes unreachable, as internal errors; the
/// tombstone cap's (ADR-0189 D6; ADR-0172 D1) as `CapacityBusy(Catalog)`
/// while a held slot returns without an operator, a `Paceable` the program
/// could not pace included, and `LimitReached(Catalog)` once every held
/// slot waits on one; the tiered lifetime bound's (ADR-0148 D1; ADR-0172 D3)
/// as `CapacityBusy(TieredNamespace)` while a grant is Retiring and
/// `LimitReached(TieredNamespace)` once every grant names a live namespace;
/// each capacity refusal counted.
fn ddl_refusal_reply<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    control: &ControlHandle,
    proto: Protocol,
    refusal: DdlRefusal,
) -> OwnedReply {
    match refusal {
        DdlRefusal::NameExists => ns_error_reply(shared, proto, inf_store::NsError::Exists),
        DdlRefusal::PendingConflict => error_reply(shared, proto, DDL_PENDING_CONFLICT),
        DdlRefusal::IdNotNext => error_reply(shared, proto, DDL_ID_NOT_NEXT),
        DdlRefusal::TombstoneCapacity(held @ (TombstoneHeld::Paceable | TombstoneHeld::Busy)) => {
            control.note_capacity_refused(held);
            error_reply(shared, proto, Refusal::CapacityBusy(Domain::Catalog).render())
        }
        DdlRefusal::TombstoneCapacity(held @ TombstoneHeld::Limit) => {
            control.note_capacity_refused(held);
            error_reply(shared, proto, Refusal::LimitReached(Domain::Catalog).render())
        }
        DdlRefusal::TieredCapacity(held @ TieredHeld::Busy) => {
            control.note_tiered_refused(held);
            error_reply(shared, proto, Refusal::CapacityBusy(Domain::TieredNamespace).render())
        }
        DdlRefusal::TieredCapacity(held @ TieredHeld::Limit) => {
            control.note_tiered_refused(held);
            error_reply(shared, proto, Refusal::LimitReached(Domain::TieredNamespace).render())
        }
    }
}

/// The internal error of a DDL the writer found another pending for.
const DDL_PENDING_CONFLICT: &str = "ERR internal: another namespace DDL is pending";

/// The internal error of a `CREATE` whose reserved id the writer found was
/// not the counter's next: its id is never committed.
const DDL_ID_NOT_NEXT: &str = "ERR internal: the namespace id is not the catalog's next";

/// Parks until the writer answers `requested` through its own slot
/// (ADR-0189 D2): the word's edge wakes the DDL waitlist.
pub(super) async fn await_answer<
    R: Receipt,
    O: PlaneObserver + 'static,
    F: SegmentFs + Clone + 'static,
>(
    shared: &Rc<Shared<O, F>>,
    control: &ControlHandle,
    mut requested: Requested<R>,
) -> Result<R, R::Refusal> {
    loop {
        match requested.answer(control.catalog_word()) {
            Answer::Pending(again) => requested = again,
            Answer::Refused(refusal) => return Err(refusal),
            Answer::Accepted(receipt) => return Ok(receipt),
        }
        shared.ddl_waiters.wait(0).await;
    }
}

/// `INF.NS CREATE` (ADR-0103, ADR-0189 D5): validate without applying,
/// ask the writer for the `META` that names the namespace and wait for
/// its answer, then apply locally and fan, so no cell serves a namespace
/// the catalog does not hold. A failed leg rolls it back. Every exit
/// after the answer posts the `CREATE`'s notice. The id is reserved under
/// the ticket and spent only by the writer's acceptance (ADR-0148 D4).
async fn program_ns_create<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    units: &GateUnits,
    control: &Arc<ControlHandle>,
    ticket: &DdlTicket,
    proto: Protocol,
    argv: &[&[u8]],
) -> OwnedReply {
    let draft = match crate::admin::parse_ns_create(argv) {
        Ok(draft) => draft,
        Err(msg) => return error_reply(shared, proto, &msg),
    };
    let (mut admission, cleanup) = match admit_ns_create(shared, proto, draft.mode) {
        Ok(admitted) => admitted,
        Err(refusal) => return refusal,
    };
    let reservation = match ticket.reserve_ns_id() {
        Ok(reservation) => reservation,
        Err(refusal) => return error_reply(shared, proto, refusal.render()),
    };
    let spec = draft.with_id(reservation.id().0);
    if let Err(e) = shared.store.borrow().ns_create_check(&spec) {
        return ns_error_reply(shared, proto, e);
    }
    Admission::pace_on_gauges(&mut admission, shared, control).await;
    let mut reservation = Some(reservation);
    let receipt = loop {
        // A refusal spent no id: the ticket reserves the same one again.
        let reserved = match reservation.take().map_or_else(|| ticket.reserve_ns_id(), Ok) {
            Ok(reserved) => reserved,
            Err(refusal) => return error_reply(shared, proto, refusal.render()),
        };
        let export = shared.store.borrow().export_catalog(control.next_ns_id());
        let requested = control.request_create(export, spec.clone(), reserved);
        match await_answer(shared, control, requested).await {
            Ok(receipt) => break receipt,
            Err(DdlRefusal::TombstoneCapacity(TombstoneHeld::Paceable))
                if Admission::pace(&mut admission, shared, control).await => {}
            Err(refusal) => return ddl_refusal_reply(shared, control, proto, refusal),
        }
    };
    let notice = NoticeDue::created(control, &receipt);
    // Crash-matrix point (ADR-0103 D5): the on-disk state of a cut
    // after the swap — META names a namespace no cell serves.
    if inf_foundation::fault::fire(crate::fault::NS_CREATE_AFTER_META) {
        return error_reply(shared, proto, "ERR fault: ns_create_after_meta");
    }
    // Crash-matrix point (ADR-0148 D5): the origin's own store refuses
    // the apply after the swap, in place of `ns_create` (test builds only).
    let refused = if inf_foundation::fault::fire(crate::fault::NS_CREATE_ORIGIN_REFUSED) {
        Some(error_reply(shared, proto, "ERR fault: ns_create_origin_refused"))
    } else {
        let created = super::shared::apply_create(shared, spec.clone());
        created.err().map(|refused| {
            let mut reply = OpenReply::new(shared.take_reply_buf());
            refused.write(&mut RespWriter::new(reply.reply(), proto));
            reply.finish()
        })
    };
    let rollback = Rollback { id: spec.id, name: &spec.name, mode: spec.mode, cleanup };
    if let Some(refusal) = refused {
        // The origin's own apply was refused after the answer (the OS
        // refusing the ring reservation, or an admission bound lowered on
        // this cell during the wait): `META` names the namespace, so the
        // `CREATE` rolls back before it answers (ADR-0148 D5).
        rollback_create(shared, units, control, proto, rollback, notice).await;
        return refusal;
    }
    let fan = create_fan(&spec);
    let fan_argv: Vec<&[u8]> = fan.iter().map(Vec::as_slice).collect();
    if let Some(error) = fan_all_or_first_error(shared, units, proto, &fan_argv).await {
        rollback_create(shared, units, control, proto, rollback, notice).await;
        return error;
    }
    notice.post(None);
    simple_reply(shared, proto, "OK")
}

/// A `DROP`'s admission, before any effect (ADR-0159 D2): a durable
/// namespace reserves its two units under the ticket, its pacing unit for
/// the tombstone cap, which the writer alone decides (ADR-0189 D6), and its
/// cleanup.
fn admit_ns_drop<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    proto: Protocol,
    mode: NsMode,
) -> Result<(Option<Admission>, NsCleanup), OwnedReply> {
    let (pacing, cleanup) =
        reserve_ns_units(shared, mode).map_err(|refusal| refusal.reply(shared, proto))?;
    Ok((pacing.map(Admission::First), cleanup))
}

/// `INF.NS DROP` (ADR-0189 D5): resolve the name to its spec and reserve
/// the units without applying anything → ask the writer for the `META`
/// that drops the namespace (a durable one's tombstone in its place) and
/// wait for its answer, every cell, the origin included, serving the
/// namespace meanwhile → apply locally with the receipt → fan `INF.NSFAN
/// DROP name epoch id mode`, each peer applying with its own receipt →
/// post the `DropFanned` notice, stamped with the cleanup checkpoint's
/// epoch when the drop is durable and every leg applied → `+OK`. So no
/// cell drops a namespace a durable `META` still lists, and no checkpoint
/// published before the swap omits it.
async fn program_ns_drop<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    units: &GateUnits,
    control: &Arc<ControlHandle>,
    proto: Protocol,
    name: &[u8],
) -> OwnedReply {
    // The ticket holds the name: the spec read here is the one dropped.
    let spec = match shared.store.borrow().ns_drop_check(name) {
        Ok(spec) => spec.clone(),
        Err(e) => return ns_error_reply(shared, proto, e),
    };
    let (mut admission, cleanup) = match admit_ns_drop(shared, proto, spec.mode) {
        Ok(admitted) => admitted,
        Err(refusal) => return refusal,
    };
    // Canary `inf_canary_ns_apply_before_swap`: the origin drops the
    // namespace before its request (the order the receipt replaces), so a
    // checkpoint it publishes in the wait omits it.
    #[cfg(inf_canary_ns_apply_before_swap)]
    let _ = shared.store.borrow_mut().ns_drop_planted(name);
    // Crash-matrix point: the on-disk state of a cut before the answer
    // (nothing durable changed and every cell serves the namespace, so a
    // checkpoint any cell publishes before the node stops still names it).
    if inf_foundation::fault::fire(crate::fault::NS_DROP_BEFORE_META) {
        return error_reply(shared, proto, "ERR fault: ns_drop_before_meta");
    }
    Admission::pace_on_gauges(&mut admission, shared, control).await;
    let receipt = loop {
        let export = shared.store.borrow().export_catalog(control.next_ns_id());
        let requested = control.request_drop(export, spec.id, cleanup.has_tombstone());
        match await_answer(shared, control, requested).await {
            Ok(receipt) => break receipt,
            Err(DdlRefusal::TombstoneCapacity(TombstoneHeld::Paceable))
                if Admission::pace(&mut admission, shared, control).await => {}
            // Nothing was applied anywhere: every cell still serves it.
            Err(refusal) => return ddl_refusal_reply(shared, control, proto, refusal),
        }
    };
    let notice = NoticeDue::dropped(control, &receipt);
    // Crash-matrix point: the on-disk state of a cut after the answer and
    // before the origin's apply (`META` lacks the namespace and carries a
    // durable one's tombstone; every cell still serves it).
    if inf_foundation::fault::fire(crate::fault::NS_DROP_AFTER_META) {
        if cfg!(inf_canary_ns_notice_forgotten) {
            std::mem::forget(notice);
        }
        return error_reply(shared, proto, "ERR fault: ns_drop_after_meta");
    }
    apply_drop_or_stop(shared, &receipt);
    // Crash-matrix point: the on-disk state of a cut after the origin's
    // apply and before its first leg (`META` lacks the namespace, the
    // origin applied, every peer still serves it); the node runs on and
    // the tombstone stays unstamped until the next boot re-stamps it.
    if inf_foundation::fault::fire(crate::fault::NS_DROP_AFTER_APPLY) {
        return error_reply(shared, proto, "ERR fault: ns_drop_after_apply");
    }
    fan_drop(shared, units, proto, name, &receipt, spec.mode).await;
    notice.post(cleanup.stamp_epoch());
    simple_reply(shared, proto, "OK")
}

/// The origin's own apply of an accepted drop, or ADR-0189 D4's fail-stop:
/// `META` already drops the namespace, and this cell would keep serving it.
/// The node's keyspace is cataloged at both boot sites, so no error reaches
/// the stop but a defect, or the crash-matrix point in the apply's place.
fn apply_drop_or_stop<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    receipt: &DropPersisted,
) {
    // Crash-matrix point (test builds only): the origin cannot apply the
    // drop; in its place, the stop a refused apply takes.
    let refused = if inf_foundation::fault::fire(crate::fault::NS_DROP_APPLY_REFUSED) {
        Err("the injected refusal".to_owned())
    } else {
        apply_drop(shared, receipt).map_err(|error| format!("{error:?}"))
    };
    let Err(why) = refused else { return };
    let detail = format!(
        "cell {} cannot apply the drop of namespace {} at epoch {}: {why}",
        shared.cell.0,
        receipt.id().0,
        receipt.fan_epoch()
    );
    super::ddl_fail_stop("DROP apply", &detail)
}

/// What a `CREATE`'s rollback undoes.
struct Rollback<'a> {
    id: NsId,
    name: &'a [u8],
    mode: NsMode,
    /// A durable namespace's tombstone stamp, reserved by its `CREATE`
    /// (ADR-0159 D2).
    cleanup: NsCleanup,
}

/// ADR-0108 D3 in ADR-0189 D5's order: undoes a `CREATE` whose origin
/// apply or fan leg failed after its answer, for a namespace nothing has
/// been promised about. The origin asks the writer for the `META` that
/// drops it (the writer replaces the pending `CREATE` with the drop; a
/// durable namespace gets its tombstone), its send consuming the
/// `CREATE`'s notice, and waits for the answer, every cell that applied
/// the `CREATE` serving it meanwhile; then the origin applies the drop
/// with the receipt and every peer gets `INF.NSFAN DROP name epoch id
/// mode` (a cell that never applied its `CREATE` finds the namespace
/// absent, an applied drop), and the notice posts with the stamp of the
/// cleanup credit the `CREATE` reserved when every leg applied (ADR-0159
/// D2). Runs under the DDL ticket.
async fn rollback_create<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    units: &GateUnits,
    control: &Arc<ControlHandle>,
    proto: Protocol,
    rollback: Rollback<'_>,
    notice: NoticeDue<'_>,
) {
    let Rollback { id, name, mode, cleanup } = rollback;
    let export = shared.store.borrow().export_catalog(control.next_ns_id());
    let requested = control.request_drop(export, id, cleanup.has_tombstone());
    let notice = notice.roll_back();
    let Ok(receipt) = await_answer(shared, control, requested).await else {
        unreachable!("the writer accepts a rollback's drop of its own pending CREATE");
    };
    // `Absent` here is an origin whose own apply was refused.
    apply_drop_or_stop(shared, &receipt);
    fan_drop(shared, units, proto, name, &receipt, mode).await;
    notice.post(cleanup.stamp_epoch());
}

/// `INF.NS SET` (ADR-0062 D3, ADR-0068 D3): hot-reload is
/// DDL — apply locally → fan `INF.NSFAN SET` to every peer → ask the
/// writer for the `META` that carries the new configuration and wait for
/// its answer → `+OK` (ADR-0015 D3's order). The request names no change:
/// every cell's export already carries the new configuration.
async fn program_ns_set<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    units: &GateUnits,
    control: &Arc<ControlHandle>,
    proto: Protocol,
    argv: &[&[u8]],
) -> OwnedReply {
    let (name, update, id) = {
        let store = shared.store.borrow();
        let (name, update) = match crate::admin::parse_ns_set(argv, &store) {
            Ok(parsed) => parsed,
            Err(msg) => return error_reply(shared, proto, &msg),
        };
        // The parse resolved the name; the ticket keeps it until the reply.
        let Some(id) = store.ns_get(&name).map(|spec| spec.id) else {
            return ns_error_reply(shared, proto, inf_store::NsError::Unknown);
        };
        (name, update, id)
    };
    let fan_tail = match &update {
        crate::admin::NsSetUpdate::Tier(tier) => vec![tier_to_fan(Some(tier))],
        crate::admin::NsSetUpdate::MemoryPressure { policy, maxmemory } => vec![
            b"MEMCFG".to_vec(),
            policy.map_or_else(|| b"-".to_vec(), |p| p.name().as_bytes().to_vec()),
            maxmemory.map_or_else(|| b"-".to_vec(), |b| b.to_string().into_bytes()),
        ],
    };
    if let Err(e) = crate::admin::apply_ns_set(&mut shared.store.borrow_mut(), &name, update) {
        return ns_error_reply(shared, proto, e);
    }
    let mut fan = vec![b"INF.NSFAN".to_vec(), b"SET".to_vec(), name];
    fan.extend(fan_tail);
    let fan_argv: Vec<&[u8]> = fan.iter().map(Vec::as_slice).collect();
    if let Some(error) = fan_all_or_first_error(shared, units, proto, &fan_argv).await {
        return error;
    }
    let export = shared.store.borrow().export_catalog(control.next_ns_id());
    let requested = control.request_set(export, id);
    match await_answer(shared, control, requested).await {
        Ok(_receipt) => simple_reply(shared, proto, "OK"),
        Err(refusal) => ddl_refusal_reply(shared, control, proto, refusal),
    }
}

/// How one DDL leg ended (ADR-0189 D5), read from its reply's variant and
/// never from its bytes: an applied leg answers `Ok`; any other variant,
/// an error reply or a success where none belongs, is `Refused`.
enum LegOutcome {
    Applied,
    Refused(OwnedReply),
}

/// Fans one DDL vector to every peer and returns the first refused leg's
/// reply, or `None` when every leg applied. Every leg is awaited, one at a
/// time (ADR-0108 D2); a leg that could not be sent is a refused leg.
async fn fan_all_or_first_error<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    units: &GateUnits,
    proto: Protocol,
    fan: &[&[u8]],
) -> Option<OwnedReply> {
    let mut failure: Option<OwnedReply> = None;
    for cell in peer_cells(shared) {
        match fan_leg(shared, units, proto, cell, fan).await {
            LegOutcome::Applied => {}
            LegOutcome::Refused(reply) if failure.is_none() => failure = Some(reply),
            LegOutcome::Refused(reply) => shared.recycle_reply_buf(reply.into_bytes()),
        }
    }
    failure
}

/// One DDL leg to `cell` and how it ended, read from its reply's variant
/// (ADR-0189 D5): `Ok` is `Applied`; an error reply is `Refused` with its
/// bytes; any other variant, a success reply where an applied leg answers
/// `Ok` included, is `Refused` and internal, rendered with the one text
/// every arm renders for a shape its fold cannot take (ADR-0190 D2).
async fn fan_leg<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    units: &GateUnits,
    proto: Protocol,
    cell: CellId,
    fan: &[&[u8]],
) -> LegOutcome {
    let to = cell.into();
    let waiter = match send_apply(shared, units, to, ApplyOrigin::Program, proto, 0, fan).await {
        Ok(waiter) => waiter,
        Err(refused) => return LegOutcome::Refused(refused.into_reply(shared, proto)),
    };
    match waiter.await {
        OwnedOutcome::Ok => LegOutcome::Applied,
        OwnedOutcome::Reply(reply) if reply.is_error() => LegOutcome::Refused(reply),
        OwnedOutcome::Reply(reply) => {
            shared.recycle_reply_buf(reply.into_bytes());
            LegOutcome::Refused(error_reply(shared, proto, CROSS_CELL_EXECUTION_FAILED))
        }
        OwnedOutcome::Int(_)
        | OwnedOutcome::Nil
        | OwnedOutcome::Bool(_)
        | OwnedOutcome::Err(_)
        | OwnedOutcome::Stream { .. } => {
            LegOutcome::Refused(error_reply(shared, proto, CROSS_CELL_EXECUTION_FAILED))
        }
    }
}

/// The refusal of an argv wider than the codec's `MAX_APPLY_ARGS`.
fn too_many_args_reply(proto: Protocol) -> OwnedReply {
    let mut reply = OpenReply::new(Vec::new());
    RespWriter::new(reply.reply(), proto).error("ERR too many arguments for cross-cell execution");
    reply.finish()
}

/// Why a send left no wait.
#[derive(Debug)]
pub(super) enum SendRefused {
    /// The refusal the command answers: an argv past the codec's argument
    /// cap, or a gate with no holders (derived never).
    Reply(OwnedReply),
    /// The task has every unit out (ADR-0177 D4): a fan settles its oldest
    /// leg and sends again. A command's first leg always finds one, since
    /// a pump dispatches a command only while a unit is free.
    NoUnit,
    /// A [`Pace::Follower`]'s send found half of the general credits taken:
    /// its command is asked again whether it follows, and one that does stays
    /// with its connection until the next reply (ADR-0255 D3).
    Follows,
}

impl SendRefused {
    /// A single leg's refusal, the reply its command answers. `NoUnit` is
    /// derived never for a single leg: the window gives its unit. So is
    /// `Follows`: the one dispatch that sends a follower holds its command.
    pub(super) fn into_reply<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        self,
        shared: &Shared<O, F>,
        proto: Protocol,
    ) -> OwnedReply {
        match self {
            SendRefused::Reply(reply) => reply,
            SendRefused::NoUnit | SendRefused::Follows => {
                debug_assert!(false, "a command's first leg has a unit, and is no follower");
                error_reply(shared, proto, CROSS_CELL_EXECUTION_FAILED)
            }
        }
    }
}

/// A send's reply waiter, or why there is none.
pub(super) type Sent<'u> = Result<GateWait<'u, OwnedOutcome>, SendRefused>;

/// What one stage attempt did.
enum Stage {
    Sent,
    /// The pair holds the op back: the permit drops, and the send waits in
    /// its line of the pair.
    Paced,
    /// It holds a follower back, which waits in no line.
    Follows,
}

impl From<Result<(), Paced>> for Stage {
    fn from(sent: Result<(), Paced>) -> Stage {
        match sent {
            Ok(()) => Stage::Sent,
            Err(Paced::Follows) => Stage::Follows,
            Err(
                Paced::NoCredit | Paced::Behind | Paced::Bytes | Paced::Half | Paced::BlobWrites,
            ) => Stage::Paced,
        }
    }
}

/// What an attempt stages under the key the gate minted: the two shapes a
/// send has (ADR-0177 D4). [`attempt`] stages by a match on it, in its own
/// frame; handed in as a closure, the stage was one indirect call an
/// attempt.
enum Staging<'s, 'a, 'r, 'u> {
    /// A point op on the general credit, stamped with the attempt's key:
    /// the `Apply` of `send_apply` and `try_send_apply`, the `ApplyNs` of
    /// `send_apply_ns`.
    Point(&'s mut PointOp<'a>),
    /// A publish fan leg (ADR-0192 D3): the fan's own credit on its first
    /// attempt; a refused leg, and every retry, the general path.
    FanLeg {
        fan: &'s PubFanArgv<'a>,
        cmd: u8,
        /// Whether the leg has yet to try the fan's own credit.
        first: bool,
        legs: &'s mut FanLegs<'r, 'u>,
    },
}

impl Staging<'_, '_, '_, '_> {
    /// What it asks its pair for, read where it takes a place in a line: a leg
    /// refused the fan's credit waits as any send does.
    fn asks(&self) -> Asks {
        match self {
            Staging::Point(op) => op.asks(),
            Staging::FanLeg { fan, cmd, .. } => fan.op(FabricToken(0), *cmd).into_general().asks(),
        }
    }

    /// Stages toward its peer, into `fabric`'s outbound pack, under `token`,
    /// the key of this attempt's holder, at its turn in its line of the pair:
    /// the head's only with the line's head token.
    fn stage(
        &mut self,
        fabric: &RefCell<PlaneFabric>,
        turn: Turn<'_>,
        token: FabricToken,
    ) -> Stage {
        match self {
            Staging::Point(op) => {
                op.stamp(token);
                Stage::from(fabric.borrow_mut().stage_general(turn, op))
            }
            Staging::FanLeg { fan, cmd, first, legs } => {
                // The point op is the likely stage. Unhinted, the fabric's
                // credit read is a called body in `attempt` on every send,
                // eight instructions more an attempt than read in line.
                core::hint::cold_path();
                let op = fan.op(token, *cmd);
                let mut fabric = fabric.borrow_mut();
                if core::mem::take(first) && fabric.stage_fan_leg(legs, turn.to(), &op).is_ok() {
                    return Stage::Sent;
                }
                Stage::from(fabric.stage_general(turn, &mut op.into_general()))
            }
        }
    }
}

/// Whether a send's round trip is a hop sample (the hop RTT gate): its
/// holder keeps the send time, and the gate records the round trip at the
/// completion, whatever order the replies arrive in.
#[derive(Clone, Copy)]
pub(super) enum Hop {
    /// The peer answers as it applies the op: a sample.
    Recorded,
    /// The owner defers the answer (`INF.PUB`'s fan acks first, an `always`
    /// verdict after its fsync): no sample.
    Unrecorded,
}

/// Registers `permit`'s holder after its request was staged at `now`.
fn register_hop<'u>(
    permit: GatePermit<'_, 'u, OwnedOutcome>,
    gate: &'u RefCell<FabricGate<OwnedOutcome>>,
    hop: Hop,
    now: Nanos,
) -> GateWait<'u, OwnedOutcome> {
    let sent = match hop {
        Hop::Recorded => Some(now),
        Hop::Unrecorded => None,
    };
    permit.register(gate, sent)
}

/// Armed across a call that must not unwind, and forgotten once the call
/// returned: dropped by an unwind, it stops the process where it stands. A
/// cell's panic ends the node (ADR-0026 D3); this ends it before any
/// destructor of the frame that armed it runs.
struct StopOnUnwind;

impl Drop for StopOnUnwind {
    // Inlined always: as a call, the unwind path could return from it and
    // go on into the destructors of what its frame holds.
    #[inline(always)]
    fn drop(&mut self) {
        std::process::abort();
    }
}

/// The hop an `Apply` of `argv` makes: `INF.PUB`'s reply waits for the
/// owner's fan acks, so its round trip is no hop sample; the fan legs
/// (`INF.PUBFAN`) sample pub/sub instead.
fn apply_hop(argv: &[&[u8]]) -> Hop {
    if argv.first().copied() == Some(&b"INF.PUB"[..]) { Hop::Unrecorded } else { Hop::Recorded }
}

/// What one attempt at a send did.
enum Attempt<'u> {
    /// Staged, and its holder registered: the reply's wait.
    Sent(GateWait<'u, OwnedOutcome>),
    /// Held back by the pair's credits, lines or bytes: the permit dropped,
    /// and the send waits in its line.
    Paced,
    /// A follower held back at half of the credits: the permit dropped, and
    /// it waits in no line.
    Follows,
    /// The task has every unit out.
    NoUnit,
    /// Every holder is taken (derived never): the send parks on the room.
    Full,
    /// The gate has no holders (derived never: a node of one cell sends no
    /// request): refused, since no wake would end a park.
    NoHolders,
}

/// One attempt at a send, the gate's whole admission in one synchronous
/// step (ADR-0177 D4): a holder and one of the task's `units` reserved,
/// the request staged under the key the gate minted, then the holder
/// registered. `stage` only stages into the outbound pack, and the peer
/// cannot observe the op until FABRIC-OUT publishes it, after this step,
/// so no reply precedes the registration. A refused stage drops the
/// permit, which returns the unit and the holder. A stage that unwinds, a
/// defect, stops the process here (ADR-0026 D3): the node goes down with
/// the panic's own text and `SIGABRT`, before the cell thread's boundary.
///
/// Every send goes through this one function, out of line, and stages by
/// a match on its [`Staging`]: the gate's `reserve` and the permit's
/// `register` then have this caller alone, so the permit stays in this
/// frame from the reservation to the holder's publish. Generic over its
/// stage, it would be a copy of the admission for each stage.
#[inline(never)]
fn attempt<'u>(
    gate: &'u RefCell<FabricGate<OwnedOutcome>>,
    fabric: &RefCell<PlaneFabric>,
    units: &'u GateUnits,
    turn: Turn<'_>,
    hop: Hop,
    now: Nanos,
    stage: &mut Staging<'_, '_, '_, 'u>,
) -> Attempt<'u> {
    let mut borrowed = gate.borrow_mut();
    match borrowed.reserve(units) {
        FabricAdmission::Granted(permit) => {
            // The permit is live across the stage's call. Were that call
            // allowed to unwind, its unwind path would drop the permit by
            // its address, and the permit would then live in memory on
            // every send, copied at each move from the reservation to the
            // holder's publish. Stopped here, an unwind names no value.
            let stops = StopOnUnwind;
            let staged = stage.stage(fabric, turn, FabricToken(permit.key()));
            core::mem::forget(stops);
            match staged {
                Stage::Sent => Attempt::Sent(register_hop(permit, gate, hop, now)),
                Stage::Paced => Attempt::Paced,
                Stage::Follows => Attempt::Follows,
            }
        }
        FabricAdmission::NoUnit => Attempt::NoUnit,
        FabricAdmission::Full => Attempt::Full,
        FabricAdmission::NoHolders => {
            debug_assert!(false, "a node of one cell sends no request");
            Attempt::NoHolders
        }
    }
}

/// The one send (ADR-0177 D4): [`attempt`] until it stages. A paced stage
/// takes a place in its line of the pair before it reserves again: the head
/// retries when the pair wakes it, and a waiter behind it waits until the
/// head's leaving promotes it, so a line grants its oldest waiter alone. A
/// waiting send holds nothing of the gate. A full gate (derived never) parks
/// on its room; a gate with no holders refuses, since nothing would wake that
/// park.
async fn send_op<'u, O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &'u Rc<Shared<O, F>>,
    units: &'u GateUnits,
    to: CellId,
    proto: Protocol,
    hop: Hop,
    mut stage: Staging<'_, '_, '_, 'u>,
) -> Sent<'u> {
    // Dropped at every return and with the future: its leaving wakes the
    // waiter that may go next, so no exit strands a line.
    let mut place: Option<PairWait<'u, O, F>> = None;
    loop {
        // The head's turn only with its token: a place behind the head has
        // none until its promotion's claim hands it over.
        let turn = match place.as_ref().and_then(PairWait::head) {
            Some(head) => Turn::Head(head),
            None => Turn::Fresh(to),
        };
        // The attempt's answer ends with this statement: held across a park
        // below, its wait's bytes would be the task's at every suspension.
        let now = shared.now.get();
        let full = match attempt(&shared.gate, &shared.fabric, units, turn, hop, now, &mut stage) {
            Attempt::Sent(waiter) => return Ok(waiter),
            Attempt::NoUnit => return Err(SendRefused::NoUnit),
            Attempt::Follows => return Err(SendRefused::Follows),
            Attempt::NoHolders => {
                let refused = error_reply(shared, proto, CROSS_CELL_EXECUTION_FAILED);
                return Err(SendRefused::Reply(refused));
            }
            Attempt::Paced => false,
            Attempt::Full => true,
        };
        if full {
            note_send_wait(&shared.node);
            let room = shared.gate.borrow().room();
            room.await;
            continue;
        }
        // Paced: a fresh send joins its line. The head waits for its pair's
        // next wake; a waiter behind it, until the head's leaving promotes it,
        // and then retries at once. The waits sit in this loop, not in a
        // future of their own, so the task's slot holds one place and one
        // wait.
        // No borrow of the place is held across a park: the task's slot
        // would carry the reference at every suspension.
        let parks_as_head = match place.as_ref() {
            Some(waiting) => {
                waiting.stays();
                Some(waiting.park_head())
            }
            None => {
                note_send_wait(&shared.node);
                let joined = place.insert(PairWait::join(shared, to, stage.asks()));
                joined.head().is_some().then(|| joined.park_head())
            }
        };
        if let Some(wake) = parks_as_head {
            wake.await;
            continue;
        }
        // A wake with no promotion (a starved wait, derived never) waits
        // again; the promoted waiter claims the head in its first step, the
        // token written into its place, so no path holds it outside one.
        while let Some(wake) = place.as_ref().map(PairWait::park_behind) {
            wake.await;
            if place.as_mut().is_some_and(PairWait::claim) {
                break;
            }
        }
    }
}

/// Counts a send's place in a line of its pair, or its wait for the gate's room.
#[cfg_attr(not(feature = "test-support"), inline(always))]
fn note_send_wait(node: &NodeInfo) {
    #[cfg(feature = "test-support")]
    node.send_waits.set(node.send_waits.get() + 1);
    #[cfg(not(feature = "test-support"))]
    let _ = node;
}

/// Ship `argv` to `to` as an `ApplyNs` (named-namespace op — ADR-0015 D1)
/// and return the reply waiter. Mirrors [`send_apply`]; never a hop sample
/// (an `always` reply waits for the owner's fsync). A general send at `pace`:
/// held back by its pair, it waits in its line.
#[allow(clippy::too_many_arguments)] // the send funnel's one context
pub(super) async fn send_apply_ns<
    'u,
    O: PlaneObserver + 'static,
    F: SegmentFs + Clone + 'static,
>(
    shared: &'u Rc<Shared<O, F>>,
    units: &'u GateUnits,
    (to, pace): (Destination, Pace),
    origin: ApplyOrigin,
    proto: Protocol,
    ns: NsId,
    argv: &[&[u8]],
) -> Sent<'u> {
    let program = origin == ApplyOrigin::Program;
    let Some(args) = ApplyArgs::new(argv) else {
        return Err(SendRefused::Reply(too_many_args_reply(proto)));
    };
    let slot = to.slot(argv);
    let (cmd, lane) = (cmd_byte(proto, 0), lane_number(units));
    let mut op = PointOp::apply_ns(FabricToken(0), slot, cmd, ns.0, args, program, lane);
    op.set_pace(pace);
    send_op(shared, units, to.cell(), proto, Hop::Unrecorded, Staging::Point(&mut op)).await
}

/// The lane number of the connection whose task holds `units` (ADR-0255 D3):
/// its slot at this cell. A task of no connection sends as slot 0, whose
/// commands it may wait for and never passes.
fn lane_number(units: &GateUnits) -> LaneNumber {
    LaneNumber::of_slot(units.connection_slot().unwrap_or(0))
}

/// Ships `argv` whole to its owner `to` with the stream entry its connection
/// took for it, in a numbered database or a named namespace: the one send
/// whose reply may open a stream (ADR-0229 D5), else [`send_apply`]'s and
/// [`send_apply_ns`]'s.
#[allow(clippy::too_many_arguments, reason = "the send funnel's one context")]
pub(super) async fn send_streamed<
    'u,
    O: PlaneObserver + 'static,
    F: SegmentFs + Clone + 'static,
>(
    shared: &'u Rc<Shared<O, F>>,
    units: &'u GateUnits,
    (to, pace): (Destination, Pace),
    proto: Protocol,
    db: u16,
    scope: ScatterScope,
    argv: &[&[u8]],
    mut entry: HeldEntry<'_, O, F>,
) -> Sent<'u> {
    let Some(args) = ApplyArgs::new(argv) else {
        return Err(SendRefused::Reply(too_many_args_reply(proto)));
    };
    let slot = to.slot(argv);
    let (mut op, hop) = match scope {
        ScatterScope::Db => {
            let cmd = cmd_byte(proto, db);
            (PointOp::apply(FabricToken(0), slot, cmd, args, false), Hop::Recorded)
        }
        ScatterScope::Ns(ns) => {
            let cmd = cmd_byte(proto, 0);
            let lane = lane_number(units);
            (PointOp::apply_ns(FabricToken(0), slot, cmd, ns.0, args, false, lane), Hop::Unrecorded)
        }
    };
    op.set_pace(pace);
    op.set_opener(Some(entry.opener()));
    send_op(shared, units, to.cell(), proto, hop, Staging::Point(&mut op)).await
}

/// Outcome of a synchronous [`try_send_apply`] first attempt (the short
/// dispatch path, ADR-0258).
pub(super) enum SendNow<'u> {
    /// Staged on the first attempt; the reply waiter is registered.
    Sent(GateWait<'u, OwnedOutcome>),
    /// The refusal the command answers: an argv past the codec's argument
    /// cap, or a gate with no holders (derived never).
    Refused(OwnedReply),
    /// No fabric credit on the first attempt, or no unit or holder free —
    /// the caller falls back to the async path, which waits for credits.
    /// The permit dropped: its key names no holder, and nothing was sent.
    NoCredit,
}

/// Synchronous first-attempt [`send_apply`]: one [`attempt`], the waiter
/// registered only after a successful stage. A general send: refused while
/// it would take the publish fan's reserved credit, it answers
/// [`SendNow::NoCredit`].
#[allow(clippy::too_many_arguments)] // the send funnel's one context
pub(super) fn try_send_apply<'u, O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &'u Rc<Shared<O, F>>,
    units: &'u GateUnits,
    to: Destination,
    origin: ApplyOrigin,
    proto: Protocol,
    db: u16,
    argv: &[&[u8]],
    mut entry: Option<HeldEntry<'_, O, F>>,
) -> SendNow<'u> {
    let program = origin == ApplyOrigin::Program;
    let Some(args) = ApplyArgs::new(argv) else {
        return SendNow::Refused(too_many_args_reply(proto));
    };
    let slot = to.slot(argv);
    let mut op = PointOp::apply(FabricToken(0), slot, cmd_byte(proto, db), args, program);
    op.set_opener(entry.as_mut().map(HeldEntry::opener));
    let mut stage = Staging::Point(&mut op);
    let (hop, now) = (apply_hop(argv), shared.now.get());
    // Canary: with a waiter ahead, the attempt goes at the head's turn.
    #[cfg(inf_canary_short_path_passes_the_line)]
    let head = (shared.fabric.borrow().line_for_sim(to.cell(), pair::Line::Fifo) > 0)
        .then(|| pair::PairHead::forged_for_plant(to.cell()));
    #[cfg(inf_canary_short_path_passes_the_line)]
    let turn = head.as_ref().map_or(Turn::Fresh(to.cell()), Turn::Head);
    #[cfg(not(inf_canary_short_path_passes_the_line))]
    let turn = Turn::Fresh(to.cell());
    let sent = attempt(&shared.gate, &shared.fabric, units, turn, hop, now, &mut stage);
    // Canary: a paced attempt keeps its connection's entry.
    if cfg!(inf_canary_short_path_keeps_entry) {
        core::mem::forget(entry);
    }
    shared.note_short(matches!(sent, Attempt::Sent(_)));
    match sent {
        Attempt::Sent(waiter) => SendNow::Sent(waiter),
        Attempt::NoHolders => {
            SendNow::Refused(error_reply(shared, proto, CROSS_CELL_EXECUTION_FAILED))
        }
        Attempt::Paced | Attempt::Follows | Attempt::NoUnit | Attempt::Full => SendNow::NoCredit,
    }
}

/// Ship `argv` to `to` as an `Apply` and return the reply waiter, waiting
/// for fabric credits when exhausted (backpressure, never unbounded
/// queueing). A general send: refused while it would take the publish
/// fan's reserved credit, it parks for a returned credit as at the window's
/// end. Its holder keeps the send time for the hop's round trip. `Err`
/// carries the refusal reply when the argv exceeds the codec's argument
/// cap, or `NoUnit` when the task has every unit out.
#[allow(clippy::too_many_arguments)] // the send funnel's one context
pub(super) async fn send_apply<'u, O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &'u Rc<Shared<O, F>>,
    units: &'u GateUnits,
    to: Destination,
    origin: ApplyOrigin,
    proto: Protocol,
    db: u16,
    argv: &[&[u8]],
) -> Sent<'u> {
    let program = origin == ApplyOrigin::Program;
    let Some(args) = ApplyArgs::new(argv) else {
        return Err(SendRefused::Reply(too_many_args_reply(proto)));
    };
    let slot = to.slot(argv);
    let cmd = cmd_byte(proto, db);
    let mut op = PointOp::apply(FabricToken(0), slot, cmd, args, program);
    send_op(shared, units, to.cell(), proto, apply_hop(argv), Staging::Point(&mut op)).await
}

/// Stages one publish fan leg, `INF.PUBFAN channel payload` with the
/// publisher's tag on the leg to its own cell, on the credit general sends
/// leave free (ADR-0192 D3), and hands its reply waiter to the open fan.
/// The leg never waits: when the fan opened no leg was in flight, and its
/// legs go to distinct peers. A refused leg (derived never) is staged as a
/// general op, the path and wait of any other send; its waiter joins the
/// fan's all the same. Retrying the leg path is never the fallback: a leg
/// out of peer order can never stage there. `Err` is `NoUnit`, which the
/// owner pump's one unit per peer never reaches: a leg's op is always built.
#[allow(clippy::too_many_arguments)] // the send funnel's one context
pub(super) async fn send_fan_leg<'u, O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &'u Rc<Shared<O, F>>,
    units: &'u GateUnits,
    legs: &mut FanLegs<'_, 'u>,
    to: CellId,
    channel: &[u8],
    payload: &[u8],
    tag: Option<(&[u8], &[u8])>,
) -> Result<(), SendRefused> {
    let fan = PubFanArgv::new(channel, payload, tag);
    let cmd = cmd_byte(Protocol::Resp2, 0);
    let stage = Staging::FanLeg { fan: &fan, cmd, first: true, legs };
    let waiter = send_op(shared, units, to, Protocol::Resp2, Hop::Recorded, stage).await?;
    legs.push(waiter);
    Ok(())
}

/// Sends one leg of an index DDL program to `to` (ADR-0216 D3)
/// through the one send, and hands back its reply's wait.
pub(super) async fn send_idx_leg<'u, O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &'u Rc<Shared<O, F>>,
    units: &'u GateUnits,
    to: CellId,
    leg: inf_fabric::IdxLeg<'_>,
) -> Sent<'u> {
    let mut op = PointOp::idx_leg(FabricToken(0), leg);
    send_op(shared, units, to, Protocol::Resp2, Hop::Recorded, Staging::Point(&mut op)).await
}

/// Sends one leg of an `INF.QL` page to `to` (ADR-0141 D3, D4) through the
/// one send, and hands back its reply's wait. A fetch, whose reply is no
/// fixed shape, carries its page's stream entry.
#[cfg(feature = "query")]
pub(super) async fn send_query_leg<
    'u,
    O: PlaneObserver + 'static,
    F: SegmentFs + Clone + 'static,
>(
    shared: &'u Rc<Shared<O, F>>,
    units: &'u GateUnits,
    to: CellId,
    leg: inf_fabric::QueryLeg<'_>,
    entry: Option<&mut HeldEntry<'_, O, F>>,
) -> Sent<'u> {
    let mut op = PointOp::query_leg(FabricToken(0), leg);
    op.set_opener(entry.map(HeldEntry::opener));
    let stage = Staging::Point(&mut op);
    send_op(shared, units, to, Protocol::Resp2, Hop::Recorded, stage).await
}

/// `Apply`'s `cmd` byte: `{db:4 | proto:4}` (ADR-0009) — SELECT travels
/// with the op on the byte the codec already had; db fits the nibble by
/// `DATABASES`.
fn cmd_byte(proto: Protocol, db: u16) -> u8 {
    let proto_byte: u8 = match proto {
        Protocol::Resp3 => 3,
        Protocol::Resp2 => 2,
    };
    proto_byte | (db_nibble(db) << 4)
}

// `db` rides 4 bits of the fabric `Apply` cmd byte; the one owner of the
// database count proves it fits at compile time (review 2026-08-30 L17
// E6b) — a wider `DATABASES` fails the build, never mis-routes.
const _: () = assert!(crate::config::DATABASES <= 16, "db rides 4 bits of the Apply cmd byte");

/// The db index as the cmd byte's high nibble (`db < DATABASES ≤ 16` by
/// `SELECT`/`COPY` bounds and the assert above).
fn db_nibble(db: u16) -> u8 {
    debug_assert!(db < crate::config::DATABASES);
    (db & 0xF) as u8
}

#[cfg(test)]
mod tests {
    use core::pin::pin;
    use core::sync::atomic::{AtomicBool, Ordering};
    use core::task::{Context, Poll, Waker};
    use std::sync::Arc;

    use inf_fabric::{Mesh, MeshConfig, Outcome};
    use inf_foundation::bounded::CapFill;
    use inf_store::{NsSpec, StoreConfig, TierSpec};

    use super::super::dispatch::{AllOkLegs, GatherLegs, GatherPart, PublishCount};
    #[cfg(feature = "doc")]
    use super::super::json_gather::test_support;
    #[cfg(feature = "doc")]
    use super::super::reply_outcome_tests::remote_plan;
    use super::*;

    const HOLDERS: Cap = Cap::entries::<8>("test-gate-holders", CapFill::Serving);
    const PEER: CellId = CellId(1);
    /// Four credits a peer: three a general send may take, and the publish
    /// fan's one (ADR-0192 D2).
    const MESH: MeshConfig = MeshConfig {
        ring_capacity: 16,
        data_credits: 4,
        progress_credits: inf_fabric::limits::PROGRESS_CREDITS_PER_RING,
    };

    /// A gate of cell 0 with eight units.
    fn gate() -> RefCell<FabricGate<OwnedOutcome>> {
        let (census, _mark) = CapCensus::new(CellId(0));
        let nodes = inf_runtime::WaitNodes::build(crate::limits::TEST_WAIT_NODES, &census)
            .expect("a test pool")
            .nodes;
        let gate = FabricGate::<OwnedOutcome>::build(0, 8, Some(HOLDERS), &census, &nodes);
        RefCell::new(gate.expect("a test gate"))
    }

    /// Cell 0's fabric on a two-cell mesh, its fan reserve, and cell 1's
    /// own handle, which reads what cell 0 staged.
    fn two_cells() -> (RefCell<PlaneFabric>, FanReserve, CellFabric) {
        let mut cells = Mesh::new(2, MESH);
        let peer = cells.pop().expect("two cells");
        let (census, _mark) = inf_foundation::bounded::CapCensus::new(CellId(0));
        let (fabric, reserve) =
            PlaneFabric::new(cells.pop().expect("two cells"), Some(HOLDERS), 1, &census)
                .expect("built");
        (RefCell::new(fabric), reserve, peer)
    }

    /// One attempt at a point op toward the peer.
    fn point<'u>(
        gate: &'u RefCell<FabricGate<OwnedOutcome>>,
        fabric: &RefCell<PlaneFabric>,
        units: &'u GateUnits,
    ) -> Attempt<'u> {
        let slot = SlotRouter::slot_of(b"");
        let mut op = PointOp::apply(FabricToken(0), slot, 2, ApplyArgs::EMPTY, true);
        let mut stage = Staging::Point(&mut op);
        attempt(gate, fabric, units, Turn::Fresh(PEER), Hop::Unrecorded, Nanos(0), &mut stage)
    }

    /// Each op the peer reads was staged under a key of its own, the key
    /// of a holder that still waits: completed by it, the gate delivers.
    fn each_key_names_its_holder(gate: &RefCell<FabricGate<OwnedOutcome>>, keys: &[FabricToken]) {
        for (at, key) in keys.iter().enumerate() {
            assert!(!keys[..at].contains(key), "two ops under one key: {keys:?}");
            let delivery = FabricGate::complete(gate, key.0, OwnedOutcome::Ok, Nanos(0));
            assert_eq!(delivery, Delivery::Delivered, "op {at}'s key names no waiting holder");
        }
    }

    /// What the peer reads of cell 0's staged ops: each apply's key in
    /// order, and how many of them are fan legs.
    fn peer_reads(peer: &mut CellFabric) -> (Vec<FabricToken>, usize) {
        let (mut keys, mut legs) = (Vec::new(), 0);
        peer.drain(16, |_, op| {
            let Op::Apply { token, args, .. } = op else { panic!("the peer read no apply") };
            legs += usize::from(args.iter().next() == Some(b"INF.PUBFAN"));
            keys.push(token);
        });
        (keys, legs)
    }

    /// The peer answers each op it reads, in order, and the origin settles and
    /// completes them; their keys.
    fn answered(
        gate: &RefCell<FabricGate<OwnedOutcome>>,
        fabric: &RefCell<PlaneFabric>,
        peer: &mut CellFabric,
    ) -> Vec<FabricToken> {
        fabric.borrow_mut().flush();
        let (keys, _) = peer_reads(peer);
        answers(gate, fabric, peer, &keys);
        keys
    }

    /// The peer answers `keys`, once each, and the origin drains the answers:
    /// each op's charge settles before the gate completes its holder.
    fn answers(
        gate: &RefCell<FabricGate<OwnedOutcome>>,
        fabric: &RefCell<PlaneFabric>,
        peer: &mut CellFabric,
        keys: &[FabricToken],
    ) {
        for &key in keys {
            peer.reply(CellId(0), key, &Outcome::Ok);
        }
        peer.flush();
        fabric.borrow_mut().drain(16, |_, op, _| {
            let Op::Reply { token, .. } = op else { panic!("the origin read no reply") };
            FabricGate::complete(gate, token.0, OwnedOutcome::Ok, Nanos(0));
        });
    }

    fn sent<'u>(
        gate: &'u RefCell<FabricGate<OwnedOutcome>>,
        fabric: &RefCell<PlaneFabric>,
        units: &'u GateUnits,
    ) -> GateWait<'u, OwnedOutcome> {
        let Attempt::Sent(wait) = point(gate, fabric, units) else {
            panic!("a point op did not stage inside the general window")
        };
        wait
    }

    /// A holder's index is minted again only once its op's charge returned
    /// (ADR-0233 D4): a wait dropped with its op out keeps its holder, so the
    /// next op's charge lies in another place, and both return once. Freed at
    /// the drop, the index would be minted again over the charge that stands.
    #[test]
    fn a_dropped_waits_index_is_not_minted_again_over_its_charge() {
        let gate = gate();
        let units = gate.borrow().units(8).expect("a task's units");
        let (fabric, _reserve, mut peer) = two_cells();
        drop(sent(&gate, &fabric, &units));
        let (one, _) = fabric.borrow().request_bytes();
        assert_ne!(one, 0, "the op's charge stands until its answer drains");
        assert_eq!(gate.borrow().holders(), 1, "the holder is freed while its op's charge stands");
        let next = sent(&gate, &fabric, &units);
        assert_eq!(fabric.borrow().request_bytes().0, 2 * one);
        assert_eq!(answered(&gate, &fabric, &mut peer).len(), 2);
        assert_eq!(fabric.borrow().request_bytes().0, 0, "each charge returned once");
        drop(next);
        assert_eq!(gate.borrow().holders(), 0);
    }

    /// A second outcome for an op whose charge returned releases nothing,
    /// though its holder's index names a later op by then: the charge that
    /// stands there is under another key (ADR-0249 D7).
    #[test]
    fn a_second_outcome_releases_no_later_ops_charge() {
        let gate = gate();
        let units = gate.borrow().units(8).expect("a task's units");
        let (fabric, _reserve, mut peer) = two_cells();
        let first = sent(&gate, &fabric, &units);
        let settled = answered(&gate, &fabric, &mut peer);
        drop(first);
        let later = sent(&gate, &fabric, &units);
        let (frame, _) = fabric.borrow().request_bytes();
        fabric.borrow_mut().flush();
        let (keys, _) = peer_reads(&mut peer);
        let holder = |key: FabricToken| inf_runtime::gate::gate_key_holder(key.0);
        assert_eq!(holder(keys[0]), holder(settled[0]), "VACUOUS: the index was not reused");
        answers(&gate, &fabric, &mut peer, &settled);
        assert_eq!(fabric.borrow().request_bytes().0, frame, "the later op's charge was released");
        answers(&gate, &fabric, &mut peer, &keys);
        assert_eq!(fabric.borrow().request_bytes().0, 0);
        drop(later);
    }

    /// No allocator call is made at a send, nor after it (INFINITY_STYLE,
    /// *Reserve before publishing*): the second pass's ops sit in holders no
    /// op used before, so the column's length rises under each.
    #[test]
    fn a_send_in_a_fresh_holder_calls_no_allocator() {
        let allocator = inf_alloc::CountingAllocator::new();
        let gate = gate();
        let units = gate.borrow().units(8).expect("a task's units");
        let (fabric, _reserve, mut peer) = two_cells();
        // The first pass sizes the fabric's own pack; its holders stay taken.
        let _taken: [_; 3] = core::array::from_fn(|_| sent(&gate, &fabric, &units));
        let first = answered(&gate, &fabric, &mut peer);
        let before = allocator.thread_allocations();
        let _held: [_; 3] = core::array::from_fn(|_| sent(&gate, &fabric, &units));
        assert_eq!(allocator.thread_allocations() - before, 0, "a send called the allocator");
        let second = answered(&gate, &fabric, &mut peer);
        let holder = |key: &FabricToken| inf_runtime::gate::gate_key_holder(key.0);
        assert!(
            second.iter().all(|key| first.iter().all(|taken| holder(taken) != holder(key))),
            "VACUOUS: the second pass used the first's holders"
        );
        assert!(allocator.thread_allocations() > before, "VACUOUS: no allocator call is counted");
    }

    /// The two arms an attempt stages by. A point op goes out on the
    /// general credit, which ends where the publish fan's one begins. A
    /// fan leg takes that one on its first attempt. A leg refused there,
    /// with the general window spent, parks and tries the fan's credit no
    /// more: a second try would be a second refusal counted.
    #[test]
    fn an_attempt_stages_by_its_arm() {
        let gate = gate();
        let units = gate.borrow().units(8).expect("a task's units");
        let (fabric, mut reserve, mut peer) = two_cells();
        let refused = Cell::new(0);
        let mut waits = Vec::new();
        for sent in 0..3 {
            let Attempt::Sent(wait) = point(&gate, &fabric, &units) else {
                panic!("point op {sent} did not stage inside the general window")
            };
            waits.push(wait);
        }
        let fourth = point(&gate, &fabric, &units);
        assert!(matches!(fourth, Attempt::Paced), "a point op took the fan's credit");
        let fan = PubFanArgv::new(b"chan", b"payload", None);
        let mut legs = FanLegs::open(&mut reserve, &refused);
        let mut leg = Staging::FanLeg { fan: &fan, cmd: 2, first: true, legs: &mut legs };
        let Attempt::Sent(wait) =
            attempt(&gate, &fabric, &units, Turn::Fresh(PEER), Hop::Recorded, Nanos(0), &mut leg)
        else {
            panic!("a fan leg did not stage on the fan's own credit")
        };
        waits.push(wait);
        assert_eq!(refused.get(), 0, "the leg's first attempt was refused");
        // A second leg to the same peer is refused the fan's credit, and
        // the general path has none left.
        let mut again = Staging::FanLeg { fan: &fan, cmd: 2, first: true, legs: &mut legs };
        for tries in 1..=2 {
            let retried = attempt(
                &gate,
                &fabric,
                &units,
                Turn::Fresh(PEER),
                Hop::Recorded,
                Nanos(0),
                &mut again,
            );
            assert!(matches!(retried, Attempt::Paced), "try {tries} of a refused leg staged");
            assert_eq!(refused.get(), 1, "try {tries}: a leg tries the fan's credit once");
        }
        fabric.borrow_mut().flush();
        let (keys, legs_read) = peer_reads(&mut peer);
        assert_eq!((keys.len(), legs_read), (4, 1), "three point ops and one leg");
        each_key_names_its_holder(&gate, &keys);
    }

    /// A leg the fan refuses stages on the general path in the same
    /// attempt (ADR-0192 D3), while the general window holds a credit for
    /// it. After one point op and the fan's first leg, a second leg to the
    /// same peer is refused the fan's credit, once, and goes out as a
    /// general op: the peer reads two legs. That spends the window, and a
    /// third leg parks, however often it tries.
    #[test]
    fn a_refused_leg_stages_on_the_general_path() {
        let gate = gate();
        let units = gate.borrow().units(8).expect("a task's units");
        let (fabric, mut reserve, mut peer) = two_cells();
        let refused = Cell::new(0);
        let Attempt::Sent(first) = point(&gate, &fabric, &units) else {
            panic!("a point op did not stage inside the general window")
        };
        let mut waits = vec![first];
        let fan = PubFanArgv::new(b"chan", b"payload", None);
        let mut legs = FanLegs::open(&mut reserve, &refused);
        for (leg, refusals) in [("the fan's first leg", 0), ("a second leg to its peer", 1)] {
            let mut stage = Staging::FanLeg { fan: &fan, cmd: 2, first: true, legs: &mut legs };
            let staged = attempt(
                &gate,
                &fabric,
                &units,
                Turn::Fresh(PEER),
                Hop::Recorded,
                Nanos(0),
                &mut stage,
            );
            let Attempt::Sent(wait) = staged else { panic!("{leg} did not stage") };
            waits.push(wait);
            assert_eq!(refused.get(), refusals, "{leg}: the legs the fan has refused");
        }
        let mut third = Staging::FanLeg { fan: &fan, cmd: 2, first: true, legs: &mut legs };
        for tries in 1..=2 {
            let parked = attempt(
                &gate,
                &fabric,
                &units,
                Turn::Fresh(PEER),
                Hop::Recorded,
                Nanos(0),
                &mut third,
            );
            assert!(matches!(parked, Attempt::Paced), "try {tries} of a third leg staged");
            assert_eq!(refused.get(), 2, "try {tries}: a leg tries the fan's credit once");
        }
        fabric.borrow_mut().flush();
        let (keys, legs_read) = peer_reads(&mut peer);
        assert_eq!((keys.len(), legs_read), (3, 2), "one point op and two legs");
        each_key_names_its_holder(&gate, &keys);
    }

    /// One plane of a two-cell node on [`MESH`].
    fn plane(cell: u16, fabric: CellFabric) -> ServerPlane<NoopObserver> {
        plane_of(2, cell, fabric)
    }

    /// One plane of a node of `cells` on [`MESH`].
    fn plane_of(cells: u16, cell: u16, fabric: CellFabric) -> ServerPlane<NoopObserver> {
        seeded(cells, cell, fabric, Vec::new())
    }

    /// One plane of a node of `cells` whose keyspace holds `specs`.
    fn seeded(
        cells: u16,
        cell: u16,
        fabric: CellFabric,
        specs: Vec<NsSpec>,
    ) -> ServerPlane<NoopObserver> {
        let (node, admission) = NodeInfo::try_default().expect("fixture cache allocation");
        let seed = KeyspaceSeed::Uncataloged { cfg: StoreConfig::default(), specs };
        let (plane, _serve_mark, _timer_set, _executor) = ServerPlane::new(
            CellId(cell),
            cells,
            -1,
            seed,
            fabric,
            Rc::new(node),
            admission,
            NoopObserver,
            false,
        )
        .expect("a test plane");
        plane
    }

    /// The arm each of the four sends stages by. Inside the general
    /// window each of the three point sends stages. At its end
    /// `try_send_apply` answers `NoCredit` and `send_apply` and
    /// `send_apply_ns` park on the peer's credit, the fan's one left free,
    /// and `send_fan_leg` stages on it at its first poll. The peer reads
    /// two applies, an apply-ns and the leg, each under its holder's key.
    #[test]
    fn each_send_stages_by_its_arm() {
        let mut cells = Mesh::new(2, MESH).into_iter();
        let origin = plane(0, cells.next().expect("cell 0"));
        let peer = plane(1, cells.next().expect("cell 1"));
        let shared = &origin.shared;
        let units = shared.gate.borrow().units(8).expect("a task's units");
        let mut cx = Context::from_waker(Waker::noop());
        let (client, resp2, ns) = (ApplyOrigin::Client, Protocol::Resp2, NsId(16));
        let set: [&[u8]; 3] = [b"SET", b"k", b"v"];
        let first = try_send_apply(shared, &units, PEER.into(), client, resp2, 0, &set, None);
        assert!(matches!(first, SendNow::Sent(_)), "try_send_apply inside the window");
        let second =
            pin!(send_apply(shared, &units, PEER.into(), client, resp2, 0, &set)).poll(&mut cx);
        assert!(matches!(second, Poll::Ready(Ok(_))), "send_apply inside the window");
        let third = pin!(send_apply_ns(
            shared,
            &units,
            (PEER.into(), Pace::First),
            client,
            resp2,
            ns,
            &set
        ))
        .poll(&mut cx);
        assert!(matches!(third, Poll::Ready(Ok(_))), "send_apply_ns inside the window");
        let refused = try_send_apply(shared, &units, PEER.into(), client, resp2, 0, &set, None);
        assert!(matches!(refused, SendNow::NoCredit), "try_send_apply took the fan's credit");
        let mut apply = pin!(send_apply(shared, &units, PEER.into(), client, resp2, 0, &set));
        assert!(apply.as_mut().poll(&mut cx).is_pending(), "send_apply took the fan's credit");
        let mut apply_ns = pin!(send_apply_ns(
            shared,
            &units,
            (PEER.into(), Pace::First),
            client,
            resp2,
            ns,
            &set
        ));
        assert!(apply_ns.as_mut().poll(&mut cx).is_pending(), "send_apply_ns took it");
        let mut reserve = shared.fan_reserve.take().expect("the cell's fan reserve");
        let legs_refused = &shared.node.fabric_reserve_refused_cell;
        let mut legs = FanLegs::open(&mut reserve, legs_refused);
        let leg = pin!(send_fan_leg(shared, &units, &mut legs, PEER, b"chan", b"payload", None))
            .poll(&mut cx);
        assert!(matches!(leg, Poll::Ready(Ok(()))), "a fan leg waited for a general credit");
        assert_eq!(legs_refused.get(), 0, "the leg was refused the fan's credit");
        shared.fabric.borrow_mut().flush();
        let (mut keys, mut read) = (Vec::new(), Vec::new());
        peer.shared.fabric.borrow_mut().drain(16, |_, op, _| match op {
            Op::Apply { token, args, .. } => {
                let leg = args.iter().next() == Some(b"INF.PUBFAN");
                read.push(if leg { "leg" } else { "apply" });
                keys.push(token);
            }
            Op::ApplyNs { token, .. } => {
                read.push("apply-ns");
                keys.push(token);
            }
            _ => panic!("the peer read an op no send staged"),
        });
        assert_eq!(read, ["apply", "apply", "apply-ns", "leg"]);
        each_key_names_its_holder(&shared.gate, &keys);
        // The pair's FIFO (ADR-0212 D7): the first parked send holds its
        // head, the second waits behind it.
        let woken = shared.pair_lists.wake_line_for_test(PEER, Line::Fifo);
        assert_eq!(woken, (1, 1), "the first parked send is the head, the second is behind it");
    }

    /// Whether its task was woken since it was last asked.
    #[derive(Default)]
    struct Woken(AtomicBool);

    impl Woken {
        fn take(&self) -> bool {
            self.0.swap(false, Ordering::Relaxed)
        }
    }

    impl std::task::Wake for Woken {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    /// Two blob writes and a small command wait. Two replies make room for one
    /// blob write, whose leaving promotes the other; that one is refused by its
    /// line's share, and hands the turn to the small command: with nothing else
    /// answered, no other wake would come but the blob write's own reply.
    #[test]
    fn a_head_refused_at_its_turn_hands_it_to_another_line() {
        let mut cells = Mesh::new(2, MESH);
        let mut peer = Owner { fabric: cells.pop().expect("cell 1"), owed: Vec::new() };
        let origin = plane(0, cells.pop().expect("cell 0"));
        let shared = &origin.shared;
        let units = shared.gate.borrow().units(8).expect("a task's units");
        // Two of these pass the blob writes' share of the pair's bytes.
        let value = vec![b'b'; 9 << 20];
        let (small, blob) = ([&b"SET"[..], b"k", b"v"], [&b"SET"[..], b"b", &value]);
        let send = |argv, pace| {
            let (client, resp2) = (ApplyOrigin::Client, Protocol::Resp2);
            send_apply_ns(shared, &units, (PEER.into(), pace), client, resp2, NsId(16), argv)
        };
        let flags: [Arc<Woken>; 3] = core::array::from_fn(|_| Arc::default());
        let wakers = flags.each_ref().map(|flag| Waker::from(Arc::clone(flag)));
        let woken = || flags.each_ref().map(|flag| flag.take());
        for _ in 0..3 {
            let sent = pin!(send(&small, Pace::First)).poll(&mut Context::from_waker(&wakers[0]));
            assert!(matches!(sent, Poll::Ready(Ok(_))), "inside the window");
        }
        let mut first = pin!(send(&blob, Pace::Blob));
        let mut second = pin!(send(&blob, Pace::Blob));
        let mut third = pin!(send(&small, Pace::First));
        assert!(first.as_mut().poll(&mut Context::from_waker(&wakers[0])).is_pending());
        assert!(second.as_mut().poll(&mut Context::from_waker(&wakers[1])).is_pending());
        assert!(third.as_mut().poll(&mut Context::from_waker(&wakers[2])).is_pending());
        peer.answer(shared, |n| n < 2);
        assert_eq!(woken(), [true, false, false], "the oldest waiter alone");
        let sent = first.as_mut().poll(&mut Context::from_waker(&wakers[0]));
        assert!(matches!(sent, Poll::Ready(Ok(_))), "a blob write with its line's share free");
        assert_eq!(woken(), [false, true, false], "its leaving promotes the next of its line");
        assert!(second.as_mut().poll(&mut Context::from_waker(&wakers[1])).is_pending());
        assert_eq!(woken(), [false, false, true], "head-kept-the-turn");
        let sent = third.as_mut().poll(&mut Context::from_waker(&wakers[2]));
        assert!(matches!(sent, Poll::Ready(Ok(_))), "a small command with a credit free");
    }

    /// A row that stores its second argument whole and may need no old value.
    fn stores_its_second() -> &'static inf_wire::CommandMeta {
        let mut rows = inf_wire::COMMANDS.iter();
        let stores = |row: &&inf_wire::CommandMeta| {
            matches!(row.value, inf_wire::ValueSpec::Whole(2))
                && !row.reads.of_value(&[b"C", b"k", b"v"])
        };
        rows.find(stores).expect("a row that stores a value")
    }

    /// A command follows its connection's own ops at its owner, and no op the
    /// connection has out at another cell, whose reply says nothing of this
    /// pair (ADR-0255 D3). The half is asked of it only where it follows.
    #[test]
    fn a_command_follows_its_own_at_its_owner_alone() {
        let mut cells = Mesh::new(3, MESH).into_iter();
        let origin = plane_of(3, 0, cells.next().expect("cell 0"));
        let shared = &origin.shared;
        let units = shared.gate.borrow().units(8).expect("a task's units");
        let mut cx = Context::from_waker(Waker::noop());
        let small: [&[u8]; 3] = [b"SET", b"k", b"v"];
        let blob: [&[u8]; 3] = [b"SET", b"k", &[b'b'; 5_000]];
        let meta = stores_its_second();
        let blobs = inf_store::BlobConfig { threshold_bytes: 4_096, max_bytes: 1 << 20 };
        let tiered = Some(TieredNs::for_test(NsId(16), &blobs));
        let asks = |window: &Window<'_>, argv: &[&[u8]]| {
            pace::to_owner(&shared.fabric, window, PEER, tiered, (meta, argv))
        };
        let mut send = |to: CellId| {
            let (client, resp2) = (ApplyOrigin::Client, Protocol::Resp2);
            let sent = pin!(send_apply_ns(
                shared,
                &units,
                (to.into(), Pace::First),
                client,
                resp2,
                NsId(16),
                &small
            ))
            .poll(&mut cx);
            let Poll::Ready(Ok(waiter)) = sent else { panic!("inside the window") };
            waiter
        };
        let mut elsewhere = Window::for_test();
        elsewhere
            .push_back(PendingReply::Remote { waiter: send(CellId(2)), proto: Protocol::Resp2 });
        assert_eq!(asks(&elsewhere, &blob), Some(Pace::Blob), "nothing out at this owner");
        let mut here = Window::for_test();
        here.push_back(PendingReply::Remote { waiter: send(PEER), proto: Protocol::Resp2 });
        assert_eq!(asks(&here, &blob), Some(Pace::BlobFollower), "one out at this owner");
        // Of the three general credits two are out: not more than half is free.
        let other = send(PEER);
        assert!(!shared.fabric.borrow().half_free(PEER));
        assert_eq!(asks(&elsewhere, &small), Some(Pace::First), "followed-another-cells");
        assert_eq!(asks(&elsewhere, &blob), Some(Pace::Blob), "followed-another-cells");
        assert_eq!(asks(&here, &small), None, "it waits for its connection's reply");
        assert_eq!(asks(&here, &blob), None, "it waits for its connection's reply");
        // The op at this owner stands behind one at another cell.
        elsewhere.grant_for_test();
        elsewhere.push_back(PendingReply::Remote { waiter: other, proto: Protocol::Resp2 });
        assert_eq!(asks(&elsewhere, &small), None, "front-alone-asked");
        assert_eq!(asks(&elsewhere, &blob), None, "front-alone-asked");
    }

    /// Whatever kind of reply a connection is owed, an op of it that is out is
    /// out: what is behind it follows, or is held (ADR-0255 D3). A publish
    /// counts either way it is counted, by its channel's cell or by legs.
    #[test]
    fn a_window_knows_every_kind_of_op_it_has_out() {
        let mut cells = Mesh::new(2, MeshConfig { ring_capacity: 64, data_credits: 16, ..MESH });
        let mut peer = Owner { fabric: cells.pop().expect("cell 1"), owed: Vec::new() };
        let origin = plane(0, cells.pop().expect("cell 0"));
        let shared = &origin.shared;
        let units = shared.gate.borrow().units(8).expect("a task's units");
        let (client, resp2) = (ApplyOrigin::Client, Protocol::Resp2);
        let sent = || {
            let argv: [&[u8]; 3] = [b"SET", b"k", b"v"];
            let to = (PEER.into(), Pace::First);
            let send = pin!(send_apply_ns(shared, &units, to, client, resp2, NsId(16), &argv));
            let Poll::Ready(Ok(waiter)) = send.poll(&mut Context::from_waker(Waker::noop())) else {
                panic!("inside the window")
            };
            waiter
        };
        let receiver = || ReplyGrant::unlinked(Wants::ONE).legs();
        let counted = |waiter| {
            let mut legs = CountedLegs::new(0, resp2, receiver());
            legs.push(waiter);
            legs
        };
        let all_ok = |waiter| {
            let mut legs = AllOkLegs::new(resp2, receiver());
            legs.push(waiter);
            legs
        };
        let gathered = |waiter| {
            let mut legs = GatherLegs::new(resp2, receiver());
            legs.push(GatherPart::Wait(waiter));
            legs
        };
        #[cfg(feature = "doc")]
        let json = |waiters: Vec<_>| {
            let limit = shared.store.borrow_mut().db_mut(0).doc_reply_limit();
            let plan = remote_plan(waiters.len());
            let gather = test_support::in_flight(shared, resp2, plan, limit, waiters);
            PendingReply::JsonGather(Box::new(gather))
        };
        let count = |count| PendingReply::Published { count, sequence: 1 };
        let kinds = [
            ("remote", PendingReply::Remote { waiter: sent(), proto: resp2 }),
            ("published there", count(PublishCount::Remote { waiter: sent(), proto: resp2 })),
            ("published by legs", count(PublishCount::Local(counted(sent())))),
            ("counted", PendingReply::Counted(counted(sent()))),
            ("all ok", PendingReply::AllOk(all_ok(sent()))),
            ("gathered", PendingReply::Gather(gathered(sent()))),
            #[cfg(feature = "doc")]
            ("gathered of documents", json(vec![sent(), sent()])),
        ];
        let windows = kinds.map(|(kind, reply)| {
            let mut window = Window::for_test();
            window.push_back(reply);
            (kind, window)
        });
        let out = |window: &Window<'_>| {
            let fabric = shared.fabric.borrow();
            (window.unreplied(&fabric), window.unreplied_at(&fabric, PEER))
        };
        for (kind, window) in &windows {
            assert_eq!(out(window), (true, true), "op-out-unseen: {kind}");
        }
        peer.answer(shared, |_| true);
        for (kind, window) in &windows {
            assert_eq!(out(window), (false, false), "answered-op-still-out: {kind}");
        }
        let reply = || error_reply(shared, resp2, "ERR a reply");
        let of_no_op =
            [PendingReply::Done(reply()), PendingReply::Durable { seq: 1, reply: reply() }];
        for reply in of_no_op {
            let mut window = Window::for_test();
            window.push_back(reply);
            assert_eq!(out(&window), (false, false), "an executed command has no op out");
        }
    }

    /// Behind an op of its connection, at whichever peer, a command to more than one cell is held
    /// where the namespace has extents, and goes beside the op where it has none (ADR-0255 D3).
    #[test]
    fn a_command_to_every_cell_is_held_in_a_namespace_of_extents_alone() {
        let (extents, none) = (NsId(16), NsId(17));
        let flat = NsSpec { name: b"flat".to_vec(), tier: None, ..tiered_spec(none) };
        let mut cells = Mesh::new(3, MeshConfig { ring_capacity: 64, data_credits: 16, ..MESH });
        let (last, _peers) = (CellId(2), cells.split_off(1));
        let origin = seeded(3, 0, cells.pop().expect("cell 0"), vec![tiered_spec(extents), flat]);
        let shared = &origin.shared;
        let units = shared.gate.borrow().units(8).expect("a task's units");
        let mut cx = Context::from_waker(Waker::noop());
        let (conn, from, resp2) = (ConnKey::unpack(0), ExecOrigin::Conn(0, 0), Protocol::Resp2);
        let keys = [CellId(0), last].map(|cell| {
            let owned =
                |key: &String| shared.router.cell_of(SlotRouter::slot_of(key.as_bytes())) == cell;
            (0..64u32).map(|n| n.to_string()).find(owned).expect("a key of the cell")
        });
        let set: [&[u8]; 3] = [b"SET", keys[1].as_bytes(), b"v"];
        let commands: &[&[&[u8]]] = &[
            &[b"DBSIZE"],
            &[b"KEYS", b"*"],
            #[cfg(feature = "doc")]
            &[b"JSON.MGET", keys[0].as_bytes(), keys[1].as_bytes(), b"$"],
        ];
        for &argv in commands {
            let name = core::str::from_utf8(argv[0]).expect("a name");
            let row = |row: &&inf_wire::CommandMeta| row.name.eq_ignore_ascii_case(name);
            let meta = inf_wire::COMMANDS.iter().find(row).expect("a row");
            for (ns, held) in [(extents, true), (none, false)] {
                let to = (last.into(), Pace::First);
                let send = send_apply_ns(shared, &units, to, ApplyOrigin::Client, resp2, ns, &set);
                let Poll::Ready(Ok(waiter)) = pin!(send).poll(&mut cx) else {
                    panic!("inside the window")
                };
                let mut window = Window::for_test();
                window.push_back(PendingReply::Remote { waiter, proto: resp2 });
                window.grant_for_test();
                let answered = {
                    let window = &mut window;
                    pin!(dispatch_ns(
                        shared, &units, conn, from, meta, argv, resp2, 1, 0, ns, window
                    ))
                    .poll(&mut cx)
                };
                let was_held = matches!(answered, Poll::Ready(Dispatched::Held));
                assert_eq!(was_held, held, "held-by-the-namespace: {name}, extents {held}");
            }
        }
    }

    /// Beside a waiter a command is asked whether it follows, also where more
    /// than half is free: one that follows nothing keeps its place in the line
    /// when the half is taken before its turn.
    #[test]
    fn a_first_command_beside_a_waiter_goes_as_a_first() {
        let mut cells = Mesh::new(2, MESH);
        let _peer = cells.pop().expect("cell 1");
        let origin = plane(0, cells.pop().expect("cell 0"));
        let shared = &origin.shared;
        let units = shared.gate.borrow().units(8).expect("a task's units");
        let mut cx = Context::from_waker(Waker::noop());
        // Two of these pass the blob writes' share of the pair's bytes.
        let value = vec![b'b'; 9 << 20];
        let blob: [&[u8]; 3] = [b"SET", b"b", &value];
        let send = || {
            let to = (PEER.into(), Pace::Blob);
            let (client, resp2) = (ApplyOrigin::Client, Protocol::Resp2);
            send_apply_ns(shared, &units, to, client, resp2, NsId(16), &blob)
        };
        assert!(matches!(pin!(send()).poll(&mut cx), Poll::Ready(Ok(_))), "the share is free");
        let mut waits = pin!(send());
        assert!(waits.as_mut().poll(&mut cx).is_pending(), "the share is taken");
        assert!(shared.fabric.borrow().half_free(PEER));
        let blobs = inf_store::BlobConfig { threshold_bytes: 4_096, max_bytes: 16 << 20 };
        let tiered = Some(TieredNs::for_test(NsId(16), &blobs));
        let small: [&[u8]; 3] = [b"SET", b"k", b"v"];
        let meta = stores_its_second();
        let window = Window::for_test();
        let pace = pace::to_owner(&shared.fabric, &window, PEER, tiered, (meta, &small));
        assert_eq!(pace, Some(Pace::First), "taken for a follower");
    }

    /// A tiered namespace, as a seed holds it.
    fn tiered_spec(id: NsId) -> NsSpec {
        NsSpec {
            id,
            name: b"tiered".to_vec(),
            mode: NsMode::Durable,
            fsync: Some(FsyncClass::Everysec),
            policy: None,
            maxmemory: None,
            tier: Some(TierSpec::for_budget(4 << 20)),
            path_entries_max: None,
        }
    }

    /// A follower joins its line with more than half free, behind two sends
    /// that take the half before its turn. It leaves the line unsent, its
    /// command stays with its connection, and goes at the next reply.
    #[test]
    fn a_follower_past_the_half_at_its_turn_goes_back_to_its_connection() {
        const NS: NsId = NsId(16);
        let mut cells = Mesh::new(2, MeshConfig { ring_capacity: 32, data_credits: 8, ..MESH });
        let mut peer = Owner { fabric: cells.pop().expect("cell 1"), owed: Vec::new() };
        let origin = seeded(2, 0, cells.pop().expect("cell 0"), vec![tiered_spec(NS)]);
        let shared = &origin.shared;
        let units = shared.gate.borrow().units(8).expect("a task's units");
        let mut cx = Context::from_waker(Waker::noop());
        let (client, resp2) = (ApplyOrigin::Client, Protocol::Resp2);
        // Two of these pass one side's share of the pair's bytes.
        let value = vec![b'b'; 9 << 20];
        let (small, large) = ([&b"SET"[..], b"k", b"v"], [&b"SET"[..], b"b", &value]);
        let send = |argv, pace| {
            send_apply_ns(shared, &units, (PEER.into(), pace), client, resp2, NS, argv)
        };
        let sent = |argv, pace| match pin!(send(argv, pace))
            .poll(&mut Context::from_waker(Waker::noop()))
        {
            Poll::Ready(Ok(waiter)) => waiter,
            _ => panic!("inside the window"),
        };
        let _blob = sent(&large, Pace::Blob);
        let _other = sent(&large, Pace::First);
        let mut window = Window::for_test();
        window.push_back(PendingReply::Remote { waiter: sent(&small, Pace::First), proto: resp2 });
        let mut listed = pin!(send(&large, Pace::Blob));
        let mut ahead = [pin!(send(&large, Pace::First)), pin!(send(&small, Pace::First))];
        assert!(listed.as_mut().poll(&mut cx).is_pending(), "its share is taken");
        assert!(ahead.iter_mut().all(|send| send.as_mut().poll(&mut cx).is_pending()));
        let owned = |n: &u32| {
            let key = n.to_string();
            shared.router.cell_of(SlotRouter::slot_of(key.as_bytes())) == PEER
        };
        let key = (0..64u32).find(owned).expect("a key of the peer").to_string();
        let argv: [&[u8]; 3] = [b"SET", key.as_bytes(), b"v"];
        let (conn, from) = (ConnKey::unpack(0), ExecOrigin::Conn(0, 0));
        let meta = stores_its_second();
        window.grant_for_test();
        {
            let mut follower = pin!(dispatch_ns(
                shared,
                &units,
                conn,
                from,
                meta,
                &argv,
                resp2,
                1,
                0,
                NS,
                &mut window
            ));
            assert!(follower.as_mut().poll(&mut cx).is_pending(), "it waits in the line");
            peer.answer(shared, |n| n == 1);
            for send in &mut ahead {
                assert!(matches!(send.as_mut().poll(&mut cx), Poll::Ready(Ok(_))), "its turn");
            }
            assert!(!shared.fabric.borrow().half_free(PEER), "VACUOUS: the half is free");
            let held = follower.as_mut().poll(&mut cx);
            assert!(matches!(held, Poll::Ready(Dispatched::Held)), "follower-left-its-connection");
        }
        assert_eq!(window.len(), 1, "it is owed no reply");
        peer.answer(shared, |_| true);
        assert!(matches!(listed.as_mut().poll(&mut cx), Poll::Ready(Ok(_))), "the list's turn");
        let sent = pin!(dispatch_ns(
            shared,
            &units,
            conn,
            from,
            meta,
            &argv,
            resp2,
            1,
            0,
            NS,
            &mut window
        ))
        .poll(&mut cx);
        assert!(matches!(sent, Poll::Ready(Dispatched::Done)));
        assert_eq!(window.len(), 2, "it was sent at last");
    }

    /// With more than half free and nobody waiting a command goes as a follower
    /// unasked. One whose bytes do not fit then, and whose turn comes with the
    /// half taken, follows nothing here: its connection's one op is out at
    /// another cell. It goes as what it is, and waits for no reply of that cell
    /// (ADR-0255 D3).
    #[test]
    fn a_command_taken_for_a_follower_waits_for_no_other_cells_reply() {
        const NS: NsId = NsId(16);
        let mut cells = Mesh::new(3, MeshConfig { ring_capacity: 32, data_credits: 8, ..MESH });
        let _third = cells.pop().expect("cell 2");
        let mut peer = Owner { fabric: cells.pop().expect("cell 1"), owed: Vec::new() };
        let origin = seeded(3, 0, cells.pop().expect("cell 0"), vec![tiered_spec(NS)]);
        let shared = &origin.shared;
        let units = shared.gate.borrow().units(8).expect("a task's units");
        let mut cx = Context::from_waker(Waker::noop());
        let (client, resp2) = (ApplyOrigin::Client, Protocol::Resp2);
        let (small, blob) = ([&b"SET"[..], b"k", b"v"], [&b"SET"[..], b"b", &[b'b'; 5_000]]);
        let sent = |argv: &[&[u8]], to: CellId, pace| {
            let send =
                pin!(send_apply_ns(shared, &units, (to.into(), pace), client, resp2, NS, argv))
                    .poll(&mut Context::from_waker(Waker::noop()));
            let Poll::Ready(Ok(waiter)) = send else { panic!("inside the window") };
            waiter
        };
        // Beside this one and a small one a frame of its size does not fit,
        // and each of the blob writes does.
        let frame_bytes_max = inf_wire::ParserLimits::default().max_frame_bytes;
        let share = crate::limits::frame_bytes_max(frame_bytes_max);
        let large = usize::try_from(share).expect("a length") - 1_024;
        let value = vec![b'v'; large];
        let _ahead = sent(&[b"SET", b"k", &value], PEER, Pace::First);
        let _also = sent(&[b"SET", b"k", &value[..8_192]], PEER, Pace::First);
        let mut window = Window::for_test();
        let elsewhere = sent(&small, CellId(2), Pace::First);
        window.push_back(PendingReply::Remote { waiter: elsewhere, proto: resp2 });
        let owned = |tag: &u32| {
            let key = format!("{{{tag}}}");
            shared.router.cell_of(SlotRouter::slot_of(key.as_bytes())) == PEER
        };
        let mut key = format!("{{{}}}", (0..64u32).find(owned).expect("a tag of the peer"));
        key.extend(core::iter::repeat_n('k', large));
        // A row of a key alone that needs no value of it and writes none.
        let of_a_key = |row: &&inf_wire::CommandMeta| {
            let argv: [&[u8]; 2] = [row.name.as_bytes(), key.as_bytes()];
            inf_wire::arity_ok(row, argv.len())
                && extract_keys_slices(row, &argv)[..] == argv[1..]
                && !row.reads.of_value(&argv)
                && matches!(row.value, inf_wire::ValueSpec::None)
        };
        let meta = inf_wire::COMMANDS.iter().find(of_a_key).expect("a row");
        let argv: [&[u8]; 2] = [meta.name.as_bytes(), key.as_bytes()];
        window.grant_for_test();
        assert!(shared.fabric.borrow().clear_toward(PEER), "VACUOUS: it is asked");
        {
            let (conn, from) = (ConnKey::unpack(0), ExecOrigin::Conn(0, 0));
            let window = &mut window;
            let mut taken =
                pin!(dispatch_ns(shared, &units, conn, from, meta, &argv, resp2, 1, 0, NS, window));
            assert!(taken.as_mut().poll(&mut cx).is_pending(), "its bytes do not fit");
            let _blobs = [(); 3].map(|()| sent(&blob, PEER, Pace::Blob));
            peer.answer(shared, |n| n == 1);
            assert!(!shared.fabric.borrow().half_free(PEER), "VACUOUS: the half is free");
            // Woken as a follower past the half, it is asked, and waits as a
            // first command.
            assert!(taken.as_mut().poll(&mut cx).is_pending(), "held-for-another-cells-reply");
            peer.answer(shared, |n| n == 0);
            let sent = taken.as_mut().poll(&mut cx);
            assert!(matches!(sent, Poll::Ready(Dispatched::Done)), "held-for-another-cells-reply");
        }
        assert_eq!(window.len(), 2, "it was sent, the other cell's reply still owed");
    }

    /// The other end of the pair: what it read and has not answered.
    struct Owner {
        fabric: CellFabric,
        owed: Vec<FabricToken>,
    }

    impl Owner {
        /// Reads what was sent and answers the ops that `which` names, by
        /// their order among those it owes; the origin settles them.
        fn answer(
            &mut self,
            shared: &Shared<NoopObserver, inf_log::fs::StdSegmentFs>,
            which: impl Fn(usize) -> bool,
        ) {
            let Owner { fabric, owed } = self;
            shared.fabric.borrow_mut().flush();
            fabric.drain(64, |_, op| {
                let Op::ApplyNs { token, .. } = op else { panic!("an op no send staged") };
                owed.push(token);
            });
            let mut at = 0;
            owed.retain(|&token| {
                let answers = which(at);
                at += 1;
                if answers {
                    fabric.reply(CellId(0), token, &Outcome::Ok);
                }
                !answers
            });
            fabric.flush();
            shared.fabric.borrow_mut().drain(64, |_, _, _| {});
            wake_pairs(shared);
        }
    }

    /// A stage that unwinds stops the process inside `attempt` (ADR-0026
    /// D3): no destructor of the attempt's frame runs, the permit's among
    /// them. The test runs its own binary on itself, the child making one
    /// attempt at a point op while the fabric is borrowed, so the stage's
    /// own borrow panics. The child's panic hook prints one marker line per
    /// panic with the panic's file, and the parent reads that one marker,
    /// at this file (the stage's borrow), and the child killed by
    /// `SIGABRT`. A stage whose unwind passes `attempt` fails the child's
    /// test instead, which exits 101; one whose unwind reaches a destructor
    /// that panics also dies by `SIGABRT`, of its second panic, which is
    /// why the markers are counted.
    #[test]
    #[allow(clippy::disallowed_methods, reason = "test-only: the child reads its role")]
    #[cfg(unix)]
    #[cfg_attr(miri, ignore = "the test spawns a process, which Miri does not")]
    fn a_stage_that_unwinds_stops_the_process() {
        use std::os::unix::process::ExitStatusExt;

        const CHILD: &str = "INF_STAGE_UNWIND_CHILD";
        const NAME: &str = "plane::ns_ddl::tests::a_stage_that_unwinds_stops_the_process";
        /// The child's hook prints it, then the panic's file, once a panic.
        const MARK: &str = "INF-STAGE-UNWIND-PANIC at";
        /// `SIGABRT`'s number on every supported host.
        const SIGABRT: i32 = 6;
        if std::env::var(CHILD).is_ok() {
            std::panic::set_hook(Box::new(|info| {
                let file = info.location().map_or("<no location>", |at| at.file());
                eprintln!("{MARK} {file}: {info}");
            }));
            let gate = gate();
            let units = gate.borrow().units(1).expect("a task's unit");
            let (fabric, _reserve, _peer) = two_cells();
            let _held = fabric.borrow_mut();
            // The attempt does not return: its stage's unwind stops the child.
            drop(point(&gate, &fabric, &units));
            return;
        }
        let exe = std::env::current_exe().expect("the test binary's path");
        let output = std::process::Command::new(exe)
            .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
            .env(CHILD, "stage")
            .output()
            .expect("the child test runs");
        let stderr = String::from_utf8_lossy(&output.stderr);
        let panics: Vec<&str> = stderr.lines().filter_map(|line| line.strip_prefix(MARK)).collect();
        assert_eq!(
            panics.len(),
            1,
            "the child panicked again after its stage, in a destructor its unwind ran: {stderr}"
        );
        assert!(
            panics[0].trim_start().starts_with(file!()),
            "the child's one panic is not its stage's borrow in this file: {stderr}"
        );
        assert_eq!(
            output.status.signal(),
            Some(SIGABRT),
            "the stage's child exited {:?}, not by SIGABRT",
            output.status
        );
    }
}
