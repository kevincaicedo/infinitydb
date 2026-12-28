//! A cell's graceful stop (ADR-0124 D2): where it is, its drain, and the
//! report of it that the node's supervisor reads (ADR-0231 D3).

use std::sync::atomic::{AtomicU8, Ordering};

use inf_foundation::time::Nanos;
use inf_log::fs::SegmentFs;

use super::{PlaneObserver, ServerPlane, Shared};
use crate::control::{CheckpointEpoch, CkptFinalCredit};
use crate::durable::DrainHold;

/// Where a cell is in its graceful stop (ADR-0231 D2): `Serving` until
/// [`ServerPlane::request_stop`]; `Draining` while connections flush and
/// close; `Quiet` once none is live — the cell still applies peers' hops
/// and waits for the assembly's [`ServerPlane::finish_stop`] (every cell
/// quiet: no client-driven hop is in flight anywhere); then the stop
/// checkpoint publishes and the final sync lands; `Drained` once nothing
/// durable is in motion.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum StopPhase {
    Serving,
    Draining,
    Quiet,
    Drained,
}

/// One cell's last word on its stop: a byte the cell writes and its node's
/// supervisor reads, 0 until the cell has read the stop, then its
/// [`StopPhase`]'s code. A cell blocked for good leaves its last word behind,
/// so the supervisor names where it stands and waits on nothing of its. It
/// orders no other memory: its accesses are relaxed.
#[derive(Debug, Default)]
pub struct StopReport(AtomicU8);

impl StopReport {
    /// The cell's own: its phase at its read of the stop, then at each change.
    pub fn store(&self, phase: StopPhase) {
        self.0.store(Self::code(phase), Ordering::Relaxed);
    }

    /// The phase last stored; `None` where the cell has not read the stop.
    #[must_use]
    pub fn last(&self) -> Option<StopPhase> {
        let code = self.0.load(Ordering::Relaxed);
        [StopPhase::Serving, StopPhase::Draining, StopPhase::Quiet, StopPhase::Drained]
            .into_iter()
            .find(|&phase| Self::code(phase) == code)
    }

    const fn code(phase: StopPhase) -> u8 {
        match phase {
            StopPhase::Serving => 1,
            StopPhase::Draining => 2,
            StopPhase::Quiet => 3,
            StopPhase::Drained => 4,
        }
    }
}

/// What a cell's stop waits on (ADR-0199 D3): the wait the drain's last
/// MAINTAIN step returned from. Every wait of the drive names its variant,
/// so a stop that cannot end says why, beside its phase.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum StopHold {
    /// Connection slots still occupied: flushing, closing or draining.
    Connections { live: usize },
    /// This cell is `Quiet`; the assembly has not yet seen every cell
    /// `Quiet` ([`ServerPlane::finish_stop`]).
    NodeQuiet,
    /// The stop checkpoint of this epoch is not yet published on the
    /// cell's board slot.
    StopCheckpoint { epoch: u64 },
    /// The final sync was requested in this step.
    FinalSyncRequested,
    /// The durable cell is not quiescent: the first of its terms that
    /// holds it.
    Durable(DrainHold),
    /// The tier-file transport is not retired: where it stands (a job out,
    /// the worker's lane not yet released, a block not yet freed).
    Transport(crate::tier_retire::TransportPhase),
}

/// The drain's own state (one `Option` check per MAINTAIN while serving).
pub(super) struct StopDrive {
    phase: StopPhase,
    /// Every occupied slot has had the stop's mark.
    conns_marked: bool,
    /// The assembly saw every cell `Quiet` (`finish_stop`).
    finish: bool,
    /// The stop checkpoint (ADR-0159 D3).
    checkpoint: StopCheckpoint,
    final_sync_requested: bool,
    /// The wait the last step returned from; `None` before the first step
    /// and once `Drained`.
    hold: Option<StopHold>,
    #[cfg(inf_canary_quiet_drain_slow)]
    asked: Nanos,
}

/// A stop's checkpoint (ADR-0159 D3): the cell's final credit until the
/// drain issues it — once, after every cell is `Quiet` — then the epoch
/// the drain waits for this cell to publish.
enum StopCheckpoint {
    /// No control plane is wired: the stop takes no checkpoint.
    Unwired,
    Ready(CkptFinalCredit),
    Requested(CheckpointEpoch),
}

impl<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static> ServerPlane<O, F> {
    /// Begins the graceful stop (ADR-0124 D2); idempotent. From the next
    /// MAINTAIN on, accepts are closed unanswered, every connection
    /// flushes and closes, a durable cell takes its stop checkpoint and
    /// final sync, and [`stop_phase`](Self::stop_phase) reaches
    /// `Drained`.
    pub fn request_stop(&mut self) {
        if self.stop.is_none() {
            let checkpoint =
                self.final_credit.take().map_or(StopCheckpoint::Unwired, StopCheckpoint::Ready);
            self.stop = Some(StopDrive {
                phase: StopPhase::Draining,
                conns_marked: false,
                finish: false,
                checkpoint,
                final_sync_requested: false,
                hold: None,
                #[cfg(inf_canary_quiet_drain_slow)]
                asked: self.shared.now.get(),
            });
        }
    }

    /// The assembly's word that every cell is `Quiet` (ADR-0124 D3): no
    /// client-driven hop is in flight anywhere, so this cell's stop
    /// checkpoint and final sync capture everything. Idempotent; a no-op
    /// before [`request_stop`](Self::request_stop).
    pub fn finish_stop(&mut self) {
        if let Some(stop) = self.stop.as_mut() {
            stop.finish = true;
        }
    }

    /// Where the cell is in its stop.
    #[must_use]
    pub fn stop_phase(&self) -> StopPhase {
        self.stop.as_ref().map_or(StopPhase::Serving, |s| s.phase)
    }

    /// What the cell's stop waits on, as its last drain step named it
    /// (ADR-0199 D3); `None` while serving, before the first step and once
    /// `Drained`.
    #[must_use]
    pub fn stop_hold(&self) -> Option<StopHold> {
        self.stop.as_ref().and_then(|s| s.hold)
    }

    /// Whether a stop takes a checkpoint before its final sync (on by
    /// default — the next boot then replays nothing; `infinityd
    /// --shutdown-checkpoint off`).
    pub fn set_stop_checkpoint(&mut self, on: bool) {
        self.stop_checkpoint = on;
    }

    /// One MAINTAIN step of the drain (ADR-0124 D2). Returns without
    /// touching anything while serving; records the wait a step returns
    /// from, and `Drained` once none is left.
    pub(super) fn drive_stop(&mut self) {
        let Some(stop) = self.stop.as_mut() else { return };
        if stop.phase == StopPhase::Drained {
            return;
        }
        let now = self.shared.now.get();
        let drained = Self::drain_step(stop, &self.shared, self.stop_checkpoint)
            .and_then(|()| Self::transport_step(&self.shared, &mut self.held_part, now));
        // Planted: a quiet drain takes 11 s, past the shipped stop deadline.
        #[cfg(inf_canary_quiet_drain_slow)]
        let drained = match now.0.saturating_sub(stop.asked.0) < 11_000_000_000 {
            true => Err(StopHold::NodeQuiet),
            false => drained,
        };
        // Planted: cell 0 never reaches `Drained`.
        #[cfg(inf_canary_stop_never_drains)]
        let drained = match self.shared.cell.0 {
            0 => Err(StopHold::NodeQuiet),
            _ => drained,
        };
        match drained {
            Ok(()) => {
                stop.phase = StopPhase::Drained;
                stop.hold = None;
            }
            Err(hold) => stop.hold = Some(hold),
        }
    }

    /// The stop's transport rows (ADR-0156 D3, ADR-0157 D4), after the final
    /// sync's quiescence: one step a turn of the tier cell's part and of a
    /// part still held (a cell stopped while it recovers), never waiting;
    /// `Ok` once both are Retired, so the cell is `Drained` only with no job
    /// out and both backings retired.
    fn transport_step(
        shared: &Shared<O, F>,
        held: &mut Option<crate::tier_retire::CellPart<F::File>>,
        now: Nanos,
    ) -> Result<(), StopHold> {
        use crate::tier_retire::TransportPhase;
        let tier = shared.tier.borrow_mut().as_mut().map(|tier| tier.transport_stop_step(now));
        let held = match held.as_mut() {
            Some(part) => match shared.control.borrow().as_ref() {
                Some(control) => part.stop_step(control.retire_board(), &control.retire_wake()),
                // Unreachable: a part arrives only with its control plane.
                None => part.phase(),
            },
            None => TransportPhase::Retired,
        };
        for phase in [tier.unwrap_or(TransportPhase::Retired), held] {
            if phase != TransportPhase::Retired {
                return Err(StopHold::Transport(phase));
            }
        }
        Ok(())
    }

    /// One step of the transport's stop on a test host's thread, never
    /// waiting (ADR-0156 D3): the ready results consumed, Closing entered,
    /// and once every position is Free the cell's endpoints released and the
    /// bell rung; later steps join and retire a block a ring. `Retired` once
    /// nothing is left; a threaded fixture's hard end loops it through
    /// `retire_with`. It changes no durable state the cell owns.
    #[cfg(any(test, feature = "test-support"))]
    pub fn retire_step(&mut self) -> crate::tier_retire::RetireStep {
        let now = self.shared.now.get();
        match Self::transport_step(&self.shared, &mut self.held_part, now) {
            Ok(()) => crate::tier_retire::RetireStep::Retired,
            Err(hold) => crate::tier_retire::RetireStep::Pending(hold),
        }
    }

    /// Cuts this cell's transport part with its lane from `worker`, as a
    /// process exit would: the simulator's node at its end, a test host's
    /// drop. Nothing on a part already Retired.
    #[cfg(any(test, feature = "test-support"))]
    pub fn cut_tier_part(&mut self, worker: &mut crate::tier_retire::RetireWorker<F::File>) {
        let cell = self.shared.cell.0;
        let Some(lane) = worker.lane_mut(cell) else { return };
        if let Some(part) = self.held_part.as_mut() {
            crate::tier_retire::cut_for_sim(part, lane);
        }
        if let Some(grants) = self.shared.tier.borrow_mut().as_mut().and_then(|t| t.grants_mut()) {
            crate::tier_retire::cut_for_sim(grants.part_mut(), lane);
        }
    }

    /// The drain's steps in order (ADR-0124 D2), each wait named by the
    /// hold it returns (ADR-0199 D3); `Ok` once nothing is left to wait on.
    fn drain_step(
        stop: &mut StopDrive,
        shared: &Shared<O, F>,
        stop_checkpoint: bool,
    ) -> Result<(), StopHold> {
        // Step 2: connections flush and close (QUIT's path — bytes read
        // after the mark are dropped; a command in flight finishes). The
        // stop's one walk marks every slot: an active one flushes, and a
        // `Peer` parser of any other state ends, so what is parsed and
        // queued runs and what is not yet parsed is released (ADR-0196
        // A1.1).
        if !stop.conns_marked {
            stop.conns_marked = true;
            Self::mark_every_slot(shared);
        }
        // A draining slot's pump still running its queue or shipping its
        // 1→0 deltas sends fabric ops; its slot stays occupied until the
        // pump returns, so it ends before the node-wide barrier too.
        let live = shared.conns.borrow().live();
        if live > 0 {
            return Err(StopHold::Connections { live });
        }
        stop.phase = StopPhase::Quiet;
        if !stop.finish {
            return Err(StopHold::NodeQuiet);
        }
        // No client-driven hop is in flight on the node, so no peer's apply
        // waits, runs or is in a lane here, and no verdict is owed.
        debug_assert!(shared.ns_applies.borrow().at_rest(), "apply-held-at-stop");
        debug_assert!(!shared.gated.waits(), "verdict-held-at-stop");
        // Nor does a send wait in a line of a pair: its connection would be
        // live.
        debug_assert!(shared.pair_lists.waiting() == 0, "send-held-at-stop");
        // Steps 3–4: a durable cell publishes its stop checkpoint, then
        // its final sync lands. A cell still in boot recovery has no
        // durable plane yet: it acked nothing, and its disk is the
        // previous life's — Drained.
        let mut durable = shared.durable.borrow_mut();
        if let Some(cell) = durable.as_mut() {
            cell.close_pressure();
            let control = shared.control.borrow();
            if stop_checkpoint && let Some(control) = control.as_ref() {
                let me = shared.cell.0;
                // ADR-0159 D3: the final credit issues once, after the
                // all-cells-Quiet barrier, even past ordinary exhaustion.
                // `set_control` accepted only this cell's credit, so it
                // raises the slot waited on below.
                let checkpoint = core::mem::replace(&mut stop.checkpoint, StopCheckpoint::Unwired);
                stop.checkpoint = match checkpoint {
                    StopCheckpoint::Ready(credit) => StopCheckpoint::Requested(credit.issue()),
                    StopCheckpoint::Unwired | StopCheckpoint::Requested(_) => checkpoint,
                };
                if let StopCheckpoint::Requested(epoch) = stop.checkpoint
                    && control.ckpt_board().slot(me).published() < epoch.get()
                {
                    return Err(StopHold::StopCheckpoint { epoch: epoch.get() });
                }
            }
            if !stop.final_sync_requested {
                stop.final_sync_requested = true;
                cell.request_final_sync();
                return Err(StopHold::FinalSyncRequested);
            }
            cell.quiescent().map_err(StopHold::Durable)?;
        }
        Ok(())
    }

    /// The stop's mark of every occupied slot (ADR-0124 D2, ADR-0196 A1.1).
    fn mark_every_slot(shared: &Shared<O, F>) {
        let mut rearms = shared.mark_rearms.borrow_mut();
        let mut conns = shared.conns.borrow_mut();
        conns.for_each_keyed_mut(|key, conn| {
            // Canary: the stop's mark reaches active slots alone, so a
            // `Peer` parser keeps its held bytes past the stop.
            #[cfg(inf_canary_stop_skips_peer_reader)]
            if !matches!(conn.slot(), super::conn::ConnSlot::Active { .. }) {
                return;
            }
            if conn.mark(shared.step_at(key)) {
                rearms.push(key);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The phase after `phase`: its match is exhaustive, so a phase added to
    /// the enum is a phase this walk must visit.
    fn next(phase: StopPhase) -> Option<StopPhase> {
        match phase {
            StopPhase::Serving => Some(StopPhase::Draining),
            StopPhase::Draining => Some(StopPhase::Quiet),
            StopPhase::Quiet => Some(StopPhase::Drained),
            StopPhase::Drained => None,
        }
    }

    #[test]
    fn a_report_reads_back_every_phase_and_none_before_the_first() {
        let report = StopReport::default();
        assert_eq!(report.last(), None, "no phase before the cell reads the stop");
        let mut phase = Some(StopPhase::Serving);
        while let Some(stored) = phase {
            report.store(stored);
            assert_eq!(report.last(), Some(stored));
            phase = next(stored);
        }
    }
}
