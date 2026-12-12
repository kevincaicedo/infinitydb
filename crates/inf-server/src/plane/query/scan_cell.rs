//! A cell's `.SCAN` legs under its pace (ADR-0241 D6): a peer's leg and
//! this cell's own, each walked at once with a
//! token, parked behind the legs already parked, or refused `Busy` at a
//! full parked set. The pace decides; this module owes the cell's
//! `scan-pace` timer the deadline the pace answers, which MAINTAIN arms,
//! and at the timer's fire walks the oldest parked leg: a peer's reply goes
//! to its origin, and this cell's own, owned bytes one chunk long, to its
//! statement's task by a keyed wait, which reads it as a peer's reply.
//!
//! A parked leg holds its program's bytes and its question, on the cell's
//! `scan_parked_bytes`, and nothing else: it parks before any store borrow,
//! lease or gate unit is taken, so it waits on the injected clock alone. A
//! closed connection's leg walks at its turn, and its reply is dropped at
//! its origin, or here with its receiver, the keyed wait gone.

use core::cell::{Cell, RefCell};

use inf_fabric::FabricToken;
use inf_foundation::CellId;
use inf_foundation::bounded::{CapCensus, CapError};
use inf_foundation::time::Nanos;
use inf_runtime::{KeyedAdmission, KeyedGate, KeyedWait, TimerOwner, Timers};

use super::query_leg::{ScanAsk, Walked, walk_parked};
use super::scan_pace::{Arrived, PaceToken, Paced, ScanPace};
use super::*;
use crate::exec::ScanGauges;
use crate::limits::QL_SCAN_HERE_WAITS;

/// The cell's scan pace and what serves it: its timer role's owner, the
/// deadline owed to it, this cell's own parked legs' waits, and the cell's
/// `.SCAN` counters.
pub(in crate::plane) struct ScanCell {
    pace: RefCell<ScanPace<ParkedScan>>,
    timer: TimerOwner,
    /// The deadline a park owes the timer, armed at MAINTAIN: a peer's leg
    /// parks in FABRIC-IN and this cell's own in EXECUTE, both before
    /// MAINTAIN of their iteration, so its fire is the next iteration's at
    /// the earliest, as an arm in place would be.
    arm_owed: Cell<Option<Nanos>>,
    here: KeyedGate<u64, OwnedOutcome>,
    /// The next own leg's key: one a park, never reused (`u64`, minted at
    /// most once a parked leg).
    here_next: Cell<u64>,
    gauges: Cell<ScanGauges>,
    /// The plant's: a gate unit each parked peer leg took, and the legs
    /// that found none.
    #[cfg(inf_canary_scan_pace_unit_before_park)]
    planted: RefCell<(Vec<inf_runtime::GateUnits>, Vec<Vec<u8>>)>,
}

/// A parked leg: where its reply goes, its program's bytes (a pool buffer
/// it holds until it walks) and its question.
pub(in crate::plane) struct ParkedScan {
    origin: Origin,
    program: Vec<u8>,
    ask: ScanAsk,
}

/// Where a parked leg's reply goes.
enum Origin {
    /// A peer's `QueryOp`: its `Reply` to the origin, under its token.
    Peer(CellId, FabricToken),
    /// This cell's own statement: the keyed wait under this key.
    Here(u64),
}

/// A peer's leg at its arrival.
pub(in crate::plane) enum PeerArrival {
    /// A token taken: it walks now, read where it arrived, under the token.
    Walk(PaceToken),
    /// Parked; its reply leaves at its fire.
    Parked,
    /// The parked set is full: answered `Busy` now, nothing walked.
    Busy,
}

/// This cell's own leg at its arrival.
pub(in crate::plane) enum HereArrival {
    /// A token taken: it walks now, read in place, under the token.
    Walk(PaceToken),
    /// Parked: the wait its fire completes with the leg's reply.
    Parked(KeyedWait<u64, OwnedOutcome>),
    /// The parked set is full: nothing walked.
    Busy,
}

/// Why a scan leg restarted, for its counter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::plane) enum Restarted {
    /// A token of another run or namespace id, at its coordinator.
    Cursor,
    /// A position of another table instance.
    Instance,
    /// An in-group position under a moved epoch.
    Epoch,
    /// A stride past the live mask.
    Stride,
}

impl ScanCell {
    /// The cell's scan pace with its timer role's owner, its own legs' waits
    /// on `census`.
    pub(in crate::plane) fn new(
        timer: TimerOwner,
        census: &Rc<CapCensus>,
    ) -> Result<ScanCell, CapError> {
        Ok(ScanCell {
            pace: RefCell::new(ScanPace::new()),
            timer,
            arm_owed: Cell::new(None),
            here: KeyedGate::build(QL_SCAN_HERE_WAITS, census)?,
            here_next: Cell::new(0),
            gauges: Cell::new(ScanGauges::default()),
            #[cfg(inf_canary_scan_pace_unit_before_park)]
            planted: RefCell::default(),
        })
    }

    /// A peer's leg arrives at `now`: parked with a copy of its program
    /// when it neither walks nor is refused.
    pub(in crate::plane) fn arrive_peer<
        O: PlaneObserver + 'static,
        F: SegmentFs + Clone + 'static,
    >(
        &self,
        shared: &Shared<O, F>,
        (from, token): (CellId, FabricToken),
        (program, ask): (&[u8], ScanAsk),
        now: Nanos,
    ) -> PeerArrival {
        // The plant: a leg takes a gate unit of its cell before it parks,
        // and one that finds none never starts.
        #[cfg(inf_canary_scan_pace_unit_before_park)]
        let Some(unit) = shared.gate.borrow().units(1) else {
            self.planted.borrow_mut().1.push(program.to_vec());
            return PeerArrival::Parked;
        };
        let origin = Origin::Peer(from, token);
        let arrived = match self.arrive(shared, (origin, program, ask), now) {
            Arrived::Walk(paced) => PeerArrival::Walk(paced),
            Arrived::Parked { .. } => PeerArrival::Parked,
            Arrived::Busy => PeerArrival::Busy,
        };
        #[cfg(inf_canary_scan_pace_unit_before_park)]
        if matches!(arrived, PeerArrival::Parked) {
            self.planted.borrow_mut().0.push(unit);
        }
        arrived
    }

    /// This cell's own leg arrives at `now`. Its wait is registered in the
    /// step it parks, so its fire, a later iteration's, finds the route.
    pub(in crate::plane) fn arrive_here<
        O: PlaneObserver + 'static,
        F: SegmentFs + Clone + 'static,
    >(
        &self,
        shared: &Shared<O, F>,
        (program, ask): (&[u8], ScanAsk),
        now: Nanos,
    ) -> HereArrival {
        let key = self.here_next.get();
        self.here_next.set(key.wrapping_add(1));
        // Reserved before the pace is asked, and given back unregistered
        // when the leg walks or is refused: a route a parked leg alone holds.
        let permit = match self.here.reserve(key) {
            KeyedAdmission::Granted(permit) => permit,
            // Every route held, by parked legs and walked ones their tasks
            // have not read: the set's capacity is in use.
            KeyedAdmission::Full => {
                self.note_refusal();
                return HereArrival::Busy;
            }
            KeyedAdmission::Duplicate => {
                debug_assert!(false, "a wait's key is minted once");
                return HereArrival::Busy;
            }
        };
        match self.arrive(shared, (Origin::Here(key), program, ask), now) {
            Arrived::Walk(paced) => HereArrival::Walk(paced),
            Arrived::Parked { .. } => HereArrival::Parked(permit.register()),
            Arrived::Busy => HereArrival::Busy,
        }
    }

    /// The pace's answer to an arrival; a park copies the program into a
    /// pool buffer, its capacity the leg's bytes, and owes the timer its
    /// deadline when the park armed it.
    fn arrive<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        &self,
        shared: &Shared<O, F>,
        (origin, program, ask): (Origin, &[u8], ScanAsk),
        now: Nanos,
    ) -> Arrived {
        let park = || {
            let mut copy = shared.take_cmd_buf();
            copy.clear();
            copy.extend_from_slice(program);
            let bytes = copy.capacity();
            (ParkedScan { origin, program: copy, ask }, bytes)
        };
        let arrived = self.pace.borrow_mut().arrive(now, park);
        if let Arrived::Parked { arm: Some(deadline) } = arrived {
            debug_assert!(self.arm_owed.get().is_none(), "one arm owed while the timer is idle");
            self.arm_owed.set(Some(deadline));
        }
        arrived
    }

    /// A deadline the timer's fire could not hand back as its successor,
    /// owed to MAINTAIN's arm.
    pub(in crate::plane) fn owe_arm(&self, deadline: Nanos) {
        self.arm_owed.set(Some(deadline));
    }

    /// MAINTAIN: arms the timer for the deadline a park owes it.
    pub(in crate::plane) fn arm(&self, timers: &mut Timers<'_>) {
        let Some(deadline) = self.arm_owed.take() else { return };
        if timers.arm(&self.timer, deadline).is_err() {
            // The clock's range, or the role armed already: derived never,
            // as the pace owes an arm only while its timer is idle.
            debug_assert!(false, "the scan pace arms from Idle inside the clock's range");
        }
    }

    /// Runs a walk under the pace's `token` and debits the units it returns,
    /// on its answer and its error alike, in one call (ADR-0241 D6, its
    /// A2.1): each of the cell's three walk starts, a peer's at its arrival,
    /// a fire's and this cell's own, goes through it.
    pub(in crate::plane) fn walk<R>(
        &self,
        token: PaceToken,
        walk: impl for<'t> FnOnce(Paced<'t>) -> (R, u64),
    ) -> R {
        ScanPace::run(&self.pace, token, walk)
    }

    /// The timer's fire at `now`: the oldest parked leg walks if a token
    /// exists, its reply sent to its origin, and the deadline its successor
    /// is armed for while a leg is still parked.
    pub(in crate::plane) fn fire<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        &self,
        shared: &Shared<O, F>,
        now: Nanos,
    ) -> Option<Nanos> {
        let fired = self.pace.borrow_mut().fire(now);
        if let Some((leg, paced)) = fired.walk {
            // The plant: a peer leg's unit goes back as it walks.
            #[cfg(inf_canary_scan_pace_unit_before_park)]
            if matches!(leg.origin, Origin::Peer(..)) {
                let _unit = self.planted.borrow_mut().0.pop();
            }
            let walked =
                self.walk(paced, |paced| walk_parked(shared, &leg.program, leg.ask, paced));
            self.answer(shared, leg.origin, walked);
            shared.recycle_cmd_buf(leg.program);
        }
        fired.rearm
    }

    /// A walked leg's reply to its origin: a peer's `Reply`, as its
    /// `QueryOp` would have been answered, or this cell's statement's wait,
    /// whose dropped wait drops it.
    fn answer<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        &self,
        shared: &Shared<O, F>,
        origin: Origin,
        walked: Walked,
    ) {
        match (origin, walked) {
            (Origin::Peer(from, token), Walked::Reply(reply)) => {
                let outcome = wire_reply(reply.bytes(), reply.outcome());
                shared.fabric.borrow_mut().reply(from, token, &outcome);
                shared.recycle_reply_buf(reply.into_bytes());
            }
            (Origin::Peer(from, token), Walked::Refused) => {
                let refused = staged_outcome(&[], &StagedReply::Refused);
                shared.fabric.borrow_mut().reply(from, token, &refused);
            }
            (Origin::Here(key), Walked::Reply(reply)) => {
                let _delivery = self.here.complete(key, OwnedOutcome::Reply(reply));
            }
            (Origin::Here(key), Walked::Refused) => {
                let refused = OwnedOutcome::Err(inf_fabric::ErrCode::Unknown(0));
                let _delivery = self.here.complete(key, refused);
            }
        }
    }

    /// A leg walked on this cell, and whether it ended inside a home group.
    pub(in crate::plane) fn note_leg(&self, in_group: bool) {
        let mut gauges = self.gauges.get();
        gauges.legs += 1;
        gauges.legs_in_group += u64::from(in_group);
        self.gauges.set(gauges);
    }

    /// An own leg refused before the pace was asked: its wait found no
    /// route.
    fn note_refusal(&self) {
        let mut gauges = self.gauges.get();
        gauges.parked_refusals += 1;
        self.gauges.set(gauges);
    }

    /// A `.SCAN` page this cell coordinates.
    pub(in crate::plane) fn note_consent_use(&self) {
        let mut gauges = self.gauges.get();
        gauges.consent_uses += 1;
        self.gauges.set(gauges);
    }

    /// A restart, by its cause.
    pub(in crate::plane) fn note_restart(&self, cause: Restarted) {
        let mut gauges = self.gauges.get();
        let count = match cause {
            Restarted::Cursor => &mut gauges.restarts_cursor,
            Restarted::Instance => &mut gauges.restarts_instance,
            Restarted::Epoch => &mut gauges.restarts_epoch,
            Restarted::Stride => &mut gauges.restarts_stride,
        };
        *count += 1;
        self.gauges.set(gauges);
    }

    /// The cell's `.SCAN` counters with its pace's, for MAINTAIN's flush.
    pub(in crate::plane) fn gauges(&self) -> ScanGauges {
        let pace = self.pace.borrow();
        let counters = pace.counters();
        let own = self.gauges.get();
        let parked_bytes = pace.parked_bytes() as u64;
        // The plant's legs that never started are parked bytes too.
        #[cfg(inf_canary_scan_pace_unit_before_park)]
        let parked_bytes = parked_bytes
            + self.planted.borrow().1.iter().map(|leg| leg.capacity() as u64).sum::<u64>();
        ScanGauges {
            parked_bytes,
            paced_waits: counters.paced_waits,
            parked_refusals: counters.parked_refusals + own.parked_refusals,
            pushed_intervals: counters.pushed_intervals,
            ..own
        }
    }
}
