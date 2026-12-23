//! The plane's checked mesh and its two credit paths (ADR-0192).
//!
//! A reply the plane defers past the drain pass that read its op, the owner
//! pump's answer to a remote `PUBLISH`, waits on the fan legs it sends to
//! the peers. Were those legs to draw from the credits every other send
//! draws from, two cells publishing to each other's channels could hold
//! every credit of both directions in unanswered `INF.PUB`s, each pump
//! waiting for a credit only the other pump's reply returns. So the plane
//! spends a cell's credits toward a peer through two paths only: a general
//! send stages only while at least one credit toward its peer stays free
//! after it, and the pump's fan legs may take that last one, at most one in
//! flight toward each peer. A leg never waits, and the pump's reply waits
//! only on acks each peer sends at its drain. [`PlaneFabric`] is the one
//! holder of the cell's `CellFabric` and has no other path to its `send`.
//!
//! Beside the credits, each directed pair keeps an account of bytes
//! (ADR-0212 D7), [`PairBytes`]: every data op is charged its encoded
//! frame, [`PairCharge`], in the step that spends its data credit, and the
//! charge returns when the op's first outcome drains at this cell. A general
//! op fits while the pair's general bytes and its frame fit `k × Fmax`, or
//! while the pair's general lane holds none, a fan leg in flight or not,
//! so every frame is attainable; sends that do not fit wait in the pair's
//! FIFO, which grants its oldest waiter alone, so a later small frame never
//! passes an older large one. A fan leg is charged to the pair's fan lane,
//! one leg whatever its size, and never waits on bytes a general op holds:
//! ADR-0192 D2's argument, for bytes.
//!
//! Every mesh the plane runs on is checked once, by [`checked_mesh_config`]:
//! the shipped binary's mesh and every simulator mesh are `const`s through
//! it, so a refused pair fails the build, and a mesh sized by a flag is
//! refused at the flag before any cell exists. The check keeps no copy of
//! the fabric's ring relation: it reads
//! [`MeshConfig::has_reply_headroom`], the relation's one statement.

use core::cell::Cell;
use core::fmt;

use std::rc::Rc;

use inf_fabric::{
    ApplyArgs, CellFabric, FabricStats, FabricToken, LaneNumber, MeshConfig, Op, Outcome,
    ProgressToken, SendError, encoded_len,
};
use inf_foundation::bounded::{Admission, CapCensus, CapError, CappedMap, MapBuilt, MapRetired};
use inf_foundation::{CellId, KeySlot};
use inf_runtime::GateWait;
use inf_store::SlotRouter;

use super::stream_budget::{EntryIndex, EntryTaken, OwedStep};
use super::{ConnKey, OwnedOutcome};
use crate::limits::{
    FABRIC_CREDITS_PER_PEER_MAX, FAN_RESERVE_PER_PEER, PAIR_BYTES_FRAMES, frame_bytes_max,
    pair_charges, step_routes,
};

/// Why a mesh the plane would run on was refused; each variant names the
/// numbers it refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MeshConfigRefused {
    /// No general window: every credit toward a peer would be the publish
    /// fan's reserve or less.
    BelowFanReserve { data_credits: u32, floor: u32 },
    /// More credits than a peer's parked work is sized for (ADR-0177 D6):
    /// [`FABRIC_CREDITS_PER_PEER_MAX`](crate::limits::FABRIC_CREDITS_PER_PEER_MAX).
    AboveCeiling { data_credits: u32, ceiling: u32 },
    /// The fabric's rings are power-of-two sized.
    RingNotPowerOfTwo { ring_capacity: usize },
    /// The ring cannot hold the peer's replies beside this side's frames
    /// and progress requests, or the mesh reserves no progress credit.
    NoReplyHeadroom { ring_capacity: usize, data_credits: u32, progress_credits: u32 },
}

impl fmt::Display for MeshConfigRefused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            MeshConfigRefused::BelowFanReserve { data_credits, floor } => write!(
                f,
                "data_credits {data_credits} leaves no general window beside the publish fan's \
                 reserved credit: at least {floor}"
            ),
            MeshConfigRefused::AboveCeiling { data_credits, ceiling } => write!(
                f,
                "data_credits {data_credits} passes the {ceiling} credits a peer's parked work is \
                 sized for"
            ),
            MeshConfigRefused::RingNotPowerOfTwo { ring_capacity } => {
                write!(f, "ring_capacity {ring_capacity} is not a power of two")
            }
            // No bound is printed: a figure computed here would be a second
            // statement of the fabric's ring relation, and the message would
            // name a refused count as the bound once the relation moves
            // (ADR-0192 D5). The function named is the relation.
            MeshConfigRefused::NoReplyHeadroom {
                ring_capacity,
                data_credits,
                progress_credits,
            } => {
                write!(
                    f,
                    "ring_capacity {ring_capacity} has no reply headroom for data_credits \
                     {data_credits} and progress_credits {progress_credits}: the fabric's ring \
                     relation (MeshConfig::has_reply_headroom) refuses the triple"
                )
            }
        }
    }
}

impl std::error::Error for MeshConfigRefused {}

/// The one check of a mesh the plane runs on (ADR-0192 D5): more data
/// credits per directed pair than the publish fan's reserve, a power-of-two
/// ring, and the fabric's reply headroom over the data and progress credits
/// (ADR-0212 D3). `const`, so a mesh written as a constant is checked when
/// the program is built.
///
/// # Errors
/// [`MeshConfigRefused`], in that order of checks.
pub const fn checked_mesh_config(
    ring_capacity: usize,
    data_credits: u32,
    progress_credits: u32,
) -> Result<MeshConfig, MeshConfigRefused> {
    if data_credits <= FAN_RESERVE_PER_PEER {
        return Err(MeshConfigRefused::BelowFanReserve {
            data_credits,
            floor: FAN_RESERVE_PER_PEER + 1,
        });
    }
    if data_credits > FABRIC_CREDITS_PER_PEER_MAX {
        return Err(MeshConfigRefused::AboveCeiling {
            data_credits,
            ceiling: FABRIC_CREDITS_PER_PEER_MAX,
        });
    }
    if !ring_capacity.is_power_of_two() {
        return Err(MeshConfigRefused::RingNotPowerOfTwo { ring_capacity });
    }
    let config = MeshConfig { ring_capacity, data_credits, progress_credits };
    if !config.has_reply_headroom() {
        return Err(MeshConfigRefused::NoReplyHeadroom {
            ring_capacity,
            data_credits,
            progress_credits,
        });
    }
    Ok(config)
}

// ---- the two staging paths (ADR-0192 D2, D3) -------------------------------------

/// Credits a general send needs free toward its peer: one for its point op,
/// and the publish fan's reserve left behind it.
const GENERAL_CREDITS_NEEDED: u32 = FAN_RESERVE_PER_PEER + 1;

/// The plane's one holder of its cell's [`CellFabric`]: every method the
/// plane calls but `send`, delegated under the same names, and the two paths
/// that stage a data op, [`PlaneFabric::stage_general`] and
/// [`PlaneFabric::stage_fan_leg`] (ADR-0192 D2). No other path reaches the
/// fabric's `send`, so a new sender picks one of the two.
pub(super) struct PlaneFabric {
    fabric: CellFabric,
    /// One account a peer, indexed by its cell id; this cell's own entry
    /// is never charged.
    pairs: Box<[PairBytes]>,
    /// Each in-flight data op's charge under its token, settled when its
    /// first outcome drains: `None` on a node of one cell, which sends none.
    charges: Option<CappedMap<u64, InFlight>>,
    /// `k × Fmax`, every pair's capacity for general ops: set at the
    /// MAINTAIN that pushes the parser limits.
    capacity: u64,
    /// The peers whose charges settled in the drain under way, each once.
    due: Vec<CellId>,
    /// `fabric_request_bytes`: the sum of this cell's pair accounts as an
    /// origin, and its high water.
    request_bytes: u64,
    request_bytes_max: u64,
    /// The routes of this cell's steps out, and each peer's counts.
    steps: StepRoutes,
    /// `reply_eager_over_chunk`, per cell.
    eager_over_chunk: u64,
    /// The test build's stray, sent by this cell as a producer.
    #[cfg(feature = "test-support")]
    stray: StrayForSim,
}

impl PlaneFabric {
    /// Wraps the cell's handle, builds its pair accounts at the parser's
    /// default frame bound and makes the cell's one [`FanReserve`]. The
    /// shipped binary and the simulator build every mesh through
    /// [`checked_mesh_config`]; a test's literal mesh is held here, in
    /// debug builds, to the same floor.
    ///
    /// # Errors
    /// The charge map's cap or build refusal (`CapError`), before the cell
    /// serves.
    pub(super) fn new(
        fabric: CellFabric,
        census: &Rc<CapCensus>,
    ) -> Result<(PlaneFabric, FanReserve), CapError> {
        debug_assert!(
            (0..fabric.cells())
                .map(CellId)
                .filter(|&peer| peer != fabric.cell())
                .all(|peer| fabric.credits(peer) >= GENERAL_CREDITS_NEEDED),
            "a plane's mesh keeps a general window beside the publish fan's reserve"
        );
        let charges = match pair_charges(fabric.cells(), fabric.data_credits())? {
            Some(cap) => Some(build_charges(CappedMap::builder(cap, census)?)?),
            None => None,
        };
        let cells = fabric.cells();
        let pairs = (0..cells).map(|_| PairBytes::EMPTY).collect();
        let default_frame = inf_wire::ParserLimits::default().max_frame_bytes;
        let steps = StepRoutes::new(&fabric, census)?;
        let plane = PlaneFabric {
            fabric,
            pairs,
            charges,
            capacity: pair_capacity(frame_bytes_max(default_frame)),
            due: Vec::with_capacity(usize::from(cells)),
            request_bytes: 0,
            request_bytes_max: 0,
            steps,
            eager_over_chunk: 0,
            #[cfg(feature = "test-support")]
            stray: StrayForSim::default(),
        };
        Ok((plane, FanReserve { _sealed: () }))
    }

    /// Stages a general op toward `to` with its [`PairCharge`]: only if the
    /// publish fan's reserve stays free after it (`credits(to) >
    /// FAN_RESERVE_PER_PEER`, one comparison, since a [`PointOp`] costs one
    /// credit), only at its turn in the pair's FIFO, and only if its frame
    /// fits the pair's bytes. Each funnel answers a refusal as it answered a
    /// missing credit: `send_apply` and `send_apply_ns` wait in the pair's
    /// FIFO, `try_send_apply` falls back to the async path, and the accept
    /// hand-off keeps the socket local.
    ///
    /// # Errors
    /// [`Paced`]: no credit beside the reserve, a waiter ahead, or no room
    /// for the frame's bytes. Nothing is staged or charged.
    pub(super) fn stage_general(
        &mut self,
        turn: Turn<'_>,
        op: &mut PointOp<'_>,
    ) -> Result<(), Paced> {
        let to = turn.to();
        self.keep_reserve(to)?;
        self.admit_general(turn, &op.charge)?;
        let opener = op.opener.as_deref_mut();
        self.charge_and_send(to, &op.op, &op.charge, Lane::General, opener)?;
        // A point op cost one credit, so the reserve is still free. This
        // reads it on a stage made at the floor; the unit test reads that
        // each stage costs exactly one at any count.
        debug_assert!(
            cfg!(inf_canary_reserve_unguarded) || self.fabric.credits(to) >= FAN_RESERVE_PER_PEER,
            "a general op took the publish fan's reserved credit"
        );
        Ok(())
    }

    /// The reserve's guard: one comparison on the fabric's credit probe.
    #[cfg(not(inf_canary_reserve_unguarded))]
    fn keep_reserve(&self, to: CellId) -> Result<(), Paced> {
        if self.fabric.credits(to) >= GENERAL_CREDITS_NEEDED {
            return Ok(());
        }
        Err(Paced::NoCredit)
    }

    /// Canary: no guard, so a general send may take the publish fan's last
    /// credit and a fan leg then finds none.
    #[cfg(inf_canary_reserve_unguarded)]
    fn keep_reserve(&self, _to: CellId) -> Result<(), Paced> {
        Ok(())
    }

    /// The pair's FIFO and bytes for a general op (ADR-0212 D7): a fresh
    /// send stages only while no waiter is ahead of it, and a frame fits
    /// while the pair's general bytes and it fit `k × Fmax`, or while the
    /// pair's general lane holds none, whatever the frame's size and
    /// whatever fan leg is in flight: a frame parsed before
    /// `proto-max-bulk-len` was lowered keeps its size and still goes out.
    fn admit_general(&self, turn: Turn<'_>, charge: &PairCharge) -> Result<(), Paced> {
        let pair = &self.pairs[usize::from(turn.to().0)];
        // Canary: a fresh send passes the waiters ahead of it.
        let fresh = matches!(turn, Turn::Fresh(_));
        if fresh && pair.waiters > 0 && !cfg!(inf_canary_pair_fifo_bypassed) {
            return Err(Paced::Behind);
        }
        let fits = pair.general == 0
            || pair.general.checked_add(charge.bytes).is_some_and(|sum| sum <= self.capacity);
        // Canaries: a data op stages with no room for its bytes, uncharged
        // (`pair_uncharged`) or charged (`pair_fit_ignored`), so the pair's
        // gauge passes its bound.
        let planted = cfg!(inf_canary_pair_uncharged) || cfg!(inf_canary_pair_fit_ignored);
        if fits || planted { Ok(()) } else { Err(Paced::Bytes) }
    }

    /// Sends `op` toward `to` and records its charge under its token, in
    /// one step: the map's slot is taken first, so a send never leaves its
    /// charge unrecorded, and a refused send leaves the map as it was. The
    /// op's stream entry goes with the charge once it left, and not before.
    fn charge_and_send(
        &mut self,
        to: CellId,
        op: &Op<'_>,
        charge: &PairCharge,
        lane: Lane,
        opener: Option<&mut Option<Opener>>,
    ) -> Result<(), Paced> {
        let PlaneFabric { fabric, pairs, charges, request_bytes, request_bytes_max, .. } = self;
        // Canary: the op is sent with no bytes charged.
        let bytes = if cfg!(inf_canary_pair_uncharged) { 0 } else { charge.bytes };
        let Some(charges) = charges.as_mut() else {
            debug_assert!(false, "a node of one cell sends no data op");
            return Err(Paced::NoCredit);
        };
        let slot = match charges.admit(op_token(op).0) {
            Admission::Vacant(slot) => slot,
            Admission::Occupied(_) | Admission::Full => {
                // Derived never: a live token is unique, and each op in
                // flight holds one of the `(cells − 1) × d` credits.
                debug_assert!(false, "an in-flight token is charged once, under the cap");
                return Err(Paced::NoCredit);
            }
        };
        match fabric.send(to, op) {
            Ok(()) => {}
            Err(SendError::NoCredit { .. }) => return Err(Paced::NoCredit),
        }
        slot.publish(InFlight { bytes, lane, to, opener: opener.and_then(Option::take) });
        let pair = &mut pairs[usize::from(to.0)];
        match lane {
            Lane::General => pair.general += bytes,
            Lane::Fan => pair.fan += bytes,
        }
        *request_bytes += bytes;
        *request_bytes_max = (*request_bytes_max).max(*request_bytes);
        Ok(())
    }

    /// Settles the charge of the op `token` names, whose first outcome
    /// drained from `from`; the pair is woken once the drain ends. A reply
    /// with no charge (a duplicate, which the gate counts stale) settles
    /// nothing. Returns the stream entry the charge kept, if its op took one.
    fn settle(
        pairs: &mut [PairBytes],
        charges: &mut Option<CappedMap<u64, InFlight>>,
        request_bytes: &mut u64,
        due: &mut Vec<CellId>,
        from: CellId,
        (token, outcome): (FabricToken, &Outcome<'_>),
    ) -> Option<Opener> {
        let charge = charges.as_mut().and_then(|map| map.remove(token.0))?;
        // Canary: the opening charge is held to its stream's end.
        if cfg!(inf_canary_reply_opening_credit_kept)
            && matches!(outcome, Outcome::StreamReady { .. })
        {
            return charge.opener;
        }
        // The pair the op was charged to, never the reply's sender read
        // again: a reply comes from the op's owner, so the two are one.
        debug_assert_eq!(charge.to, from, "a reply comes from the peer its op was sent to");
        let pair = &mut pairs[usize::from(charge.to.0)];
        let lane = match charge.lane {
            Lane::General => &mut pair.general,
            Lane::Fan => &mut pair.fan,
        };
        debug_assert!(*lane >= charge.bytes, "a pair settles no more than it was charged");
        *lane -= charge.bytes;
        *request_bytes -= charge.bytes;
        if !pair.due {
            pair.due = true;
            due.push(charge.to);
        }
        charge.opener
    }

    /// Hands each pair that settled a charge in the last drain to `each`
    /// with the waiter its FIFO wakes: its head, which retries; else, with
    /// waiters and no head, the oldest, promoted to head. A release wakes
    /// one waiter at most, and a head that stages wakes the next.
    pub(super) fn wakes(&mut self, mut each: impl FnMut(CellId, PairWake)) {
        let PlaneFabric { pairs, due, .. } = self;
        for peer in due.drain(..) {
            let pair = &mut pairs[usize::from(peer.0)];
            pair.due = false;
            let wake = match pair.head {
                Head::Taken => PairWake::Head,
                Head::Promoted => continue,
                Head::Free if pair.waiters == 0 => continue,
                Head::Free => {
                    pair.head = Head::Promoted;
                    PairWake::Promote
                }
            };
            each(peer, wake);
        }
    }

    /// A send refused at its turn takes a place in `to`'s FIFO: the head,
    /// whose token it is given, when no waiter holds it; else behind, with
    /// none.
    pub(super) fn join(&mut self, to: CellId) -> Option<PairHead> {
        let pair = &mut self.pairs[usize::from(to.0)];
        pair.waiters += 1;
        if pair.head == Head::Free {
            pair.head = Head::Taken;
            return Some(PairHead { to });
        }
        None
    }

    /// A waiter woken off `to`'s FIFO claims the head it was promoted to,
    /// its token; a wake with no promotion claims nothing. The plane's one
    /// caller writes the token into the send's place in the FIFO, whose
    /// drop gives it back, as `join`'s caller does.
    pub(super) fn claim(&mut self, to: CellId) -> Option<PairHead> {
        let pair = &mut self.pairs[usize::from(to.0)];
        if pair.head == Head::Promoted {
            pair.head = Head::Taken;
            return Some(PairHead { to });
        }
        None
    }

    /// The head leaves its FIFO, staged, refused or dropped, giving its
    /// token back; its leaving promotes the next. Returns whether the
    /// oldest waiter is to be woken as the new head.
    pub(super) fn leave_head(&mut self, head: PairHead) -> bool {
        let pair = &mut self.pairs[usize::from(head.to.0)];
        debug_assert!(pair.waiters > 0, "a waiter leaves a FIFO it joined");
        debug_assert_eq!(pair.head, Head::Taken, "the head leaves the head it holds");
        pair.waiters -= 1;
        pair.head = Head::Free;
        if pair.waiters == 0 {
            return false;
        }
        pair.head = Head::Promoted;
        true
    }

    /// A waiter behind the head leaves `to`'s FIFO, refused or dropped. A
    /// promoted waiter dropped before its claim passes its wake on (the
    /// wait list's baton); with no waiter left to take it, the head is free
    /// again.
    pub(super) fn leave_behind(&mut self, to: CellId) {
        let pair = &mut self.pairs[usize::from(to.0)];
        debug_assert!(pair.waiters > 0, "a waiter leaves a FIFO it joined");
        pair.waiters -= 1;
        if pair.waiters == 0 && pair.head == Head::Promoted {
            pair.head = Head::Free;
        }
    }

    /// Reads `Fmax` from the parser's frame bound, at the MAINTAIN that
    /// pushes the parser limits: every pair's capacity becomes `k × Fmax`.
    /// A lowered bound shrinks it, never below `k` program frames, and
    /// refuses nothing: bytes already in flight past it drain, and a frame
    /// waits until it fits or its pair's general lane holds none.
    pub(super) fn set_frame_bound(&mut self, max_frame_bytes: usize) {
        self.capacity = pair_capacity(frame_bytes_max(max_frame_bytes));
    }

    /// The data credits free toward `peer`: the simulator's reading, as
    /// [`pair_for_sim`](Self::pair_for_sim)'s.
    pub(super) fn credits_for_sim(&self, peer: CellId) -> u32 {
        self.fabric.credits(peer)
    }

    /// One pair's bytes in flight, both lanes, and its FIFO's waiters: the
    /// simulator's reading between iterations, never the data plane's.
    pub(super) fn pair_for_sim(&self, peer: CellId) -> (u64, u32) {
        let pair = &self.pairs[usize::from(peer.0)];
        (pair.general + pair.fan, pair.waiters)
    }

    /// `fabric_request_bytes` and its high water: this cell's pair accounts
    /// as an origin, summed.
    pub(super) fn request_bytes(&self) -> (u64, u64) {
        (self.request_bytes, self.request_bytes_max)
    }

    /// Stages one publish fan leg toward `to`, which may take the credit
    /// general sends leave free. Legs of one fan go in strictly ascending
    /// peer order, so a fan has at most one leg toward each peer, and the
    /// cell's one [`FanReserve`], which the open fan borrows, makes a fan
    /// settle before the next opens: when a fan opens no leg is in flight
    /// and each peer has a free credit, so a leg never waits (ADR-0192 D3).
    ///
    /// # Errors
    /// [`FanLegRefused`], derived never: a peer at or below the fan's last,
    /// or no credit free. Nothing is staged, and the refusal is counted
    /// once, in the cell's `fabric_reserve_refused_cell`.
    pub(super) fn stage_fan_leg(
        &mut self,
        legs: &mut FanLegs<'_, '_>,
        to: CellId,
        op: &FanLegOp<'_>,
    ) -> Result<(), FanLegRefused> {
        let refused = if legs.last.is_some_and(|last| to.0 <= last.0) {
            FanLegRefused::NotAscending
        } else {
            match self.stage_leg(to, op) {
                Ok(()) => {
                    legs.last = Some(to);
                    return Ok(());
                }
                Err(Paced::NoCredit | Paced::Behind | Paced::Bytes) => FanLegRefused::NoCredit,
            }
        };
        legs.refused.set(legs.refused.get() + 1);
        Err(refused)
    }

    /// A fan leg's charge goes to its pair's fan lane, whatever its size:
    /// one leg is in flight toward a peer at most, so the lane holds one
    /// leg, and a leg never waits on bytes a general op holds (ADR-0212 D7).
    #[cfg(not(inf_canary_pair_fan_leg_general))]
    fn stage_leg(&mut self, to: CellId, op: &FanLegOp<'_>) -> Result<(), Paced> {
        debug_assert_eq!(self.pairs[usize::from(to.0)].fan, 0, "one fan leg a peer in flight");
        self.charge_and_send(to, &op.op, &op.charge, Lane::Fan, None)
    }

    /// Canary: a fan leg draws on the general bytes and, refused there,
    /// falls back to the general path's wait.
    #[cfg(inf_canary_pair_fan_leg_general)]
    fn stage_leg(&mut self, to: CellId, op: &FanLegOp<'_>) -> Result<(), Paced> {
        self.admit_general(Turn::Fresh(to), &op.charge)?;
        self.charge_and_send(to, &op.op, &op.charge, Lane::General, None)
    }

    pub(super) fn next_token(&mut self) -> FabricToken {
        self.fabric.next_token()
    }

    /// The owner's one reply funnel toward a remote origin: a reply over one
    /// chunk answered whole is counted: an eager producer no stream carries.
    pub(super) fn reply(&mut self, to: CellId, token: FabricToken, outcome: &Outcome<'_>) {
        if outcome.reply_len() > inf_fabric::limits::REPLY_CHUNK_BYTES_MAX {
            self.eager_over_chunk += 1;
        }
        self.fabric.reply(to, token, outcome);
    }

    /// `reply_eager_over_chunk`, per cell: the replies over one chunk this
    /// owner answered whole to a remote origin: zero once every producer
    /// over one chunk streams (ADR-0229 D2).
    pub(super) fn eager_over_chunk(&self) -> u64 {
        self.eager_over_chunk
    }

    pub(super) fn flush(&mut self) -> usize {
        self.fabric.flush()
    }

    /// FABRIC-IN: drains up to `max` ops into `f`, settling each reply's
    /// pair charge first, so an op's charge returns as its first outcome
    /// drains (ADR-0212 D7); [`PlaneFabric::wakes`] then names the pairs
    /// whose FIFO moves. What the frame gave this cell back goes to `f`
    /// beside it: a `StreamResult`'s route, taken in the step that returned
    /// its progress credit (ADR-0229 D4), or the stream entry its op's
    /// charge kept (ADR-0229 D5).
    pub(super) fn drain(
        &mut self,
        max: usize,
        mut f: impl FnMut(CellId, Op<'_>, Returned),
    ) -> usize {
        let PlaneFabric { fabric, pairs, charges, request_bytes, due, steps, .. } = self;
        fabric.drain(max, |from, op| {
            let mut returned = Returned::Nothing;
            match &op {
                Op::Reply { token, outcome } => {
                    let first = (*token, outcome);
                    let opener =
                        PlaneFabric::settle(pairs, charges, request_bytes, due, from, first);
                    if let Some(opener) = opener {
                        returned = Returned::Entry(opener);
                    }
                }
                Op::StreamResult { progress, .. } => {
                    if let Some(routed) = steps.route(from, *progress) {
                        returned = Returned::Step(routed);
                    }
                }
                Op::Read { .. }
                | Op::Write { .. }
                | Op::Apply { .. }
                | Op::ApplyNs { .. }
                | Op::Batch { .. }
                | Op::AdoptConn { .. }
                | Op::StreamStep { .. }
                | Op::IdxLeg { .. }
                | Op::QueryOp { .. } => {}
            }
            f(from, op, returned);
        })
    }

    pub(super) fn doorbell_pending(&self) -> bool {
        self.fabric.doorbell_pending()
    }

    pub(super) fn staged_frames(&self) -> usize {
        self.fabric.staged_frames()
    }

    pub(super) fn note_orphan_reply(&mut self) {
        self.fabric.note_orphan_reply();
    }

    pub(super) fn stats(&self) -> FabricStats {
        self.fabric.stats()
    }
}

/// One data op that costs one credit: built only as an `Apply`, an
/// `ApplyNs`, an `AdoptConn` or an `IdxLeg`, the shapes the plane's general funnels send,
/// never a `Batch` (one credit per member) or a `Reply` (credit-free, sent
/// through `reply`), so the reserve's guard is one comparison and no cost
/// is copied here. Its [`PairCharge`] is measured once, as it is built.
pub(super) struct PointOp<'a> {
    op: Op<'a>,
    charge: PairCharge,
    /// Where the stream entry taken for the op is held until its stage takes
    /// it (ADR-0249 D5): one whose reply is a fixed shape has none, and its
    /// reply opens no stream.
    opener: Option<&'a mut Option<Opener>>,
}

impl<'a> PointOp<'a> {
    fn new(op: Op<'a>) -> PointOp<'a> {
        let charge = PairCharge::request(&op);
        PointOp { op, charge, opener: None }
    }

    /// The op with the stream entry its connection took for it, left where
    /// it is held: the stage that sends the op alone takes it out.
    pub(super) fn with_opener(self, opener: Option<&'a mut Option<Opener>>) -> PointOp<'a> {
        PointOp { opener, ..self }
    }

    pub(super) fn apply(
        token: FabricToken,
        slot: KeySlot,
        cmd: u8,
        args: ApplyArgs<'a>,
        program: bool,
    ) -> PointOp<'a> {
        PointOp::new(Op::Apply { token, slot, cmd, args, program })
    }

    pub(super) fn apply_ns(
        token: FabricToken,
        slot: KeySlot,
        cmd: u8,
        ns: u32,
        args: ApplyArgs<'a>,
        program: bool,
        lane: LaneNumber,
    ) -> PointOp<'a> {
        PointOp::new(Op::ApplyNs { token, slot, cmd, ns, args, program, lane })
    }

    pub(super) fn adopt_conn(token: FabricToken, fd: u32) -> PointOp<'static> {
        PointOp::new(Op::AdoptConn { token, fd })
    }

    /// A leg of an index DDL program (ADR-0216 D3).
    pub(super) fn idx_leg(token: FabricToken, leg: inf_fabric::IdxLeg<'a>) -> PointOp<'a> {
        PointOp::new(Op::IdxLeg { token, leg })
    }

    /// A leg of an `INF.QL` page (ADR-0141 D3, D4).
    #[cfg(feature = "query")]
    pub(super) fn query_leg(token: FabricToken, leg: inf_fabric::QueryLeg<'a>) -> PointOp<'a> {
        PointOp::new(Op::QueryOp { token, leg })
    }

    /// The op under `token`, the key of this attempt's holder: a send that
    /// parked for a credit stamps its next key on the op it built once, so
    /// its arguments are never built or copied again. The token is fixed
    /// width, so the charge stands.
    pub(super) fn stamp(&mut self, token: FabricToken) {
        match &mut self.op {
            Op::Apply { token: at, .. }
            | Op::ApplyNs { token: at, .. }
            | Op::AdoptConn { token: at, .. }
            | Op::IdxLeg { token: at, .. }
            | Op::QueryOp { token: at, .. } => *at = token,
            Op::Read { .. }
            | Op::Write { .. }
            | Op::Batch { .. }
            | Op::Reply { .. }
            | Op::StreamStep { .. }
            | Op::StreamResult { .. } => {
                debug_assert!(false, "a point op is an apply, an apply-ns, an adopt or an idx leg");
            }
        }
    }
}

/// The argv of one publish fan leg, `INF.PUBFAN channel payload`, with the
/// publisher's `(conn, seq)` tag on the leg to the publisher's own cell
/// (ADR-0101 D2): the one spelling, read by the owner pump's legs and the
/// owner-local fan alike.
pub(super) struct PubFanArgv<'a> {
    argv: [&'a [u8]; PUBFAN_SLICES_MAX],
    len: usize,
}

/// A fan leg's slices at most: the verb, the channel, the payload and the
/// publisher's tag. Within the codec's argument cap, so a leg's op is
/// always built.
const PUBFAN_SLICES_MAX: usize = 5;
const _: () = assert!(PUBFAN_SLICES_MAX <= inf_fabric::MAX_APPLY_ARGS, "a fan leg fits the cap");

impl<'a> PubFanArgv<'a> {
    pub(super) fn new(
        channel: &'a [u8],
        payload: &'a [u8],
        tag: Option<(&'a [u8], &'a [u8])>,
    ) -> PubFanArgv<'a> {
        match tag {
            Some((conn, seq)) => {
                PubFanArgv { argv: [PUBFAN_NAME, channel, payload, conn, seq], len: 5 }
            }
            None => PubFanArgv { argv: [PUBFAN_NAME, channel, payload, b"", b""], len: 3 },
        }
    }

    pub(super) fn argv(&self) -> &[&'a [u8]] {
        &self.argv[..self.len]
    }

    /// The leg's op, which [`PlaneFabric::stage_fan_leg`] alone stages, as
    /// the general funnels build theirs: `cmd` packs the protocol and the
    /// database, the slot is the channel's, and the op is a program's.
    pub(super) fn op(&self, token: FabricToken, cmd: u8) -> FanLegOp<'a> {
        let Some(args) = ApplyArgs::new(self.argv()) else {
            unreachable!("a fan leg's slices are within the codec's argument cap")
        };
        let slot = SlotRouter::slot_of(self.argv[1]);
        let op = Op::Apply { token, slot, cmd, args, program: true };
        let charge = PairCharge::request(&op);
        FanLegOp { op, charge }
    }
}

/// The fan leg's verb.
const PUBFAN_NAME: &[u8] = b"INF.PUBFAN";

/// One fan leg's op: an `INF.PUBFAN` `Apply`, built only by
/// [`PubFanArgv::op`], so a leg carries no other op, with its charge.
pub(super) struct FanLegOp<'a> {
    op: Op<'a>,
    charge: PairCharge,
}

impl<'a> FanLegOp<'a> {
    /// A refused leg's fallback (derived never; ADR-0192 D3): the same
    /// `Apply`, a point op, staged through the general path and its wait,
    /// with the same charge.
    pub(super) fn into_general(self) -> PointOp<'a> {
        PointOp { op: self.op, charge: self.charge, opener: None }
    }
}

// ---- the pair's account (ADR-0212 D7) ---------------------------------------------

/// The bytes one data op holds of its pair's account from its stage to the
/// drain of its first outcome: its encoded frame (ADR-0212 D7). Measured
/// only from its op, when the op is built, and neither `Copy` nor `Clone`:
/// every staged op carries its own.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct PairCharge {
    bytes: u64,
}

impl PairCharge {
    /// The request term, the frame the codec writes for `op`.
    fn request(op: &Op<'_>) -> PairCharge {
        PairCharge { bytes: encoded_len(op) as u64 }
    }
}

/// A connection's stream entry on its way out and back with one op (ADR-0229
/// D5): taken for the op, kept by its pair's charge while the op is in
/// flight, and given back by FABRIC-IN at its first outcome, which opens the
/// entry or frees it. So no pump holds an entry whose op is out.
#[derive(Debug)]
pub(super) struct Opener {
    pub(super) conn: ConnKey,
    pub(super) entry: EntryTaken,
}

/// What a drained frame gave this cell back.
#[derive(Debug)]
pub(super) enum Returned {
    /// Nothing but what the drain settles itself.
    Nothing,
    /// A step's route, its result beside it.
    Step(Routed),
    /// The stream entry of the op this first outcome answers.
    Entry(Opener),
}

/// One directed pair's bytes in flight, as an origin, and its FIFO.
struct PairBytes {
    /// General ops' charges: at most `k × Fmax`, or one frame of any size
    /// staged while this lane held none.
    general: u64,
    /// The one fan leg's charge in flight, if any.
    fan: u64,
    /// Sends waiting in the FIFO, its head among them.
    waiters: u32,
    head: Head,
    /// A charge settled in the drain under way: the pair is in `due`.
    due: bool,
}

impl PairBytes {
    const EMPTY: PairBytes =
        PairBytes { general: 0, fan: 0, waiters: 0, head: Head::Free, due: false };
}

/// The FIFO's head: the oldest waiter, the only one that may stage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Head {
    /// No waiter holds it.
    Free,
    /// The oldest waiter was woken to take it and has not yet run.
    Promoted,
    /// A waiter holds it: retrying, or parked on the pair's head list.
    Taken,
}

/// The lane a charge was taken from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lane {
    General,
    Fan,
}

/// An in-flight op's charge, under its token, with the pair it holds.
struct InFlight {
    bytes: u64,
    lane: Lane,
    to: CellId,
    /// The entry the op took, if its reply may be a stream.
    opener: Option<Opener>,
}

/// A send's pair and its standing in that pair's FIFO.
#[derive(Clone, Copy, Debug)]
pub(super) enum Turn<'h> {
    /// It has not waited, toward this peer: it stages only while no waiter
    /// is ahead.
    Fresh(CellId),
    /// It holds its pair's head, the token naming the pair.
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

/// The head of one pair's FIFO, held (ADR-0212 D7): granted only by
/// [`PlaneFabric::join`] on a FIFO whose head is free and by
/// [`PlaneFabric::claim`] after a promotion, and given back by
/// [`PlaneFabric::leave_head`]. Neither `Clone` nor `Copy`, and built only
/// here, so a pair has one at a time, and a send that does not hold it
/// stages as a fresh send, behind every waiter.
#[derive(Debug)]
pub(super) struct PairHead {
    to: CellId,
}

/// Why a general send did not stage; nothing was staged or charged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Paced {
    /// No credit toward the peer beside the publish fan's reserve.
    NoCredit,
    /// A waiter is ahead of this fresh send in the pair's FIFO.
    Behind,
    /// The frame's bytes do not fit the pair's account.
    Bytes,
}

/// What a pair's settled charges wake once the drain ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PairWake {
    /// The head, which retries on its head list.
    Head,
    /// The oldest waiter on the FIFO, promoted to head.
    Promote,
}

/// `k × Fmax`.
const fn pair_capacity(frame_bytes_max: u64) -> u64 {
    frame_bytes_max.saturating_mul(PAIR_BYTES_FRAMES)
}

/// The token a point op or a fan leg carries.
fn op_token(op: &Op<'_>) -> FabricToken {
    match op {
        Op::Apply { token, .. }
        | Op::ApplyNs { token, .. }
        | Op::AdoptConn { token, .. }
        | Op::IdxLeg { token, .. }
        | Op::QueryOp { token, .. } => *token,
        Op::Read { token, .. } | Op::Write { token, .. } | Op::Reply { token, .. } => *token,
        Op::Batch { .. } | Op::StreamStep { .. } | Op::StreamResult { .. } => {
            debug_assert!(false, "a staged data op is never a batch or a progress op");
            FabricToken(0)
        }
    }
}

/// Steps a map's build to its end; a refused build retires its prefix by
/// steps before it answers. Each step allocates or frees one chunk or
/// directory, so each loop runs at most the map's chunks and directories
/// times.
fn build_charges<K: inf_foundation::bounded::ExactKey, V>(
    mut builder: inf_foundation::bounded::MapBuilder<K, V>,
) -> Result<CappedMap<K, V>, CapError> {
    loop {
        builder = match builder.step() {
            MapBuilt::More(next) => next,
            MapBuilt::Live(map) => return Ok(map),
            MapBuilt::Refused(mut retiring, refused) => loop {
                retiring = match retiring.step() {
                    MapRetired::More(next) => next,
                    MapRetired::Done => return Err(refused),
                };
            },
        };
    }
}

/// The cell's one publish-fan reserve: made only by [`PlaneFabric::new`],
/// neither `Clone` nor `Copy`. The owner pump holds it while it runs and an
/// open [`FanLegs`] borrows it, so two fans of one cell are never open at
/// once.
#[derive(Debug)]
pub(super) struct FanReserve {
    _sealed: (),
}

/// One open fan: the reserve it borrows, the last peer a leg went to,
/// every leg's reply waiter in leg order, and the cell's count of refused
/// legs.
#[must_use = "a fan settles before the next one opens"]
pub(super) struct FanLegs<'r, 'u> {
    _reserve: &'r mut FanReserve,
    last: Option<CellId>,
    waiters: Vec<GateWait<'u, OwnedOutcome>>,
    refused: &'r Cell<u64>,
}

impl<'r, 'u> FanLegs<'r, 'u> {
    /// Opens a fan on the cell's reserve; `refused` is the cell's
    /// `fabric_reserve_refused_cell`.
    pub(super) fn open(reserve: &'r mut FanReserve, refused: &'r Cell<u64>) -> FanLegs<'r, 'u> {
        FanLegs { _reserve: reserve, last: None, waiters: Vec::new(), refused }
    }

    /// A staged leg's reply waiter, or a refused leg's general one: either
    /// way the fan's settle awaits it.
    pub(super) fn push(&mut self, waiter: GateWait<'u, OwnedOutcome>) {
        self.waiters.push(waiter);
    }

    /// The oldest leg's outcome, awaited; `None` when no leg is out.
    pub(super) async fn oldest(&mut self) -> Option<OwnedOutcome> {
        if self.waiters.is_empty() {
            return None;
        }
        Some(self.waiters.remove(0).await)
    }

    /// Awaits every leg's reply and hands each outcome to `each`, in leg
    /// order; then the reserve's borrow ends. A leg's credit returned
    /// before its waiter completes, so after this no leg of the fan holds a
    /// credit.
    pub(super) async fn settle(self, mut each: impl FnMut(OwnedOutcome)) {
        for waiter in self.waiters {
            each(waiter.await);
        }
    }
}

/// Why [`PlaneFabric::stage_fan_leg`] refused a leg: derived never, so
/// each one is counted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FanLegRefused {
    /// The peer is at or below the fan's last leg's peer.
    NotAscending,
    /// No credit toward the peer is free.
    NoCredit,
}

/// A step's progress token at its consumer (ADR-0229 D4): one `u64` counter
/// a directed pair, from 1, never reused. Built only by
/// [`StepRoutes::mint`], inside [`PlaneFabric::stream_step`], and taken by
/// the route map's insert: the codec's `ProgressToken` is public by its
/// field, so it is made from this at the stage alone, and a result's word is
/// looked up as the wire carries it, never made into one.
#[derive(Debug, PartialEq, Eq)]
struct StepToken(u64);

/// A step out toward a peer, keyed by `(peer, token)`: the connection its
/// result reaches, and the entry there. The peer is the key's, so the route
/// holds no copy of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct StepRoute {
    pub(super) conn: ConnKey,
    pub(super) entry: EntryIndex,
}

/// The route map's leaf and branch strides: `empty_idle_rss`'s bill reads
/// them, `reply-step-routes` of each a cell.
#[cfg(test)]
pub(super) const STEP_ROUTE_SLOT_BYTES: (usize, usize) = (
    CappedMap::<(u64, u64), StepRoute>::LEAF_SLOT_BYTES,
    CappedMap::<(u64, u64), StepRoute>::BRANCH_SLOT_BYTES,
);

/// One peer's steps as a consumer: routes out, the pumps waiting for a
/// route slot and the grants they were given, and D4's token counter.
#[derive(Clone, Copy, Debug, Default)]
struct PeerSteps {
    /// Routes out toward the peer: at most its progress credits (I24).
    out: u32,
    /// Pumps on the peer's step list that hold no grant they claimed.
    waiting: u32,
    /// Grants given and not yet claimed: the list's baton, at most
    /// `waiting`.
    offered: u32,
    /// Grants claimed, each a [`StepGrant`], not yet staged.
    held: u32,
    /// Results from the peer that named no route: each raised the fabric's
    /// free credits alone (I24's assert reads them).
    strays: u32,
    /// The last token minted toward the peer; the next is one more.
    minted: u64,
}

impl PeerSteps {
    /// Route slots not taken by a step out.
    fn free(self, credits: u32) -> u32 {
        credits - self.out
    }

    /// The record's `granted`: grants given, claimed or not.
    fn granted(self) -> u32 {
        self.offered + self.held
    }
}

/// The routes of a consumer cell's steps out (ADR-0229 D3, D4):
/// one capped map built whole before the cell serves, each peer's counts,
/// and the stray results counted.
struct StepRoutes {
    /// `None` on a node of one cell, which stages no step.
    map: Option<CappedMap<(u64, u64), StepRoute>>,
    peers: Box<[PeerSteps]>,
    /// The mesh's progress credits a pair.
    credits: u32,
    /// `reply_stray_results`, per cell: results whose key named no route.
    strays: u64,
    /// The last step staged and whether its duplicate was staged, for the
    /// test build's `reply_step_twice`.
    #[cfg(feature = "test-support")]
    last: Option<LastStep>,
}

/// The test build's stray: armed by the hook, and the last token this
/// cell answered as a producer, toward whom.
#[cfg(feature = "test-support")]
#[derive(Clone, Copy, Debug, Default)]
struct StrayForSim {
    armed: bool,
    answered: Option<(CellId, ProgressToken)>,
}

/// A staged step's fields, for its one duplicate.
#[cfg(feature = "test-support")]
#[derive(Clone, Copy, Debug)]
struct LastStep {
    to: CellId,
    route: StepRoute,
    step: OwedStep,
    duplicated: bool,
}

impl StepRoutes {
    /// The map at `(cells − 1) × progress_credits` on `census`, read from
    /// the fabric before any step: every peer's credits are free.
    fn new(fabric: &CellFabric, census: &Rc<CapCensus>) -> Result<StepRoutes, CapError> {
        let cells = fabric.cells();
        let first_peer = CellId(u16::from(fabric.cell().0 == 0));
        let credits = if cells > 1 { fabric.progress_available(first_peer) } else { 0 };
        let map = match step_routes(cells, credits)? {
            Some(cap) => Some(build_charges(CappedMap::builder(cap, census)?)?),
            None => None,
        };
        let peers = (0..cells).map(|_| PeerSteps::default()).collect();
        Ok(StepRoutes {
            map,
            peers,
            credits,
            strays: 0,
            #[cfg(feature = "test-support")]
            last: None,
        })
    }

    fn peer(&mut self, peer: CellId) -> &mut PeerSteps {
        &mut self.peers[usize::from(peer.0)]
    }

    /// Whether a step toward `to` stages at `turn` (read-only): a grant's
    /// slot is its own; a fresh step only while no pump waits unoffered and
    /// the free slots exceed the grants given (I26, I32).
    fn admits(&self, turn: &StepTurn) -> bool {
        match turn {
            StepTurn::Granted(grant) => {
                let peer = self.peers[usize::from(grant.to.0)];
                debug_assert!(peer.free(self.credits) >= peer.granted(), "a grant holds a slot");
                true
            }
            StepTurn::Fresh(to) => {
                let peer = self.peers[usize::from(to.0)];
                // The plant: a fresh step barges a waiter for a free slot.
                let barges = cfg!(inf_canary_reply_route_step_barges);
                let behind = peer.waiting > peer.offered && !barges;
                // The plant: a pump that finds a grant held waits beside a
                // free slot, and only a result grants it.
                let held = cfg!(inf_canary_reply_route_grant_only_at_result) && peer.granted() > 0;
                !behind && !held && peer.free(self.credits) > peer.granted()
            }
        }
    }

    /// The next token toward `to`: D4's counter, checked; its end stops
    /// the cell (ADR-0229 D4; ADR-0177 D7's form).
    fn mint(&mut self, to: CellId) -> StepToken {
        let peer = self.peer(to);
        let Some(next) = peer.minted.checked_add(1) else {
            panic!("a directed pair's progress tokens are spent: 2^64 - 1 steps");
        };
        // The plant: the counter kept a connection, so two connections'
        // steps toward one peer share a word.
        if !cfg!(inf_canary_reply_route_token_per_conn) {
            peer.minted = next;
        }
        StepToken(next)
    }

    /// Takes the route `(from, token)` names; a key with no route is a
    /// stray, counted.
    fn take(&mut self, from: CellId, token: ProgressToken) -> Option<StepRoute> {
        let key = StepRoutes::key(from, token.0);
        let route = self.map.as_mut().and_then(|map| map.remove(key));
        // The plant: a result whose key names no route takes the peer's
        // oldest route out.
        let route = route.or_else(|| self.oldest_for_plant(from));
        let peer = self.peer(from);
        let Some(route) = route else {
            peer.strays += 1;
            self.strays += 1;
            return None;
        };
        // The plant reaches another pair's route, which this peer's count
        // never held: the test's oracle reads the route it hands back.
        if peer.out == 0 && cfg!(inf_canary_reply_route_key_drops_peer) {
            return Some(route);
        }
        debug_assert!(peer.out > 0, "a route out is counted at its peer");
        // The plant: the slot is freed when the entry consumes its chunk,
        // not at the result's read, so a woken waiter stages into a full
        // table.
        if !cfg!(inf_canary_reply_route_freed_at_consume) {
            peer.out -= 1;
        }
        Some(route)
    }

    /// The plant `stray_takes_oldest`'s route: the peer's oldest route out,
    /// removed, its tokens scanned from the first; none plain.
    fn oldest_for_plant(&mut self, from: CellId) -> Option<StepRoute> {
        if !cfg!(inf_canary_reply_route_stray_takes_oldest) {
            return None;
        }
        let minted = self.peers[usize::from(from.0)].minted;
        let map = self.map.as_mut()?;
        (1..=minted).find_map(|token| map.remove(StepRoutes::key(from, token)))
    }

    /// FABRIC-IN's read of a `StreamResult` from `from`, in the drain step
    /// that returned its credit: the route its key names, removed, and
    /// whether its freed slot is granted to the head of the peer's step
    /// list; `None` for a stray, counted, and nothing else moves (I13).
    fn route(&mut self, from: CellId, token: ProgressToken) -> Option<Routed> {
        let route = self.take(from, token)?;
        let peer = self.peer(from);
        // The plant: a freed slot grants no waiter, so one is left with a
        // slot free at quiescence.
        let grant = peer.waiting > peer.offered && !cfg!(inf_canary_reply_route_result_grants_none);
        // The plant: the head is woken with no grant, and a fresh step may
        // take the slot before it.
        if grant && !cfg!(inf_canary_reply_route_step_barges) {
            peer.offered += 1;
        }
        Some(Routed { route, grant })
    }

    /// A route's key: its peer and its token, so two pairs' tokens never
    /// meet (I24).
    fn key(peer: CellId, token: u64) -> (u64, u64) {
        // The plant: the map keyed by the token alone.
        if cfg!(inf_canary_reply_route_key_drops_peer) {
            return (0, token);
        }
        (u64::from(peer.0), token)
    }
}

/// A step's standing toward its peer: a pump stages fresh only behind no
/// waiter; a grant is built only by [`PlaneFabric::claim_step`], so a pump
/// that holds none cannot stage past one.
#[derive(Debug)]
pub(super) enum StepTurn {
    Fresh(CellId),
    Granted(StepGrant),
}

impl StepTurn {
    fn to(&self) -> CellId {
        match self {
            StepTurn::Fresh(to) => *to,
            StepTurn::Granted(grant) => grant.to,
        }
    }
}

/// A route slot toward `to` granted to the pump that asked first: neither
/// `Clone` nor `Copy`, given back by its stage, which follows its claim with
/// no await between.
#[derive(Debug)]
pub(super) struct StepGrant {
    to: CellId,
}

/// A fresh step that did not stage: a pump waits, or no route slot beyond
/// the grants given is free. Nothing was minted, inserted or staged.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct StepPaced;

/// A result's route: the entry it reaches, and whether the pump at the
/// peer's step list's head is to be woken to its grant.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Routed {
    pub(super) route: StepRoute,
    pub(super) grant: bool,
}

impl PlaneFabric {
    /// Stages a stream's Next or Cancel toward its producer (ADR-0229 D3,
    /// D4): decided read-only, then acted with no refusal: the token minted, the route inserted,
    /// the frame staged.
    ///
    /// # Errors
    /// [`StepPaced`] for a fresh step behind a waiter or with no slot
    /// beyond the grants given; a grant never refuses.
    pub(super) fn stream_step(
        &mut self,
        turn: StepTurn,
        route: StepRoute,
        step: OwedStep,
    ) -> Result<(), StepPaced> {
        if !self.steps.admits(&turn) {
            return Err(StepPaced);
        }
        let to = turn.to();
        if let StepTurn::Granted(grant) = turn {
            self.give_grant(grant);
        }
        let token = self.steps.mint(to);
        let progress = ProgressToken(token.0);
        self.insert_route(to, token, route);
        let OwedStep { stream, sequence, action } = step;
        let staged = self.fabric.stream_step(to, progress, stream, sequence, action);
        debug_assert!(staged.is_ok(), "the fabric's free credits cover the table's free slots");
        self.assert_ledgers(to);
        #[cfg(feature = "test-support")]
        {
            self.steps.last = Some(LastStep { to, route, step, duplicated: false });
        }
        Ok(())
    }

    /// A producer's answer to a step toward its consumer `to`: infallible,
    /// on the ring headroom the relation reserves for the peer's progress
    /// requests (ADR-0229 D3). Only a document's stream answers one, so a
    /// slim build has no caller.
    #[cfg(feature = "doc")]
    pub(super) fn stream_result(
        &mut self,
        to: CellId,
        progress: ProgressToken,
        stream: inf_fabric::StreamId,
        sequence: u64,
        result: inf_fabric::StreamResult<'_>,
    ) {
        #[cfg(feature = "test-support")]
        self.send_stray_for_sim(to, stream, sequence, &result);
        self.fabric.stream_result(to, progress, stream, sequence, result);
        #[cfg(feature = "test-support")]
        {
            self.stray.answered = Some((to, progress));
        }
    }

    /// A pump that did not stage joins `to`'s step list's tail.
    pub(super) fn join_step(&mut self, to: CellId) {
        self.steps.peer(to).waiting += 1;
    }

    /// A pump woken on `to`'s step list claims the grant offered there; a
    /// wake with none claims nothing and waits again.
    pub(super) fn claim_step(&mut self, to: CellId) -> Option<StepGrant> {
        let peer = self.steps.peer(to);
        if peer.offered == 0 {
            return None;
        }
        debug_assert!(peer.waiting >= peer.offered, "an offer has a waiter to claim it");
        peer.offered -= 1;
        peer.waiting -= 1;
        peer.held += 1;
        Some(StepGrant { to })
    }

    /// A waiting pump leaves `to`'s step list, dropped: an offer no waiter
    /// is left to claim returns its slot (the list's baton passes the wake
    /// to the next waiter, who claims it).
    pub(super) fn leave_step_wait(&mut self, to: CellId) {
        let peer = self.steps.peer(to);
        debug_assert!(peer.waiting > 0, "a pump leaves a list it joined");
        peer.waiting -= 1;
        if peer.offered > peer.waiting {
            peer.offered -= 1;
        }
    }

    /// `reply_stray_results`, per cell.
    pub(super) fn stray_results(&self) -> u64 {
        self.steps.strays
    }

    /// Routes out toward `peer`, pumps waiting and grants given.
    #[cfg(test)]
    pub(super) fn steps_for_sim(&self, peer: CellId) -> (u32, u32, u32) {
        let at = self.steps.peers[usize::from(peer.0)];
        (at.out, at.waiting - at.offered, at.granted())
    }

    /// The test build's duplicate of the last step staged, a peer's fault
    /// no shipped build makes: its stream, sequence and action under a
    /// token and route of its own, staged once. False, and nothing staged,
    /// with no step staged, its duplicate staged already, or no slot free.
    #[cfg(feature = "test-support")]
    pub(super) fn step_twice_for_sim(&mut self) -> bool {
        let Some(last) = self.steps.last.filter(|last| !last.duplicated) else {
            return false;
        };
        let staged = self.stream_step(StepTurn::Fresh(last.to), last.route, last.step);
        self.steps.last = Some(LastStep { duplicated: true, ..last });
        staged.is_ok()
    }

    /// The test build's stray (`stray_result_for_sim`), a peer's fault no
    /// shipped build makes: the next chunk this cell answers is sent first
    /// under the last token it answered toward that consumer, a spent one,
    /// with the step's stream and sequence and other bytes. Its key names
    /// no route at the consumer, beside the step's own route out.
    #[cfg(feature = "test-support")]
    pub(super) fn stray_result_for_sim(&mut self) {
        self.stray.armed = true;
    }

    /// Sends the armed stray ahead of `result`, once, if it is a chunk
    /// toward the peer this cell last answered.
    #[cfg(feature = "test-support")]
    fn send_stray_for_sim(
        &mut self,
        to: CellId,
        stream: inf_fabric::StreamId,
        sequence: u64,
        result: &inf_fabric::StreamResult<'_>,
    ) {
        let inf_fabric::StreamResult::Chunk(chunk) = result else { return };
        let Some((peer, spent)) = self.stray.answered.filter(|_| self.stray.armed) else {
            return;
        };
        if peer != to {
            return;
        }
        let other = vec![b'~'; chunk.bytes().len()];
        let Ok(stray) = inf_fabric::Chunk::new(chunk.last(), &other) else { return };
        self.stray.armed = false;
        let stray = inf_fabric::StreamResult::Chunk(stray);
        self.fabric.stream_result(to, spent, stream, sequence, stray);
    }

    /// The plant `close_frees`: a close frees its connection's routes with
    /// their steps still out, each peer's tokens scanned from the first.
    /// The peer's count is left, so I24's two ledgers still agree once the
    /// step's result is counted a stray.
    #[cfg(inf_canary_reply_route_close_frees)]
    pub(super) fn close_frees_for_plant(&mut self, conn: ConnKey) {
        let StepRoutes { map, peers, .. } = &mut self.steps;
        let Some(map) = map.as_mut() else { return };
        for (peer, at) in peers.iter().enumerate() {
            let Ok(peer) = u16::try_from(peer) else { return };
            for token in 1..=at.minted {
                let key = StepRoutes::key(CellId(peer), token);
                if map.get(key).is_some_and(|route| route.conn == conn) {
                    map.remove(key);
                }
            }
        }
    }

    fn give_grant(&mut self, grant: StepGrant) {
        let peer = self.steps.peer(grant.to);
        debug_assert!(peer.held > 0, "a grant claimed is held");
        peer.held -= 1;
    }

    /// The insert under a key no route holds: `Occupied` is a defect, never
    /// a replace (I24, class `I`); `Full` is derived never, the peer's
    /// count having been tested.
    fn insert_route(&mut self, to: CellId, token: StepToken, route: StepRoute) {
        let map = self.steps.map.as_mut().expect("a node of one cell has no credit to stage");
        let slot = match map.admit(StepRoutes::key(to, token.0)) {
            Admission::Vacant(slot) => slot,
            Admission::Occupied(_) => panic!("a step's key names one route at most"),
            Admission::Full => unreachable!("a peer's routes are at most its credits"),
        };
        slot.publish(route);
        self.steps.peer(to).out += 1;
    }

    /// I24's assert: a peer's routes and the fabric's free credits toward it
    /// sum to the pair's count and the strays it raised.
    fn assert_ledgers(&self, peer: CellId) {
        let at = self.steps.peers[usize::from(peer.0)];
        debug_assert!(at.out <= self.steps.credits, "a peer's routes are at most its credits");
        debug_assert_eq!(
            u64::from(at.out) + u64::from(self.fabric.progress_available(peer)),
            u64::from(self.steps.credits) + u64::from(at.strays),
            "the table's routes and the fabric's free credits are one ledger's two halves",
        );
    }
}

#[cfg(test)]
#[path = "step_routes_tests.rs"]
mod step_routes_tests;

#[cfg(test)]
mod tests {
    use core::cell::Cell;
    use core::pin::pin;
    use core::task::{Context, Poll, Waker};

    use inf_fabric::{ApplyArgs, FabricToken, LaneNumber, Mesh, MeshConfig, Outcome};
    use inf_foundation::bounded::CapCensus;
    use inf_foundation::{CellId, KeySlot};

    use super::{
        FanLegRefused, FanLegs, MeshConfigRefused, Paced, PlaneFabric, PointOp, PubFanArgv, Turn,
        checked_mesh_config,
    };
    use crate::limits::FABRIC_PROGRESS_CREDITS_PER_PEER;
    use inf_fabric::limits::PROGRESS_CREDITS_PER_RING;

    const PEER: CellId = CellId(1);

    /// A two-cell mesh of 16 ring slots and four credits, which both the
    /// fabric's relation and its successor with a progress term admit: the
    /// plane on cell 0, and cell 1's raw handle to answer it.
    fn two_cells() -> (PlaneFabric, super::FanReserve, inf_fabric::CellFabric) {
        let mut cells = Mesh::new(
            2,
            MeshConfig {
                ring_capacity: 16,
                data_credits: 4,
                progress_credits: PROGRESS_CREDITS_PER_RING,
            },
        );
        let peer = cells.pop().expect("two cells");
        let (census, _mark) = CapCensus::new(CellId(0));
        let (plane, reserve) =
            PlaneFabric::new(cells.pop().expect("two cells"), &census).expect("built");
        (plane, reserve, peer)
    }

    fn apply(plane: &mut PlaneFabric) -> PointOp<'static> {
        PointOp::apply(
            plane.next_token(),
            KeySlot::new(0).expect("slot 0"),
            2,
            ApplyArgs::EMPTY,
            true,
        )
    }

    fn leg(plane: &mut PlaneFabric) -> super::FanLegOp<'static> {
        let token = plane.next_token();
        PubFanArgv::new(b"chan", b"payload", None).op(token, 2)
    }

    /// A fan with no leg left to await settles on its first poll.
    fn settle(legs: FanLegs<'_, '_>) {
        let mut settled = pin!(legs.settle(|_| {}));
        let poll = settled.as_mut().poll(&mut Context::from_waker(Waker::noop()));
        assert!(matches!(poll, Poll::Ready(())), "a fan with no waiter settles at once");
    }

    /// A general `SET`-shaped apply carrying `value`, toward the peer.
    fn set_of<'a>(plane: &mut PlaneFabric, argv: &'a [&'a [u8]]) -> PointOp<'a> {
        let token = plane.next_token();
        let args = ApplyArgs::new(argv).expect("three slices");
        PointOp::apply(token, KeySlot::new(0).expect("slot 0"), 2, args, false)
    }

    /// The peer answers every op it reads; the plane drains the replies,
    /// which settle their charges, and hands its pairs' wakes back.
    fn answer_all(
        plane: &mut PlaneFabric,
        peer: &mut inf_fabric::CellFabric,
    ) -> Vec<super::PairWake> {
        plane.flush();
        let mut tokens = Vec::new();
        peer.drain(64, |_, op| {
            if let inf_fabric::Op::Apply { token, .. } = op {
                tokens.push(token);
            }
        });
        for token in tokens {
            peer.reply(CellId(0), token, &Outcome::Ok);
        }
        peer.flush();
        plane.drain(64, |_, _, _| {});
        let mut wakes = Vec::new();
        plane.wakes(|at, wake| {
            assert_eq!(at, PEER);
            wakes.push(wake);
        });
        wakes
    }

    /// F1's pair oracle at the account (ADR-0212 D7): a staged op holds
    /// its encoded frame, exactly, until its reply drains, and the cell's
    /// gauge and its high water read it.
    #[test]
    fn a_staged_op_holds_its_frame_until_its_reply_drains() {
        let (mut plane, _reserve, mut peer) = two_cells();
        let argv: [&[u8]; 3] = [b"SET", b"key", b"value"];
        let mut op = set_of(&mut plane, &argv);
        let frame = inf_fabric::encoded_len(&op.op) as u64;
        assert_eq!(plane.stage_general(Turn::Fresh(PEER), &mut op), Ok(()));
        assert_eq!(plane.request_bytes(), (frame, frame), "the pair charge is the frame");
        assert!(answer_all(&mut plane, &mut peer).is_empty(), "no waiter to wake");
        assert_eq!(plane.request_bytes(), (0, frame), "the drained reply settled it");
    }

    /// The pair's bytes and its FIFO (ADR-0212 D7, K19): a frame past
    /// `k × Fmax` waits as the FIFO's head, a later small frame that fits
    /// waits behind it, a settled charge wakes the head, and only then does
    /// the small frame go. An empty pair admits a frame of any size.
    #[test]
    fn a_frame_that_does_not_fit_waits_and_no_later_frame_passes_it() {
        let (mut plane, _reserve, mut peer) = two_cells();
        let big = vec![b'v'; 20 << 20];
        let large: [&[u8]; 3] = [b"SET", b"a", &big[..13 << 20]];
        let first: [&[u8]; 3] = [b"SET", b"b", &big];
        let small: [&[u8]; 3] = [b"SET", b"c", b"x"];
        let mut op = set_of(&mut plane, &first);
        assert_eq!(plane.stage_general(Turn::Fresh(PEER), &mut op), Ok(()));
        let mut waiter = set_of(&mut plane, &large);
        assert_eq!(plane.stage_general(Turn::Fresh(PEER), &mut waiter), Err(Paced::Bytes));
        let head = plane.join(PEER).expect("the first waiter holds the head");
        let mut later = set_of(&mut plane, &small);
        assert_eq!(
            plane.stage_general(Turn::Fresh(PEER), &mut later),
            Err(Paced::Behind),
            "a later frame that fits passed an older waiter"
        );
        assert_eq!(plane.stage_general(Turn::Head(&head), &mut waiter), Err(Paced::Bytes));
        assert_eq!(answer_all(&mut plane, &mut peer), [super::PairWake::Head]);
        assert_eq!(plane.stage_general(Turn::Head(&head), &mut waiter), Ok(()));
        assert!(!plane.leave_head(head), "no waiter behind the head");
        assert_eq!(plane.stage_general(Turn::Fresh(PEER), &mut later), Ok(()));
        answer_all(&mut plane, &mut peer);
        // An empty pair admits one frame past its capacity, whatever its
        // size: a frame parsed before the bound was lowered still goes.
        let past = vec![b'v'; 33 << 20];
        let whole: [&[u8]; 3] = [b"SET", b"d", &past];
        let mut op = set_of(&mut plane, &whole);
        assert!(inf_fabric::encoded_len(&op.op) as u64 > plane.capacity);
        assert_eq!(plane.stage_general(Turn::Fresh(PEER), &mut op), Ok(()));
        let mut after = set_of(&mut plane, &small);
        assert_eq!(plane.stage_general(Turn::Fresh(PEER), &mut after), Err(Paced::Bytes));
    }

    /// The FIFO's promotion: the head's leaving wakes the oldest waiter
    /// behind it, which claims the head; a waiter never promoted claims
    /// nothing.
    #[test]
    fn the_heads_leaving_promotes_the_oldest_waiter() {
        let (mut plane, _reserve, _peer) = two_cells();
        let head = plane.join(PEER).expect("the first waiter holds the head");
        assert!(plane.join(PEER).is_none(), "the second waits behind the head");
        assert!(plane.claim(PEER).is_none(), "nothing promoted yet");
        assert!(plane.leave_head(head), "the head's leaving promotes the next");
        let head = plane.claim(PEER).expect("the promoted waiter claims the head");
        assert!(!plane.leave_head(head), "the last waiter leaves no one to promote");
        // A promoted waiter dropped before its claim, with no one behind:
        // the head is free for the next send that waits.
        let head = plane.join(PEER).expect("a free head");
        assert!(plane.join(PEER).is_none());
        assert!(plane.leave_head(head));
        plane.leave_behind(PEER);
        assert!(plane.join(PEER).is_some(), "a stranded promotion would hold the head");
    }

    /// The head is a token (ADR-0212 D7, K19's class): a pair grants one at
    /// a time, to the waiter `join` found the FIFO free for or `claim`
    /// found promoted. A waiter granted none, or a waiter woken with no
    /// promotion, stages only as a fresh send, behind every waiter, until
    /// the head's leaving hands it the one token.
    #[test]
    fn a_head_is_claimed_only_by_the_waiter_its_token_was_granted_to() {
        let (mut plane, _reserve, mut peer) = two_cells();
        let big = vec![b'v'; 20 << 20];
        let first: [&[u8]; 3] = [b"SET", b"a", &big];
        let held: [&[u8]; 3] = [b"SET", b"b", &big[..16 << 20]];
        let small: [&[u8]; 3] = [b"SET", b"c", b"x"];
        let mut op = set_of(&mut plane, &first);
        assert_eq!(plane.stage_general(Turn::Fresh(PEER), &mut op), Ok(()));
        let mut older = set_of(&mut plane, &held);
        assert_eq!(plane.stage_general(Turn::Fresh(PEER), &mut older), Err(Paced::Bytes));
        let head = plane.join(PEER).expect("a free FIFO grants its head");
        let mut behind = set_of(&mut plane, &small);
        assert_eq!(plane.stage_general(Turn::Fresh(PEER), &mut behind), Err(Paced::Behind));
        assert!(plane.join(PEER).is_none(), "a second waiter is granted no head");
        assert!(plane.claim(PEER).is_none(), "a wake with no promotion claims no head");
        // The waiter behind, woken before the head left, still holds no
        // token: its only stage is a fresh one, which waits.
        assert_eq!(answer_all(&mut plane, &mut peer), [super::PairWake::Head]);
        assert_eq!(plane.stage_general(Turn::Fresh(PEER), &mut behind), Err(Paced::Behind));
        assert_eq!(plane.stage_general(Turn::Head(&head), &mut older), Ok(()));
        assert!(plane.leave_head(head), "the head's leaving promotes the waiter behind");
        let next = plane.claim(PEER).expect("the promoted waiter is granted the token");
        assert!(plane.claim(PEER).is_none(), "one token a pair");
        assert_eq!(plane.stage_general(Turn::Head(&next), &mut behind), Ok(()));
        assert!(!plane.leave_head(next));
    }

    /// A fan leg's bytes are the fan lane's (ADR-0212 D7, K16): with the
    /// general bytes full, a leg of any size still stages on the fan's
    /// credit, and its charge settles at its reply's drain.
    #[test]
    fn a_fan_leg_never_waits_on_general_bytes() {
        let (mut plane, mut reserve, mut peer) = two_cells();
        let big = vec![b'v'; 20 << 20];
        let first: [&[u8]; 3] = [b"SET", b"b", &big];
        let second: [&[u8]; 3] = [b"SET", b"a", &big[..13 << 20]];
        let mut op = set_of(&mut plane, &first);
        assert_eq!(plane.stage_general(Turn::Fresh(PEER), &mut op), Ok(()));
        let mut full = set_of(&mut plane, &second);
        assert_eq!(plane.stage_general(Turn::Fresh(PEER), &mut full), Err(Paced::Bytes));
        let refused = Cell::new(0);
        let mut legs = FanLegs::open(&mut reserve, &refused);
        let token = plane.next_token();
        let leg = PubFanArgv::new(b"chan", &big[..16 << 20], None).op(token, 2);
        assert_eq!(plane.stage_fan_leg(&mut legs, PEER, &leg), Ok(()), "the leg waited on bytes");
        assert_eq!(refused.get(), 0);
        settle(legs);
        answer_all(&mut plane, &mut peer);
        assert_eq!(plane.request_bytes().0, 0, "the leg's and the op's charges settled");
    }

    /// `Fmax` under a lowered key (ADR-0212 D7, K18): the frame bound at
    /// its floor still holds a move's put of a maximum value under a
    /// maximum key, so a pair holds `k` program frames whatever the key.
    #[test]
    fn a_lowered_key_keeps_two_program_frames_a_pair() {
        let value = vec![b'v'; inf_store::MAX_VAL_LEN];
        let key = vec![b'k'; inf_store::MAX_KEY_LEN];
        let deadline = u64::MAX.to_string();
        let put: [&[u8]; 5] = [b"INF.PUT", &key, &value, deadline.as_bytes(), b"NX"];
        let args = ApplyArgs::new(&put).expect("five slices");
        let op = inf_fabric::Op::ApplyNs {
            token: FabricToken(1),
            slot: KeySlot::new(0).expect("slot 0"),
            cmd: 2,
            ns: 16,
            args,
            program: true,
            lane: LaneNumber::default(),
        };
        let lowered = inf_wire::ParserLimits::for_bulk_cap(1 << 20).max_frame_bytes;
        let fmax = crate::limits::frame_bytes_max(lowered);
        assert!(inf_fabric::encoded_len(&op) as u64 <= fmax, "a program frame passes Fmax");
        let (mut plane, _reserve, _peer) = two_cells();
        plane.set_frame_bound(lowered);
        assert_eq!(plane.capacity, 2 * fmax);
        assert!(plane.capacity >= 2 * inf_fabric::encoded_len(&op) as u64);
    }

    /// Each general stage, of each point shape, costs exactly one
    /// credit; the stage that would take the reserve is refused with the
    /// fabric's own `NoCredit`, and a fan leg then takes the last credit.
    #[test]
    fn a_general_stage_keeps_the_reserve_and_a_leg_takes_it() {
        let (mut plane, mut reserve, _peer) = two_cells();
        let refused = Cell::new(0);
        let token = plane.next_token();
        let mut ops = [
            apply(&mut plane),
            PointOp::apply_ns(
                token,
                KeySlot::new(0).expect("slot 0"),
                2,
                16,
                ApplyArgs::EMPTY,
                true,
                LaneNumber::default(),
            ),
            PointOp::adopt_conn(plane.next_token(), 7),
        ];
        for (stage, op) in ops.iter_mut().enumerate() {
            let before = plane.fabric.credits(PEER);
            assert_eq!(plane.stage_general(Turn::Fresh(PEER), op), Ok(()), "stage {stage}");
            assert_eq!(plane.fabric.credits(PEER), before - 1, "stage {stage} costs one credit");
        }
        let mut fourth = apply(&mut plane);
        assert_eq!(plane.stage_general(Turn::Fresh(PEER), &mut fourth), Err(Paced::NoCredit));
        let mut legs = FanLegs::open(&mut reserve, &refused);
        let op = leg(&mut plane);
        assert_eq!(plane.stage_fan_leg(&mut legs, PEER, &op), Ok(()));
        assert_eq!(plane.fabric.credits(PEER), 0, "the leg took the reserved credit");
        assert_eq!(refused.get(), 0);
        settle(legs);
    }

    /// A second leg to one peer in one fan is refused, nothing staged,
    /// and the refused leg's op then stages on the general path.
    #[test]
    fn a_second_leg_to_one_peer_is_refused_then_staged_general() {
        let (mut plane, mut reserve, _peer) = two_cells();
        let refused = Cell::new(0);
        let mut legs = FanLegs::open(&mut reserve, &refused);
        let first = leg(&mut plane);
        assert_eq!(plane.stage_fan_leg(&mut legs, PEER, &first), Ok(()));
        let second = leg(&mut plane);
        let before = plane.fabric.credits(PEER);
        assert_eq!(plane.stage_fan_leg(&mut legs, PEER, &second), Err(FanLegRefused::NotAscending));
        assert_eq!(plane.fabric.credits(PEER), before, "a refused leg stages nothing");
        assert_eq!(refused.get(), 1, "the refusal is counted once");
        assert_eq!(plane.stage_general(Turn::Fresh(PEER), &mut second.into_general()), Ok(()));
        assert_eq!(plane.fabric.credits(PEER), before - 1);
        settle(legs);
    }

    /// Once a fan settles and its leg's reply is drained, the leg's
    /// credit is back and the next fan's leg stages on it.
    #[test]
    fn a_settled_fans_credit_returns_for_the_next_fan() {
        let (mut plane, mut reserve, mut peer) = two_cells();
        let refused = Cell::new(0);
        for _ in 0..3 {
            let mut op = apply(&mut plane);
            assert_eq!(plane.stage_general(Turn::Fresh(PEER), &mut op), Ok(()));
        }
        let mut legs = FanLegs::open(&mut reserve, &refused);
        let op = leg(&mut plane);
        assert_eq!(plane.stage_fan_leg(&mut legs, PEER, &op), Ok(()));
        settle(legs);
        assert_eq!(plane.fabric.credits(PEER), 0);
        plane.flush();
        let mut leg_token: Option<FabricToken> = None;
        peer.drain(16, |_, op| {
            if let inf_fabric::Op::Apply { token, args, .. } = op
                && args.as_slice().first() == Some(&&b"INF.PUBFAN"[..])
            {
                leg_token = Some(token);
            }
        });
        let token = leg_token.expect("the leg reached the peer");
        peer.reply(CellId(0), token, &Outcome::Int(1));
        peer.flush();
        plane.drain(16, |_, _, _| {});
        assert_eq!(plane.fabric.credits(PEER), 1, "the leg's credit is back");
        let mut legs = FanLegs::open(&mut reserve, &refused);
        let op = leg(&mut plane);
        assert_eq!(plane.stage_fan_leg(&mut legs, PEER, &op), Ok(()));
        settle(legs);
        assert_eq!(refused.get(), 0, "no leg of either fan was refused");
    }

    /// Each case is one on which the fabric's relation and its successor
    /// with a progress term agree, so no verdict here rests on a copy of
    /// the relation; the boundary case reads the fabric's function.
    #[test]
    fn checked_mesh_config_refuses_each_shape_and_reads_the_fabric_relation() {
        let one = PROGRESS_CREDITS_PER_RING;
        assert!(checked_mesh_config(8, 2, one).is_ok());
        assert!(checked_mesh_config(4096, 1024, FABRIC_PROGRESS_CREDITS_PER_PEER).is_ok());
        assert_eq!(
            checked_mesh_config(8, 1, one).err(),
            Some(MeshConfigRefused::BelowFanReserve { data_credits: 1, floor: 2 })
        );
        assert_eq!(
            checked_mesh_config(8, 5, one).err(),
            Some(MeshConfigRefused::NoReplyHeadroom {
                ring_capacity: 8,
                data_credits: 5,
                progress_credits: one
            })
        );
        assert_eq!(
            checked_mesh_config(8, 2, 0).err(),
            Some(MeshConfigRefused::NoReplyHeadroom {
                ring_capacity: 8,
                data_credits: 2,
                progress_credits: 0
            }),
            "a mesh with no progress credit fails the ring check"
        );
        assert_eq!(
            checked_mesh_config(12, 2, one).err(),
            Some(MeshConfigRefused::RingNotPowerOfTwo { ring_capacity: 12 })
        );
        for data_credits in [3, 4] {
            let boundary = MeshConfig { ring_capacity: 8, data_credits, progress_credits: one };
            assert_eq!(
                checked_mesh_config(8, data_credits, one).is_ok(),
                boundary.has_reply_headroom()
            );
        }
        // The ceiling of a peer's parked work (ADR-0177 D6): 1,536 credits
        // pass, 1,537 are refused before the ring relation is read.
        assert!(checked_mesh_config(4096, 1_536, FABRIC_PROGRESS_CREDITS_PER_PEER).is_ok());
        assert_eq!(
            checked_mesh_config(4096, 1_537, FABRIC_PROGRESS_CREDITS_PER_PEER).err(),
            Some(MeshConfigRefused::AboveCeiling { data_credits: 1_537, ceiling: 1_536 })
        );
    }
}
