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
//! charge returns when the op's first outcome drains at this cell, found by
//! its gate holder's index ([`Charges`]). A general op fits while the pair's
//! general bytes and its frame fit `k × Fmax`, or while the pair's general
//! lane holds none, a fan leg in flight or not, so every frame is attainable;
//! a send that may not go waits in one of the pair's three lines, each of
//! which grants its oldest waiter alone
//! ([`super::pair`]). A fan leg is charged to the pair's fan lane,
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
    ProgressToken, SendError, StreamAction, encoded_len,
};
use inf_foundation::bounded::{
    Admission, Cap, CapCensus, CapError, CappedMap, MapBuilt, MapRetired, VacantSlot,
};
use inf_foundation::{CellId, KeySlot};
use inf_runtime::GateWait;
use inf_runtime::gate::gate_key_holder;
use inf_store::SlotRouter;

use super::pair::{
    Asks, Bounds, GENERAL_CREDITS_NEEDED, Lane, Line, Pace, Paced, PairBytes, PairHead, PairWake,
    Turn,
};
use super::stream_budget::{EntryIndex, EntryTaken, OwedStep, Owes};
use super::stream_cursor::StepCursor;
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
    /// Each in-flight data op's charge, settled when its first outcome
    /// drains: `None` on a node of one cell, which sends none.
    charges: Option<Charges>,
    /// What every pair measures a general op against.
    bounds: Bounds,
    /// The peers whose charges settled in the drain under way, each once.
    due: Vec<CellId>,
    /// `fabric_request_bytes`: the sum of this cell's pair accounts as an
    /// origin, and its high water.
    request_bytes: u64,
    request_bytes_max: u64,
    /// The routes of this cell's steps out, and each peer's counts.
    steps: StepRoutes,
    /// Which connection's stream steps next toward each peer.
    cursor: StepCursor,
    /// `reply_eager_over_chunk`, per cell.
    eager_over_chunk: u64,
    /// `reply_stream_keeps`, per cell.
    keeps: u64,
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
    /// `holders` is the cap the cell's fabric gate is built at, whose keys the
    /// charges lie under. The step cursor covers `conn_slots` connections.
    ///
    /// # Errors
    /// The charges' refusal (`CapError`), before the cell serves: the column's
    /// reserve, or the map's cap or build.
    pub(super) fn new(
        fabric: CellFabric,
        holders: Option<Cap>,
        conn_slots: u32,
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
            Some(cap) => Some(Charges::build(cap, holders, census)?),
            None => None,
        };
        let cells = fabric.cells();
        let pairs = (0..cells).map(|_| PairBytes::EMPTY).collect();
        let default_frame = inf_wire::ParserLimits::default().max_frame_bytes;
        let capacity = pair_capacity(frame_bytes_max(default_frame));
        let bounds = Bounds::new(fabric.data_credits(), capacity);
        let steps = StepRoutes::new(&fabric, census)?;
        let cursor = StepCursor::new(cells, fabric.cell(), conn_slots);
        let plane = PlaneFabric {
            fabric,
            pairs,
            charges,
            bounds,
            due: Vec::with_capacity(usize::from(cells)),
            request_bytes: 0,
            request_bytes_max: 0,
            steps,
            cursor,
            eager_over_chunk: 0,
            keeps: 0,
            #[cfg(feature = "test-support")]
            stray: StrayForSim::default(),
        };
        Ok((plane, FanReserve { _sealed: () }))
    }

    /// Stages a general op toward its peer with its [`PairCharge`], the one
    /// path of a general send: only if the publish fan's reserve stays free
    /// after it, only at its turn in its line of the pair, and only within
    /// the bounds of its [`Pace`] ([`PairBytes::admits`]). Each funnel answers
    /// a refusal as it answered a missing credit: `send_apply` and
    /// `send_apply_ns` wait in the pair's line, `try_send_apply` falls back to
    /// the async path, and the accept hand-off keeps the socket local.
    ///
    /// # Errors
    /// [`Paced`]: why the op waits. Nothing is staged or charged.
    #[inline]
    pub(super) fn stage_general(
        &mut self,
        turn: Turn<'_>,
        op: &mut PointOp<'_>,
    ) -> Result<(), Paced> {
        let to = turn.to();
        let (asks, credits) = (op.asks(), self.fabric.credits(to));
        self.pairs[usize::from(to.0)].admits(turn, asks, credits, &self.bounds)?;
        let lane = Lane::of(asks.pace);
        let opener = op.opener.as_deref_mut();
        self.charge_and_send(to, &op.op, &op.charge, lane, opener)?;
        // A point op cost one credit, so the reserve is still free. This
        // reads it on a stage made at the floor; the unit test reads that
        // each stage costs exactly one at any count.
        debug_assert!(
            cfg!(inf_canary_reserve_unguarded) || self.fabric.credits(to) >= FAN_RESERVE_PER_PEER,
            "a general op took the publish fan's reserved credit"
        );
        Ok(())
    }

    /// Whether more than half of the general credits toward `to` are free and
    /// no send waits: a send of any pace but a blob write's goes now, if its
    /// bytes fit.
    #[inline]
    pub(super) fn clear_toward(&self, to: CellId) -> bool {
        self.half_free(to) && self.pairs[usize::from(to.0)].waiting() == 0
    }

    /// Whether more than half of the general credits toward `to` are free.
    #[inline]
    pub(super) fn half_free(&self, to: CellId) -> bool {
        self.bounds.half_free(self.fabric.credits(to))
    }

    /// The peer where the op sent under `token` is un-replied: it holds its
    /// charge until its first outcome drains here.
    pub(super) fn unreplied_peer(&self, token: FabricToken) -> Option<CellId> {
        self.charges.as_ref()?.peer(token.0)
    }

    /// Sends `op` toward `to` and records its charge under its token, in
    /// one step: the charge's place is found first, so a send never leaves its
    /// charge unrecorded, and a refused send leaves no charge. The op's stream
    /// entry goes with the charge once it left, and not before.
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
        let key = op_token(op).0;
        debug_assert!(
            !charges.holder_charged(key),
            "a holder's index is minted again only once its charge returned"
        );
        let Some(place) = charges.place(key) else {
            // Derived never: a live token is unique, and each op in flight
            // holds one of the `(cells − 1) × d` credits.
            debug_assert!(false, "an in-flight token is charged once, under the cap");
            return Err(Paced::NoCredit);
        };
        match fabric.send(to, op) {
            Ok(()) => {}
            Err(SendError::NoCredit { .. }) => return Err(Paced::NoCredit),
        }
        place.publish(InFlight { bytes, lane, to, opener: opener.and_then(Option::take) });
        pairs[usize::from(to.0)].charge(lane, bytes);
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
        charges: &mut Option<Charges>,
        request_bytes: &mut u64,
        due: &mut Vec<CellId>,
        from: CellId,
        (token, outcome): (FabricToken, &Outcome<'_>),
    ) -> Option<Opener> {
        let charge = charges.as_mut().and_then(|charges| charges.take(token.0))?;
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
        pair.settle(charge.lane, charge.bytes);
        *request_bytes -= charge.bytes;
        if !pair.due {
            pair.due = true;
            due.push(charge.to);
        }
        charge.opener
    }

    /// Hands each pair that settled a charge in the last drain to `each` with
    /// the one waiter it wakes ([`PairBytes::next`]), if it has one that may
    /// go; whether that waiter goes or stays, it names the next.
    pub(super) fn wakes(&mut self, mut each: impl FnMut(CellId, PairWake)) {
        let PlaneFabric { fabric, pairs, bounds, due, .. } = self;
        for peer in due.drain(..) {
            let pair = &mut pairs[usize::from(peer.0)];
            pair.due = false;
            if pair.waiting() == 0 {
                continue;
            }
            if let Some(wake) = pair.next(fabric.credits(peer), bounds) {
                each(peer, wake);
            }
        }
    }

    /// A send refused at its turn takes a place in its line toward `to`: its
    /// ticket, and the head's token when no waiter holds it.
    pub(super) fn join(&mut self, to: CellId, asks: Asks) -> (u64, Option<PairHead>) {
        self.pairs[usize::from(to.0)].join(to, asks)
    }

    /// A waiter woken behind its line's head claims the head it was promoted
    /// to, its token; a wake with no promotion claims nothing. The plane's
    /// one caller writes the token into the send's place in the line, whose
    /// drop gives it back, as `join`'s caller does.
    pub(super) fn claim(&mut self, to: CellId, ticket: u64, asks: Asks) -> Option<PairHead> {
        self.pairs[usize::from(to.0)].claim(to, ticket, asks)
    }

    /// The head leaves its line, staged, refused or dropped, giving its token
    /// back; the waiter to wake now, if one may go.
    #[must_use]
    pub(super) fn leave_head(&mut self, head: PairHead) -> Option<PairWake> {
        let to = Turn::Head(&head).to();
        let credits = self.fabric.credits(to);
        self.pairs[usize::from(to.0)].leave_head(head, credits, &self.bounds)
    }

    /// A waiter behind the head of `line` toward `to` leaves it, refused or
    /// dropped; the waiter to wake now, if one may go.
    #[must_use]
    pub(super) fn leave_behind(&mut self, to: CellId, line: Line) -> Option<PairWake> {
        let credits = self.fabric.credits(to);
        self.pairs[usize::from(to.0)].leave_behind(line, credits, &self.bounds)
    }

    /// The head of `line` toward `to` was refused again and parks: the waiter
    /// to wake in its place, if one may go.
    #[must_use]
    pub(super) fn stays(&self, to: CellId, line: Line) -> Option<PairWake> {
        let next = self.pairs[usize::from(to.0)].next(self.fabric.credits(to), &self.bounds);
        next.filter(|&wake| wake != PairWake::Head(line))
    }

    /// Reads `Fmax` from the parser's frame bound, at the MAINTAIN that
    /// pushes the parser limits: every pair's capacity becomes `k × Fmax`.
    /// A lowered bound shrinks it, never below `k` program frames, and
    /// refuses nothing: bytes already in flight past it drain, and a frame
    /// waits until it fits or its pair's general lane holds none.
    pub(super) fn set_frame_bound(&mut self, max_frame_bytes: usize) {
        self.bounds.set_capacity(pair_capacity(frame_bytes_max(max_frame_bytes)));
    }

    /// The data credits free toward `peer`: the simulator's reading, as
    /// [`pair_for_sim`](Self::pair_for_sim)'s.
    pub(super) fn credits_for_sim(&self, peer: CellId) -> u32 {
        self.fabric.credits(peer)
    }

    /// One pair's bytes in flight, both lanes, and the sends that wait in its
    /// lines: the simulator's reading between iterations, never the data
    /// plane's.
    pub(super) fn pair_for_sim(&self, peer: CellId) -> (u64, u32) {
        let pair = &self.pairs[usize::from(peer.0)];
        (pair.in_flight(), pair.waiting())
    }

    /// The sends that wait in one line of a pair.
    pub(super) fn line_for_sim(&self, peer: CellId, line: Line) -> u32 {
        self.pairs[usize::from(peer.0)].waiting_in(line)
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
                Err(
                    Paced::NoCredit
                    | Paced::Behind
                    | Paced::Bytes
                    | Paced::Half
                    | Paced::Follows
                    | Paced::BlobWrites,
                ) => FanLegRefused::NoCredit,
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
        debug_assert_eq!(
            self.pairs[usize::from(to.0)].fan_bytes(),
            0,
            "one fan leg a peer in flight"
        );
        self.charge_and_send(to, &op.op, &op.charge, Lane::Fan, None)
    }

    /// Canary: a fan leg draws on the general bytes and, refused there,
    /// falls back to the general path's wait.
    #[cfg(inf_canary_pair_fan_leg_general)]
    fn stage_leg(&mut self, to: CellId, op: &FanLegOp<'_>) -> Result<(), Paced> {
        let asks = Asks { pace: Pace::First, bytes: op.charge.bytes };
        let credits = self.fabric.credits(to);
        self.pairs[usize::from(to.0)].admits(Turn::Fresh(to), asks, credits, &self.bounds)?;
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
        let PlaneFabric { fabric, pairs, charges, request_bytes, due, steps, cursor, .. } = self;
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
                    if let Some(route) = steps.take(from, *progress) {
                        cursor.credit_returned(from);
                        returned = Returned::Step(route);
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
    /// What its pair asks of it: [`Pace::First`], unless its funnel says more.
    pace: Pace,
    /// Where the stream entry taken for the op is held until its stage takes
    /// it (ADR-0249 D5): one whose reply is a fixed shape has none, and its
    /// reply opens no stream.
    opener: Option<&'a mut Option<Opener>>,
}

impl<'a> PointOp<'a> {
    fn new(op: Op<'a>) -> PointOp<'a> {
        let charge = PairCharge::request(&op);
        PointOp { op, charge, pace: Pace::First, opener: None }
    }

    /// The op goes at `pace`, set in place.
    pub(super) fn set_pace(&mut self, pace: Pace) {
        self.pace = pace;
    }

    /// What the op asks its pair for.
    pub(super) fn asks(&self) -> Asks {
        Asks { pace: self.pace, bytes: self.charge.bytes }
    }

    /// The op goes with the stream entry its connection took for it, left
    /// where it is held: the stage that sends the op alone takes it out.
    pub(super) fn set_opener(&mut self, opener: Option<&'a mut Option<Opener>>) {
        self.opener = opener;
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
    pub(super) const fn new(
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
    pub(super) fn op(&self, token: FabricToken, cmd: u8) -> FanLegOp<'_> {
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
        PointOp { op: self.op, charge: self.charge, pace: Pace::First, opener: None }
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
    Step(StepRoute),
    /// The stream entry of the op this first outcome answers.
    Entry(Opener),
}

/// An in-flight op's charge, under its token, with the pair it holds.
struct InFlight {
    bytes: u64,
    lane: Lane,
    to: CellId,
    /// The entry the op took, if its reply may be a stream.
    opener: Option<Opener>,
}

/// The charges of a cell's ops in flight (ADR-0249 D7), each released once, by
/// its op's whole key.
///
/// A key the cell's gate minted names a holder in its index field, and a holder
/// has one op out: the drain settles an op's charge before the gate may free
/// its holder. So the charge lies at that index of a column, found by no walk.
/// An accept hand-off's token comes from no gate, and its charge lies in the
/// map.
///
/// | A holder's place | An op is sent | An outcome drains |
/// |---|---|---|
/// | empty | the charge is held here | the map is asked, which has none |
/// | held under the op's key | never, by the rule above | the charge returns, the place empties |
/// | held under another key | never; if so, the map takes it | the map is asked; the place stands |
struct Charges {
    /// One place an index of the gate's holders, up to the highest that sent
    /// an op. Reserved whole before the cell serves, so its length rises with
    /// no allocation, and its pages are resident once an index reached them.
    by_holder: Vec<Option<HeldCharge>>,
    handoffs: CappedMap<u64, InFlight>,
}

/// A charge at its holder's index, the whole key of its op beside it.
struct HeldCharge {
    key: u64,
    charge: InFlight,
}

// A cell keeps one place for each holder its gate ever had out at once.
const _: () = assert!(size_of::<Option<HeldCharge>>() == 32, "a holder's place in the column");

/// Where an op's charge goes once the op left: found before the send, so
/// nothing is allocated or refused after it.
enum ChargePlace<'c> {
    Holder { place: &'c mut Option<HeldCharge>, key: u64 },
    Map(VacantSlot<'c, u64, InFlight>),
}

impl ChargePlace<'_> {
    #[inline]
    fn publish(self, charge: InFlight) {
        match self {
            ChargePlace::Holder { place, key } => *place = Some(HeldCharge { key, charge }),
            ChargePlace::Map(slot) => {
                slot.publish(charge);
            }
        }
    }
}

impl Charges {
    /// The map at `cap`, and the column's one reserve at `holders`, the gate's
    /// own cap: the gate refuses a holder past it first.
    fn build(cap: Cap, holders: Option<Cap>, census: &Rc<CapCensus>) -> Result<Charges, CapError> {
        let mut by_holder = Vec::new();
        let holders = holders.map_or(0, |holders| holders.entries_max() as usize);
        by_holder.try_reserve_exact(holders).map_err(|_| CapError::Alloc)?;
        Ok(Charges { by_holder, handoffs: build_charges(CappedMap::builder(cap, census)?)? })
    }

    /// The place a gate's key names, if the column reaches it.
    #[inline]
    fn held(&self, key: u64) -> Option<&HeldCharge> {
        self.by_holder.get(gate_key_holder(key)? as usize)?.as_ref()
    }

    /// Whether the holder `key` names has a charge that stands.
    fn holder_charged(&self, key: u64) -> bool {
        self.held(key).is_some()
    }

    /// The place for the charge of the op `key` names: its holder's, or the
    /// map's for a hand-off. A gate's key past the reserve, or whose place is
    /// taken (derived never, both), goes to the map too, so an account never
    /// stops a node. `None`: the map refuses.
    #[inline]
    fn place(&mut self, key: u64) -> Option<ChargePlace<'_>> {
        if let Some(index) = gate_key_holder(key) {
            let index = index as usize;
            if index >= self.by_holder.len() {
                self.reach(index);
            }
            if let Some(place @ None) = self.by_holder.get_mut(index) {
                return Some(ChargePlace::Holder { place, key });
            }
        }
        match self.handoffs.admit(key) {
            Admission::Vacant(slot) => Some(ChargePlace::Map(slot)),
            Admission::Occupied(_) | Admission::Full => None,
        }
    }

    /// The column's length rises to hold `index`, within its reserve alone:
    /// over the cell's life it writes each place empty at most once.
    #[cold]
    #[inline(never)]
    fn reach(&mut self, index: usize) {
        if index < self.by_holder.capacity() {
            self.by_holder.resize_with(index + 1, || None);
        }
    }

    /// Releases the charge of the op `key` names; `None` if none stands under
    /// that whole key.
    #[inline]
    fn take(&mut self, key: u64) -> Option<InFlight> {
        if let Some(index) = gate_key_holder(key)
            && let Some(place) = self.by_holder.get_mut(index as usize)
            // Canary: the key is not compared, so any outcome of the index's
            // holders releases the charge that stands there.
            && place
                .as_ref()
                .is_some_and(|held| held.key == key || cfg!(inf_canary_charge_index_only))
        {
            return place.take().map(|held| held.charge);
        }
        self.handoffs.remove(key)
    }

    /// The peer the op `key` names is un-replied at.
    fn peer(&self, key: u64) -> Option<CellId> {
        match self.held(key) {
            Some(held) if held.key == key => Some(held.charge.to),
            Some(_) | None => self.handoffs.get(key).map(|charge| charge.to),
        }
    }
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
/// [`StepRoutes::mint`], inside [`PlaneFabric::stage_step`], and taken by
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

/// One peer's steps as a consumer: routes out, and D4's token counter.
#[derive(Clone, Copy, Debug, Default)]
struct PeerSteps {
    /// Routes out toward the peer: at most its progress credits (I24).
    out: u32,
    /// Results from the peer that named no route: each raised the fabric's
    /// free credits alone (I24's assert reads them).
    strays: u32,
    /// The last token minted toward the peer; the next is one more.
    minted: u64,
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
    /// What the cursor was told and what its turns staged, in order.
    #[cfg(test)]
    log: Vec<StepEvent>,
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

/// A connection slot's step toward `peer`, as the cursor reads it.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StepEvent {
    Wanted {
        peer: CellId,
        slot: u32,
    },
    Staged {
        peer: CellId,
        slot: u32,
    },
    /// Its turn ended with nothing further to stage.
    Done {
        peer: CellId,
        slot: u32,
    },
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
            #[cfg(test)]
            log: Vec::new(),
            #[cfg(feature = "test-support")]
            last: None,
        })
    }

    fn peer(&mut self, peer: CellId) -> &mut PeerSteps {
        &mut self.peers[usize::from(peer.0)]
    }

    /// Whether a step toward `to` has a route slot, and so a progress credit.
    fn has_room(&self, to: CellId) -> bool {
        self.peers[usize::from(to.0)].out < self.credits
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

    /// FABRIC-IN's read of a `StreamResult` from `from`, in the drain step
    /// that returned its credit: the route its key names, removed; `None` for
    /// a stray, counted, and nothing else moves (I13).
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
        // not at the result's read, so the step that credit admits finds a
        // full table.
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

/// One connection's turn toward `peer`, which had a route slot free: given by
/// [`PlaneFabric::step_turn`] and ended by [`PlaneFabric::end_step_turn`], so
/// no step is staged outside the cursor's pass.
#[must_use = "a turn ends"]
#[derive(Debug)]
pub(super) struct StepTurn {
    peer: CellId,
    pub(super) slot: u32,
}

impl PlaneFabric {
    /// The connection at `slot` has a step to make (ADR-0249 D3).
    pub(super) fn want_step(&mut self, slot: u32, owes: Owes) {
        #[cfg(test)]
        self.steps.log.extend(owes.producer().map(|peer| StepEvent::Wanted { peer, slot }));
        self.cursor.want(slot, owes);
    }

    /// Whether the pass is owed: the cell does not park while it is.
    pub(super) fn steps_owed(&self) -> bool {
        self.cursor.owed()
    }

    /// Whether the pass is owed, for the pass that starts here.
    pub(super) fn begin_steps(&mut self) -> bool {
        self.cursor.begin()
    }

    /// The next connection's turn toward `peer`, while a route slot is free.
    pub(super) fn step_turn(&mut self, peer: CellId) -> Option<StepTurn> {
        // Canary: a stream's step, a Cancel too, waits for a data credit.
        let on_data = cfg!(inf_canary_reply_cancel_on_data)
            && peer != self.fabric.cell()
            && self.fabric.credits(peer) == 0;
        if !self.step_room(peer) || on_data {
            return None;
        }
        let slot = self.cursor.turn(peer)?;
        Some(StepTurn { peer, slot })
    }

    /// Whether a step toward `peer` finds a route slot free.
    pub(super) fn step_room(&self, peer: CellId) -> bool {
        self.steps.has_room(peer)
    }

    /// `turn` ends; `wants` when its connection has a further step to make
    /// toward the peer.
    pub(super) fn end_step_turn(&mut self, turn: StepTurn, wants: bool) {
        // Canary: the bit is cleared over a second stream's step.
        if !wants || cfg!(inf_canary_reply_bit_cleared_early) {
            #[cfg(test)]
            self.steps.log.push(StepEvent::Done { peer: turn.peer, slot: turn.slot });
            self.cursor.done(turn.peer, turn.slot);
        }
    }

    /// Stages a stream's step in its connection's turn (ADR-0249 D3, D4).
    pub(super) fn stream_step(&mut self, turn: &StepTurn, route: StepRoute, step: OwedStep) {
        #[cfg(test)]
        self.steps.log.push(StepEvent::Staged { peer: turn.peer, slot: turn.slot });
        self.keeps += u64::from(step.action == StreamAction::Keep);
        let staged = self.stage_step(turn.peer, route, step);
        debug_assert!(staged, "a turn is given with a route slot free");
    }

    /// `reply_stream_keeps`, per cell: the Keeps this cell, a consumer,
    /// staged for its streams that wait (ADR-0249 D9).
    pub(super) fn keeps(&self) -> u64 {
        self.keeps
    }

    /// Decided read-only, then acted with no refusal: the token minted, the
    /// route inserted, the frame staged. False, and nothing moved, with no
    /// route slot free.
    fn stage_step(&mut self, to: CellId, route: StepRoute, step: OwedStep) -> bool {
        if !self.steps.has_room(to) {
            return false;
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
        true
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

    /// `reply_stray_results`, per cell.
    pub(super) fn stray_results(&self) -> u64 {
        self.steps.strays
    }

    /// Data credits free toward `peer`.
    #[cfg(test)]
    pub(super) fn credits_for_test(&self, peer: CellId) -> u32 {
        self.fabric.credits(peer)
    }

    /// The cursor's events since the last call.
    #[cfg(test)]
    pub(super) fn take_step_log(&mut self) -> Vec<StepEvent> {
        core::mem::take(&mut self.steps.log)
    }

    /// Routes out toward `peer`.
    #[cfg(test)]
    pub(super) fn steps_out(&self, peer: CellId) -> u32 {
        self.steps.peers[usize::from(peer.0)].out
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
        let staged = self.stage_step(last.to, last.route, last.step);
        self.steps.last = Some(LastStep { duplicated: true, ..last });
        staged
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
    use inf_foundation::bounded::{Cap, CapCensus, CapFill};
    use inf_foundation::limits::GATE_KEY_INDEX_BITS;
    use inf_foundation::{CellId, KeySlot};
    use inf_runtime::gate::GATE_KEY_TAG_BIT;

    use super::super::ConnKey;
    use super::super::pair::{Asks, Line, Pace, PairWake};
    use super::super::stream_budget::StreamBudget;
    use super::{
        ChargePlace, Charges, FanLegRefused, FanLegs, InFlight, Lane, MeshConfigRefused, Opener,
        Paced, PlaneFabric, PointOp, PubFanArgv, Turn, checked_mesh_config,
    };
    use crate::limits::FABRIC_PROGRESS_CREDITS_PER_PEER;
    use inf_fabric::limits::PROGRESS_CREDITS_PER_RING;

    const PEER: CellId = CellId(1);

    /// A two-cell mesh of 16 ring slots and four credits, which both the
    /// fabric's relation and its successor with a progress term admit: the
    /// plane on cell 0, and cell 1's raw handle to answer it.
    fn two_cells() -> (PlaneFabric, super::FanReserve, inf_fabric::CellFabric) {
        two_cells_of(None)
    }

    /// [`two_cells`] whose charge column reserves the places of `holders`.
    fn two_cells_of(
        holders: Option<Cap>,
    ) -> (PlaneFabric, super::FanReserve, inf_fabric::CellFabric) {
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
            PlaneFabric::new(cells.pop().expect("two cells"), holders, 1, &census).expect("built");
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
        static FAN: PubFanArgv<'static> = PubFanArgv::new(b"chan", b"payload", None);
        FAN.op(plane.next_token(), 2)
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
    fn answer_all(plane: &mut PlaneFabric, peer: &mut inf_fabric::CellFabric) -> Vec<PairWake> {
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

    /// A key as the cell's gate mints one: its tag, the holder's generation
    /// and its index.
    fn gate_key(index: u64, generation: u64) -> u64 {
        1 << GATE_KEY_TAG_BIT | generation << GATE_KEY_INDEX_BITS | index
    }

    fn charge(bytes: u64) -> InFlight {
        InFlight { bytes, lane: Lane::General, to: PEER, opener: None }
    }

    /// The charges of a cell whose gate holds `holders`, two in the map.
    fn charges(holders: Option<Cap>) -> Charges {
        const MAP: Cap = Cap::entries::<2>("test-pair-charges", CapFill::Serving);
        let (census, _mark) = CapCensus::new(CellId(0));
        Charges::build(MAP, holders, &census).expect("built")
    }

    /// Stores `bytes` under `key`; whether a holder's place took them.
    fn hold(charges: &mut Charges, key: u64, bytes: u64) -> bool {
        let place = charges.place(key).expect("a place");
        let held = matches!(place, ChargePlace::Holder { .. });
        place.publish(charge(bytes));
        held
    }

    fn released(charges: &mut Charges, key: u64) -> Option<u64> {
        charges.take(key).map(|charge| charge.bytes)
    }

    const FOUR_HOLDERS: Cap = Cap::entries::<4>("test-gate-holders", CapFill::Serving);

    /// A holder's place that a charge still holds never takes a second one:
    /// were its index minted again too early, a release build charges the map,
    /// and each charge returns once, by its own whole key.
    #[test]
    fn a_taken_place_sends_the_next_charge_to_the_map() {
        let mut charges = charges(Some(FOUR_HOLDERS));
        let (first, second) = (gate_key(1, 0), gate_key(1, 1));
        assert!(hold(&mut charges, first, 7));
        assert!(charges.holder_charged(second), "the index is charged whatever the generation");
        assert_eq!(charges.peer(second), None, "another key's charge names no peer");
        assert!(!hold(&mut charges, second, 9), "a charge was written over another's");
        assert_eq!((charges.peer(first), charges.peer(second)), (Some(PEER), Some(PEER)));
        assert_eq!(released(&mut charges, second), Some(9));
        assert_eq!(released(&mut charges, second), None, "released twice");
        assert_eq!(released(&mut charges, first), Some(7));
        assert_eq!(released(&mut charges, first), None, "released twice");
        assert!(!charges.holder_charged(first));
    }

    /// The column takes every index of the gate's holders and none past them,
    /// in the room it reserved as it was built: 0, the last and the first past
    /// it, whose charge the map takes.
    #[test]
    fn the_column_holds_the_gates_holders_and_no_more() {
        let mut charges = charges(Some(FOUR_HOLDERS));
        let reserve = charges.by_holder.capacity();
        assert_eq!((charges.by_holder.len(), reserve), (0, 4), "the reserve is the gate's cap");
        for (index, held, length) in [(0, true, 1), (3, true, 4), (4, false, 4), (2, true, 4)] {
            assert_eq!(hold(&mut charges, gate_key(index, 0), index), held, "index {index}");
            assert_eq!(charges.by_holder.len(), length, "index {index}");
        }
        assert_eq!(charges.by_holder.capacity(), reserve, "the column grew past its reserve");
        for index in [4, 3, 2, 0] {
            assert_eq!(released(&mut charges, gate_key(index, 0)), Some(index));
        }
    }

    /// A hand-off's token comes from no gate, its tag clear: its charge lies in
    /// the map beside a holder whose index it spells.
    #[test]
    fn a_hand_offs_charge_never_takes_a_holders_place() {
        let mut charges = charges(Some(FOUR_HOLDERS));
        let (token, key) = (1, gate_key(1, 0));
        assert!(!hold(&mut charges, token, 5), "a hand-off in a holder's place");
        assert!(hold(&mut charges, key, 6));
        assert_eq!(released(&mut charges, token), Some(5));
        assert_eq!(released(&mut charges, key), Some(6));
        assert_eq!(released(&mut charges, token), None);
    }

    /// One op charged and sent under `token`, past the pair's own admission.
    fn charged_send(
        plane: &mut PlaneFabric,
        token: FabricToken,
        opener: &mut Option<Opener>,
    ) -> Result<(), Paced> {
        let slot = KeySlot::new(0).expect("slot 0");
        let op = PointOp::apply(token, slot, 2, ApplyArgs::EMPTY, true);
        plane.charge_and_send(PEER, &op.op, &op.charge, Lane::General, Some(opener))
    }

    /// A stream entry on its way out with an op.
    fn stream_entry() -> Opener {
        let entry = StreamBudget::new(1).take().expect("one entry");
        Opener { conn: ConnKey { slot: 0, generation: 0 }, entry }
    }

    /// A holder's index minted again while its op's charge stands (ADR-0233
    /// D4 forbids it) stops a debug build at the send, before the op leaves.
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "a holder's index is minted again only once its charge returned")]
    fn an_index_minted_over_a_standing_charge_stops_a_debug_build() {
        let (mut plane, _reserve, _peer) = two_cells_of(Some(FOUR_HOLDERS));
        assert_eq!(charged_send(&mut plane, FabricToken(gate_key(1, 0)), &mut None), Ok(()));
        let _ = charged_send(&mut plane, FabricToken(gate_key(1, 1)), &mut None);
    }

    /// Each op in flight is un-replied at its own peer: two holders of the
    /// gate, and a hand-off that spells the first one's index.
    #[test]
    fn an_op_in_flight_names_its_own_peer() {
        let mut charges = charges(Some(FOUR_HOLDERS));
        let ops = [(gate_key(1, 0), CellId(1)), (gate_key(2, 0), CellId(2)), (1, CellId(3))];
        for (key, to) in ops {
            let place = charges.place(key).expect("a free place");
            place.publish(InFlight { to, ..charge(1) });
        }
        for (key, to) in ops {
            assert_eq!(charges.peer(key), Some(to), "key {key:#x}");
        }
        assert_eq!(charges.peer(gate_key(3, 0)), None, "a holder with no op out");
    }

    /// The fabric refuses a send with no credit left, and that op's charge is
    /// recorded nowhere: no reply would ever return it. Its stream entry stays
    /// with its connection.
    #[test]
    fn a_refused_send_leaves_no_charge() {
        let (mut plane, _reserve, _peer) = two_cells_of(Some(FOUR_HOLDERS));
        for index in 0..4 {
            let sent = charged_send(&mut plane, FabricToken(gate_key(index, 0)), &mut None);
            assert_eq!(sent, Ok(()), "send {index}");
        }
        assert_eq!(plane.fabric.credits(PEER), 0, "every credit is out");
        let charged = plane.request_bytes;
        let holder = FabricToken(gate_key(1, 1));
        assert!(plane.charges.as_mut().and_then(|held| held.take(gate_key(1, 0))).is_some());
        for token in [holder, plane.next_token()] {
            let mut opener = Some(stream_entry());
            assert_eq!(charged_send(&mut plane, token, &mut opener), Err(Paced::NoCredit));
            assert!(opener.is_some(), "a refused send took its op's stream entry");
            assert_eq!(plane.unreplied_peer(token), None, "a refused send left its charge");
            assert_eq!(plane.request_bytes, charged, "a refused send left its bytes");
        }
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
        let (_, head) = plane.join(PEER, waiter.asks());
        let head = head.expect("the first waiter holds the head");
        let mut later = set_of(&mut plane, &small);
        assert_eq!(
            plane.stage_general(Turn::Fresh(PEER), &mut later),
            Err(Paced::Behind),
            "a later frame that fits passed an older waiter"
        );
        assert_eq!(plane.stage_general(Turn::Head(&head), &mut waiter), Err(Paced::Bytes));
        assert_eq!(answer_all(&mut plane, &mut peer), [PairWake::Head(Line::Fifo)]);
        assert_eq!(plane.stage_general(Turn::Head(&head), &mut waiter), Ok(()));
        assert_eq!(plane.leave_head(head), None, "no waiter behind the head");
        assert_eq!(plane.stage_general(Turn::Fresh(PEER), &mut later), Ok(()));
        answer_all(&mut plane, &mut peer);
        // An empty pair admits one frame past its capacity, whatever its
        // size: a frame parsed before the bound was lowered still goes.
        let past = vec![b'v'; 33 << 20];
        let whole: [&[u8]; 3] = [b"SET", b"d", &past];
        let mut op = set_of(&mut plane, &whole);
        assert!(inf_fabric::encoded_len(&op.op) as u64 > plane.bounds.capacity());
        assert_eq!(plane.stage_general(Turn::Fresh(PEER), &mut op), Ok(()));
        let mut after = set_of(&mut plane, &small);
        assert_eq!(plane.stage_general(Turn::Fresh(PEER), &mut after), Err(Paced::Bytes));
    }

    /// The first outcome of an op that carried a stream entry gives the entry
    /// back and wakes the pair's waiter as any other does: the pair may have no
    /// second reply to wake it by.
    #[test]
    fn an_op_with_a_stream_entry_wakes_its_pairs_waiter() {
        let (mut plane, _reserve, mut peer) = two_cells();
        let big = vec![b'v'; 20 << 20];
        let first: [&[u8]; 3] = [b"SET", b"a", &big];
        let mut opener = Some(stream_entry());
        let mut op = set_of(&mut plane, &first);
        op.set_opener(Some(&mut opener));
        assert_eq!(plane.stage_general(Turn::Fresh(PEER), &mut op), Ok(()));
        assert!(opener.is_none(), "the entry goes with its op");
        let mut waiter = set_of(&mut plane, &first);
        assert_eq!(plane.stage_general(Turn::Fresh(PEER), &mut waiter), Err(Paced::Bytes));
        let (_, head) = plane.join(PEER, waiter.asks());
        assert_eq!(answer_all(&mut plane, &mut peer), [PairWake::Head(Line::Fifo)]);
        let head = head.expect("the first waiter holds the head");
        assert_eq!(plane.leave_head(head), None, "no waiter behind the head");
    }

    /// The FIFO's promotion: the head's leaving wakes the oldest waiter
    /// behind it, which claims the head; a waiter never promoted claims
    /// nothing.
    #[test]
    fn the_heads_leaving_promotes_the_oldest_waiter() {
        let (mut plane, _reserve, _peer) = two_cells();
        let asks = Asks { pace: Pace::First, bytes: 64 };
        let promoted = Some(PairWake::Promote(Line::Fifo));
        let (_, head) = plane.join(PEER, asks);
        let head = head.expect("the first waiter holds the head");
        let (second, none) = plane.join(PEER, asks);
        assert!(none.is_none(), "the second waits behind the head");
        assert!(plane.claim(PEER, second, asks).is_none(), "nothing promoted yet");
        assert_eq!(plane.leave_head(head), promoted, "the head's leaving promotes the next");
        let head = plane.claim(PEER, second, asks).expect("the promoted waiter claims the head");
        assert_eq!(plane.leave_head(head), None, "the last waiter leaves no one to promote");
        // A promoted waiter dropped before its claim, with no one behind:
        // the head is free for the next send that waits.
        let head = plane.join(PEER, asks).1.expect("a free head");
        assert!(plane.join(PEER, asks).1.is_none());
        assert_eq!(plane.leave_head(head), promoted);
        assert_eq!(plane.leave_behind(PEER, Line::Fifo), None);
        assert!(plane.join(PEER, asks).1.is_some(), "a stranded promotion would hold the head");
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
        let head = plane.join(PEER, older.asks()).1.expect("a free line grants its head");
        let mut behind = set_of(&mut plane, &small);
        assert_eq!(plane.stage_general(Turn::Fresh(PEER), &mut behind), Err(Paced::Behind));
        let (ticket, none) = plane.join(PEER, behind.asks());
        assert!(none.is_none(), "a second waiter is granted no head");
        let asks = behind.asks();
        assert!(plane.claim(PEER, ticket, asks).is_none(), "a wake with no promotion claims none");
        // The waiter behind, woken before the head left, still holds no
        // token: its only stage is a fresh one, which waits.
        assert_eq!(answer_all(&mut plane, &mut peer), [PairWake::Head(Line::Fifo)]);
        assert_eq!(plane.stage_general(Turn::Fresh(PEER), &mut behind), Err(Paced::Behind));
        assert_eq!(plane.stage_general(Turn::Head(&head), &mut older), Ok(()));
        let promoted = Some(PairWake::Promote(Line::Fifo));
        assert_eq!(plane.leave_head(head), promoted, "its leaving promotes the waiter behind");
        let next = plane.claim(PEER, ticket, asks).expect("the promoted waiter gets the token");
        assert!(plane.claim(PEER, ticket, asks).is_none(), "one token a line");
        assert_eq!(plane.stage_general(Turn::Head(&next), &mut behind), Ok(()));
        assert_eq!(plane.leave_head(next), None);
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
        let fan = PubFanArgv::new(b"chan", &big[..16 << 20], None);
        let leg = fan.op(token, 2);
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
        assert_eq!(plane.bounds.capacity(), 2 * fmax);
        assert!(plane.bounds.capacity() >= 2 * inf_fabric::encoded_len(&op) as u64);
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
                && args.iter().next() == Some(b"INF.PUBFAN")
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
