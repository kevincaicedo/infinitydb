//! The reactor loop (master plan §5.1): the 10 steps, typed budgets, and the
//! always-on iteration histogram. Tail protection is structural — every step
//! is bounded, so one connection's 4096-command pipeline cannot starve its
//! neighbours (the Vortex 966 ms lesson, M0-S07).
//!
//! Step map (numbers from §5.1):
//! ```text
//!  9+1  SUBMIT+REAP   one driver entry per iteration: flush queued ops,
//!                     harvest completions (Poll while spinning, Park idle)
//!   1   dispatch      plane.on_completion per completion, then due timers
//!                     one notice at a time under the turn's allowance
//!   2   FABRIC-IN     plane.fabric_in (bounded drain)
//!  3+4  PARSE+EXECUTE plane.before_execute (the turn's cold delivery, before
//!                     either executor pass), then
//!                     plane.parse_execute under the foreground budget,
//!                     then executor.run_ready for resumed futures
//!                     (`remote_first_execute` prepends a bounded run_ready
//!                     + FABRIC-OUT so resumed pumps' remote ops publish
//!                     before the local bulk — M2.5-S21 lever, default off)
//!   5   MAINTAIN      plane.maintain under the maintenance budget
//!   6   LOG           plane.seal_log (no-op at M0)
//!   7   RESPOND       plane.respond (queues Send ops)
//!   8   FABRIC-OUT    plane.fabric_out (publish + doorbells)
//!  10   IDLE          spin → park decision for the next iteration
//! ```
//! Ops queued anywhere in steps 1–8 ride the single submit at the top of the
//! next iteration (L3: one backend entry submits per iteration).
//!
//! The iteration histogram records **active** wall time (from the driver's
//! return to the end of FABRIC-OUT: the driver entry, with its submit, reap
//! and any park, is excluded) in microseconds — `loop_iter_p999_us` is the
//! frozen tripwire.

use std::io;
use std::mem::ManuallyDrop;
use std::rc::Rc;
use std::time::Duration;

use inf_alloc::BufferPool;
use inf_foundation::LogHistogram;
use inf_foundation::bounded::{CapCensus, ServeMark};
use inf_foundation::time::{Clock, Nanos};

use crate::cold::{ColdDeliveryBudget, ColdPreparationBudget};
use crate::driver::{BackendDriver, Completion, CompletionResult, IoOp, Wait};
use crate::executor::{CellExecutor, ExecutorProgress};
use crate::hold::{CellMemory, HoldsRing, Pinned};
use crate::limits::{PARK_CEILING_MAX, TIMER_DELIVERIES_PER_TURN};
use crate::sched::{GroupClass, GroupScheduler};
use crate::timer::{Consumed, TimerNotice, TimerOutcome, TimerSet, Timers};
use turn::TurnLedger;

/// Loop tuning. `Default` is the M0 reference shape.
#[derive(Copy, Clone, Debug)]
pub struct LoopConfig {
    /// Busy iterations with `Wait::Poll` after work goes quiet, before
    /// parking (adaptive idle, §5.1 step 10).
    pub spin_iters: u32,
    /// Ready entries (task polls and slot reclaims) one EXECUTE pass takes at most.
    pub exec_budget: usize,
    /// The longest park: a park ends by the earliest armed timer or this ceiling, whichever
    /// comes first, so every park carries a timeout.
    pub park_default: ParkCeiling,
    /// M2.5-S21 A/B knob: run reply-woken futures and publish staged fabric
    /// ops (an extra FABRIC-OUT) *before* PARSE+EXECUTE, so a remote hop
    /// issued by a resumed pump overlaps this iteration's local work instead
    /// of waiting for step 8. Each `run_ready` pass keeps its own
    /// `exec_budget` bound — two bounded slices, never a queue.
    pub remote_first_execute: bool,
}

impl Default for LoopConfig {
    fn default() -> LoopConfig {
        LoopConfig {
            spin_iters: 64,
            exec_budget: 1024,
            park_default: ParkCeiling::MAX,
            remote_first_execute: false,
        }
    }
}

/// The longest park a cell loop takes (ADR-0003 A1.2.7): at most [`PARK_CEILING_MAX`], by its
/// one constructor. A wake no doorbell rings — a waker used off its cell's thread — is drained by
/// the `run_ready` of the iteration the park opens, so the ceiling bounds its latency.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct ParkCeiling(Duration);

/// A park ceiling above [`PARK_CEILING_MAX`] was asked for.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct ParkCeilingTooLong {
    /// The ceiling asked for.
    pub asked: Duration,
}

impl core::fmt::Display for ParkCeilingTooLong {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "a park ceiling of {} µs is above the longest park a cell loop takes, {} µs",
            self.asked.as_micros(),
            PARK_CEILING_MAX.as_micros()
        )
    }
}

impl ParkCeiling {
    /// [`PARK_CEILING_MAX`] itself.
    pub const MAX: ParkCeiling = ParkCeiling(PARK_CEILING_MAX);

    /// `ceiling`, or the refusal when it is above [`PARK_CEILING_MAX`].
    ///
    /// # Errors
    /// [`ParkCeilingTooLong`] above the maximum.
    pub const fn new(ceiling: Duration) -> Result<ParkCeiling, ParkCeilingTooLong> {
        if ceiling.as_nanos() > PARK_CEILING_MAX.as_nanos() {
            return Err(ParkCeilingTooLong { asked: ceiling });
        }
        Ok(ParkCeiling(ceiling))
    }

    /// The ceiling.
    pub const fn get(self) -> Duration {
        self.0
    }
}

/// Per-iteration result (also the simulator's stepping observable).
#[derive(Copy, Clone, Debug, Default)]
pub struct IterStats {
    /// Completions dispatched this iteration.
    pub reaped: usize,
    /// Tasks this cell's executor polled, over both EXECUTE passes; a reclaimed slot is not
    /// one (ADR-0149 D3).
    pub polled: usize,
    /// Commands the plane reported executing.
    pub commands: u64,
    /// Fabric messages the plane reported moving (in + out).
    pub fabric_msgs: u64,
    /// Ops submitted at the top of this iteration.
    pub submitted: u64,
    /// Whether the iteration began by parking (idle).
    pub parked: bool,
    /// Whether it did work, the loop's own reading: the next entries poll
    /// `spin_iters` times before one parks, and an iteration without work
    /// spends one.
    pub had_work: bool,
    /// Active wall time, from the driver's return to the end of the iteration:
    /// excludes the driver entry (submit and reap) and any park.
    pub active: Nanos,
}

/// What the loop hands each plane step: op queueing, buffers, executor,
/// timers, budgets, and work accounting. Ops pushed here are flushed in the
/// next single submit — `LoopCx` never performs a syscall.
pub struct LoopCx<'a> {
    pub now: Nanos,
    pub pool: &'a mut BufferPool,
    pub executor: &'a mut CellExecutor,
    /// The loop's timer set: steps reach it through [`Self::timers`], which
    /// cannot deliver, so step 1 alone begins and consumes notices.
    timers: &'a mut TimerSet,
    ops: &'a mut Vec<IoOp>,
    /// The loop's groups and its cold turn slot, behind the one borrow the
    /// context holds for both: a turn is built at the iteration's first
    /// lend, never by the context (ADR-0181 R2, R3).
    turn: &'a mut TurnLedger,
    commands: u64,
    fabric_msgs: u64,
}

impl LoopCx<'_> {
    /// Queue an op for the next submit (step 9). No syscall. A `Send`'s
    /// buffer is in flight from here to its completion: the plane handed it
    /// to the driver, and the pool panics on its release meanwhile.
    pub fn push(&mut self, op: IoOp) {
        if let IoOp::Send { buf, .. } = op {
            self.pool.submit_send(buf);
        }
        self.ops.push(op);
    }

    /// Remaining budget for `class` this iteration.
    pub fn budget(&self, class: GroupClass) -> u32 {
        self.turn.sched.budget(class)
    }

    /// Charge `class` for work done; also feeds `cmds_per_iter` when the
    /// class is foreground.
    pub fn charge(&mut self, class: GroupClass, units: u32) {
        self.turn.sched.charge(class, units);
        if class == GroupClass::Foreground {
            self.commands += u64::from(units);
        }
    }

    /// The commands charged this iteration, which a planted check waits for.
    #[cfg(inf_canary_pressure_check_needs_traffic)]
    pub fn commands(&self) -> u64 {
        self.commands
    }

    /// Report fabric messages moved (feeds `fabric_msgs_per_batch`).
    pub fn note_fabric(&mut self, msgs: u64) {
        self.fabric_msgs += msgs;
    }

    /// Report a feed of kept bytes to a parser: work for the idle decision,
    /// though it completed no command.
    pub fn note_feed(&mut self) {
        self.turn.note_feed();
    }

    /// The loop's timer set at this turn's time: arm, cancel, close, read,
    /// and the successor of the notice being answered (ADR-0154 D3).
    pub fn timers(&mut self) -> Timers<'_> {
        Timers::new(self.timers, self.now)
    }

    /// Lends the iteration's cold delivery allowance to the one call
    /// `serve`, without clone or reset, then charges the Foreground group,
    /// through the scheduler, the units that call spent (ADR-0181 R2). The
    /// iteration's first lend of either allowance builds the turn; every
    /// later lend shares what it left, at any step. The charge is never
    /// [`Self::charge`], which counts commands.
    pub fn with_cold_delivery_budget<R>(
        &mut self,
        serve: impl FnOnce(&mut ColdDeliveryBudget) -> R,
    ) -> R {
        self.turn.lend_delivery(serve)
    }

    /// The iteration's cold preparation allowance, beside the delivery one
    /// and apart from it, built with it at the iteration's first lend of
    /// either (ADR-0181 R3). Its work is MAINTAIN's, which the plane
    /// charges, so this lend settles nothing.
    pub fn cold_preparation_budget(&mut self) -> &mut ColdPreparationBudget {
        self.turn.lend_preparation()
    }
}

// What the loop stores into its context as each iteration begins: three `u64` (the time and the
// two counters) and five borrows, 64 bytes on a 64-bit target. A ninth word is a store on every
// iteration of every cell, and the edit that adds one fails here; the cold turn is not one of
// them, since a lend builds it in the loop's own slot (ADR-0181 A1).
const _: () = assert!(
    size_of::<LoopCx<'static>>() == 3 * size_of::<u64>() + 5 * size_of::<&mut u8>(),
    "the loop context is three u64 and five borrows"
);

impl core::fmt::Debug for LoopCx<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "LoopCx {{ now: {}, queued_ops: {} }}", self.now, self.ops.len())
    }
}

/// One cell's data plane, driven by [`CellLoop::run_iteration`]. Implemented
/// by `inf-server`'s cell (real plane) and by test/sim planes. Default
/// no-ops let M0 planes implement only what exists (e.g. `seal_log` is M2).
pub trait CellPlane {
    /// Step 1: one reaped completion (accept/recv/send/close result).
    fn on_completion(&mut self, cx: &mut LoopCx<'_>, c: Completion);
    /// Step 1, after the completions: one due arm of the loop's timer set,
    /// as its notice. The answer is `Complete`, or the successor
    /// `cx.timers().successor` made for this notice; the loop consumes the
    /// notice before it begins the next (ADR-0154 D2, D3).
    fn on_timer<'n>(&mut self, cx: &mut LoopCx<'_>, notice: &'n TimerNotice) -> TimerOutcome<'n> {
        let _ = (cx, notice);
        TimerOutcome::Complete
    }
    /// Step 2: drain inbound fabric rings (bounded).
    fn fabric_in(&mut self, cx: &mut LoopCx<'_>) {
        let _ = cx;
    }
    /// The head of steps 3+4, once an iteration, after FABRIC-IN and before
    /// either executor pass polls (ADR-0181 R2): the plane serves its turn's
    /// cold delivery through `cx.with_cold_delivery_budget`, so a task its
    /// replies woke never runs ahead of the delivery the turn owes. It
    /// parses no command, submits no I/O, starts no task and renews no
    /// budget; the lend charges the delivery units its call spent to the
    /// Foreground group as the call ends. A plane with no cold reads keeps
    /// this no-op, and a plane with nothing ready lends nothing.
    fn before_execute(&mut self, cx: &mut LoopCx<'_>) {
        let _ = cx;
    }
    /// Steps 3+4: parse frames and execute commands under
    /// `cx.budget(Foreground)`, charging what was used.
    fn parse_execute(&mut self, cx: &mut LoopCx<'_>);
    /// Step 5: maintenance slices under `cx.budget(Maintenance)` (M0: stats
    /// flush only).
    fn maintain(&mut self, cx: &mut LoopCx<'_>) {
        let _ = cx;
    }
    /// Step 6: seal the iteration's log batch (M0: no-op, M2: writev+fsync).
    fn seal_log(&mut self, cx: &mut LoopCx<'_>) {
        let _ = cx;
    }
    /// Step 7: flush response buffers as Send ops.
    fn respond(&mut self, cx: &mut LoopCx<'_>);
    /// Step 8: publish outbound fabric batches. Return `true` if more work
    /// is pending (keeps the loop in Poll instead of parking).
    fn fabric_out(&mut self, cx: &mut LoopCx<'_>) -> bool {
        let _ = cx;
        false
    }
    /// Called when the loop is about to park. The plane may publish its
    /// "parked" flag here (doorbell wakeups, M0-R1) and must return `true`
    /// if a final check found pending work — the loop then polls instead of
    /// parking. Default: park unconditionally.
    fn before_park(&mut self) -> bool {
        false
    }
}

/// A cell loop's word that it speaks for the driver it owns: made only here,
/// so a driver gives its pin to its own loop and to nothing else (ADR-0222
/// D3).
#[derive(Debug)]
pub struct LoopSeal(());

/// The cell reactor. Owns the driver, buffer pool, executor, timers,
/// scheduler, and the always-on iteration histogram. `run_iteration` is a
/// single step — `inf-sim` drives it deterministically; `infinityd` wraps it
/// in `loop {}`.
pub struct CellLoop<D: BackendDriver, C: Clock> {
    /// The cell's serve mark until the first iteration takes it: every step
    /// before that iteration is the cell's assembly (ADR-0163 D2's census).
    serve_mark: Option<ServeMark>,
    /// The census the mark belongs to, kept after the mark is taken (or
    /// dropped untaken) so the loop's `Drop` marks it `Stopping`.
    census: Rc<CapCensus>,
    driver: D,
    clock: C,
    pool: BufferPool,
    executor: CellExecutor,
    /// The cell's fixed timer set, its owners reserved by the cell's hosts
    /// before the loop exists; step 1 delivers its due arms.
    timers: TimerSet,
    /// The groups, the count of iterations begun and the cold turn slot.
    turn: TurnLedger,
    config: LoopConfig,
    ops: Vec<IoOp>,
    completions: Vec<Completion>,
    iter_hist_us: LogHistogram,
    spin_left: u32,
    /// SQE-carrying enters only (ADR-0276 D1) — the L3 ratio denominator.
    submits: u64,
    /// Every driver enter (incl. zero-SQE harvests) — `cqes_per_reap`.
    enters_total: u64,
    sqes_total: u64,
    cqes_total: u64,
    commands_total: u64,
    fabric_total: u64,
}

impl<D: BackendDriver, C: Clock> CellLoop<D, C> {
    /// The loop of one cell. `serve_mark` is that cell's census mark, minted
    /// beside the census its containers register with: the loop takes it as
    /// its first iteration begins, so the census serves from then on.
    /// `timers` is the cell's timer set, built on that census with every
    /// owner the cell's hosts hold already reserved (ADR-0154 D1): the loop
    /// alone delivers its arms. `executor` is the cell's executor, built
    /// from its layout on that census (ADR-0177 D2), with the plane-start
    /// tasks the cell's setup made on it before handing it to the loop.
    pub fn new(
        driver: D,
        clock: C,
        pool: BufferPool,
        config: LoopConfig,
        serve_mark: ServeMark,
        timers: TimerSet,
        executor: CellExecutor,
    ) -> CellLoop<D, C> {
        CellLoop {
            census: Rc::clone(serve_mark.census()),
            serve_mark: Some(serve_mark),
            driver,
            clock,
            pool,
            executor,
            timers,
            turn: TurnLedger::new(GroupScheduler::m0_default()),
            config,
            ops: Vec::with_capacity(256),
            completions: Vec::with_capacity(256),
            iter_hist_us: LogHistogram::new(),
            // The first iteration polls: the plane arms its accept in its
            // first PARSE, after the wait — a park there is a boot stall of
            // one `park_default` (batch 61, lane L11).
            spin_left: config.spin_iters.max(1),
            submits: 0,
            enters_total: 0,
            sqes_total: 0,
            cqes_total: 0,
            commands_total: 0,
            fabric_total: 0,
        }
    }

    /// One loop iteration. See module docs for the step map.
    ///
    /// # Errors
    /// Backend-fatal errors only (the ring/queue itself failed); per-op
    /// errors arrive as completions.
    pub fn run_iteration(&mut self, plane: &mut impl CellPlane) -> io::Result<IterStats> {
        self.take_serve_mark();
        // ---- steps 9 (prev iteration's ops) + 1 (reap): ONE driver entry.
        let wait = self.idle_wait(plane);
        let parked = matches!(wait, Wait::Park { .. });
        let submitted = self.ops.len() as u64;
        for op in self.ops.drain(..) {
            self.driver.push(op);
        }
        self.completions.clear();
        let reaped = self.driver.submit_and_reap(&mut self.pool, wait, &mut self.completions)?;
        // Count REAL backend work (driver stats), not plane-pushed ops: the
        // driver adds provided-buffer restocks, multishot re-arms, and
        // short-write resubmits — exactly the syscall amortization L3 gates.
        #[cfg(not(feature = "no-tripwires"))]
        {
            let stats = self.driver.submit_stats();
            // ADR-0276 D1: zero-SQE enters (DEFER_TASKRUN harvesting during
            // spin) are reaping, not submission — they don't enter the L3
            // batching ratio, and neither do the entries of a submitting
            // turn made only to reap (ADR-0276 D1). All enters still feed
            // `cqes_per_reap`.
            if stats.sqes > 0 {
                // Canary: a submitting turn's harvests count as submits.
                let harvests = if cfg!(inf_canary_harvest_counted) { 0 } else { stats.harvests };
                self.submits += (stats.syscalls - harvests).max(1);
                self.sqes_total += stats.sqes;
            }
            self.enters_total += stats.syscalls.max(1);
            self.cqes_total += reaped as u64;
        }

        // Active time starts at the driver's return: submit, reap and any park
        // are excluded. The groups refill and the iteration count, the cold
        // turn's epoch, advances; nothing of the turn is built here (ADR-0181
        // R2).
        let start = self.clock.now();
        self.turn.begin_iteration();

        let commands;
        let had_work;
        let fabric_msgs;
        let polled;
        {
            let mut cx = LoopCx {
                now: start,
                pool: &mut self.pool,
                executor: &mut self.executor,
                timers: &mut self.timers,
                ops: &mut self.ops,
                turn: &mut self.turn,
                commands: 0,
                fabric_msgs: 0,
            };

            // ---- step 1: dispatch completions, then due timers.
            for c in self.completions.drain(..) {
                // A buffer a completion carries is a `Send`'s (the driver
                // contract): it leaves flight before the plane sees it.
                if let CompletionResult::Sent { buf }
                | CompletionResult::Error { buf: Some(buf), .. } = c.result
                {
                    cx.pool.complete_send(buf);
                }
                plane.on_completion(&mut cx, c);
            }
            deliver_due(plane, &mut cx, start);

            // ---- step 2: FABRIC-IN.
            plane.fabric_in(&mut cx);

            // ---- steps 3+4's head: the turn's cold delivery, before either
            // executor pass; each delivery lend charges Foreground through
            // the scheduler as it ends (a delivery is not a command:
            // `cmds_per_iter` stays the plane's). Canary: delivery at
            // `parse_execute`'s head, after the early executor pass.
            #[cfg(not(inf_canary_cold_delivery_after_execute))]
            plane.before_execute(&mut cx);

            // ---- steps 3+4: PARSE + EXECUTE (foreground budget).
            // Remote-first ordering (M2.5-S21 lever): futures woken by this
            // iteration's FABRIC-IN replies dispatch their follow-on remote
            // ops NOW, and an early FABRIC-OUT makes them peer-visible before
            // the local parse+execute bulk — the hop RTT overlaps local work.
            // Off by default; both slices stay bounded by `exec_budget`.
            let mut early = ExecutorProgress::default();
            if self.config.remote_first_execute {
                early = cx.executor.run_ready(self.config.exec_budget);
                // A polled task may have staged a remote op; a reclaim stages none.
                if early.tasks_polled > 0 {
                    plane.fabric_out(&mut cx);
                }
            }
            #[cfg(inf_canary_cold_delivery_after_execute)]
            plane.before_execute(&mut cx);
            plane.parse_execute(&mut cx);
            let late = cx.executor.run_ready(self.config.exec_budget);
            polled = early.tasks_polled + late.tasks_polled;
            // Both passes' entries, polls and reclaims, decide the idle step below: a
            // reclaim returned a slot its class's admission may take, so it is work as a
            // poll is (ADR-0149 D3).
            let entries = early.entries() + late.entries();

            // ---- step 5: MAINTAIN (maintenance budget).
            plane.maintain(&mut cx);

            // ---- step 6: LOG.
            plane.seal_log(&mut cx);

            // ---- step 7: RESPOND.
            plane.respond(&mut cx);

            // ---- step 8: FABRIC-OUT.
            let fabric_pending = plane.fabric_out(&mut cx);

            commands = cx.commands;
            fabric_msgs = cx.fabric_msgs;

            // ---- step 10: IDLE policy for the next iteration. A task
            // woken after run_ready (steps 5–8) is work too: parking on
            // top of it would delay it a full park timeout.
            had_work = reaped > 0
                || entries > 0
                || commands > 0
                || cx.turn.fed()
                || fabric_msgs > 0
                || fabric_pending
                || !cx.ops.is_empty()
                || cx.executor.has_ready();
            if had_work {
                self.spin_left = self.config.spin_iters;
            } else {
                self.spin_left = self.spin_left.saturating_sub(1);
            }
        }

        let active = self.clock.now().saturating_sub(start);
        // The always-on tripwires (§16). `no-tripwires` exists ONLY for the
        // M0-S19 A/B artifact proving they cost nothing — never ship it. The
        // iteration count is not one of them: it is the cold turn's epoch,
        // advanced as the iteration began, and the tripwires read it.
        #[cfg(not(feature = "no-tripwires"))]
        {
            self.iter_hist_us.record(active.as_micros());
            self.commands_total += commands;
            self.fabric_total += fabric_msgs;
        }

        Ok(IterStats { reaped, polled, commands, fabric_msgs, submitted, parked, had_work, active })
    }

    /// The serve mark, once, as the first iteration begins: the census its
    /// containers registered with leaves `Assembling` here and nowhere else.
    fn take_serve_mark(&mut self) {
        if let Some(mark) = self.serve_mark.take() {
            #[cfg(not(inf_canary_serve_mark_skipped))]
            mark.take();
            // Canary: the mark is dropped untaken, so the census stays
            // `Assembling` — what a loop marking another census leaves.
            #[cfg(inf_canary_serve_mark_skipped)]
            drop(mark);
        }
    }

    /// The next driver entry's wait, step 10's idle decision. It polls
    /// while spinning; with a queued task, which vetoes the park outright,
    /// so a task woken after `run_ready` is never parked on, at every
    /// `spin_iters`, 0 included; and with a timer due at one read of the
    /// clock, beside the task (ADR-0154 D3: a due timer is ready work even
    /// when the turn's allowance is spent). Then `before_park`: the plane
    /// publishes its parked flag and vetoes the park if a final doorbell
    /// check finds work, the lost-wakeup handshake. A park ends by the
    /// earliest arm, from the same read, or `park_default`. The clock is
    /// read only with a timer armed.
    fn idle_wait(&mut self, plane: &mut impl CellPlane) -> Wait {
        if self.spin_left > 0 || self.executor.has_ready() {
            return Wait::Poll;
        }
        let now = (self.timers.armed() > 0).then(|| self.clock.now());
        let due = now.is_some_and(|now| self.timers.due(now));
        // Canary: the decision ignores a due timer and parks on it.
        #[cfg(inf_canary_timer_park_hides_due)]
        let due = {
            let _ = due;
            false
        };
        if due || plane.before_park() {
            return Wait::Poll;
        }
        let timeout = self.park_timeout(now);
        // Canary: with no timer armed the park passes no timeout, so it waits without limit.
        #[cfg(inf_canary_park_without_ceiling)]
        if now.is_none() {
            let _ = timeout;
            return Wait::Park { timeout: None };
        }
        Wait::Park { timeout: Some(timeout) }
    }

    /// A park's timeout: until the earliest arm from `now`, the decision's
    /// clock read (`None` with nothing armed), capped by `park_default`, the
    /// loop's ceiling, which caps every park (ADR-0003 A1.2.7). Not due at
    /// `now` means its deadline is past `now`, so the timer term is positive
    /// and exact: the heap walks no tick boundaries.
    fn park_timeout(&self, now: Option<Nanos>) -> Duration {
        let ceiling = self.config.park_default.get();
        now.zip(self.timers.next_deadline())
            .map(|(now, deadline)| Duration::from_nanos(deadline.saturating_sub(now).0))
            .map_or(ceiling, |to_next_timer| to_next_timer.min(ceiling))
    }

    /// Always-on lifetime iteration histogram (µs). The §6 gate subtracts
    /// fresh bucket snapshots around each loaded window (ADR-0136).
    pub fn iteration_histogram(&self) -> &LogHistogram {
        &self.iter_hist_us
    }

    /// Raw lifetime counters `(submits, sqes, cqes, iterations, commands,
    /// fabric_msgs)` — the scrape side computes *windowed* deltas from two
    /// snapshots so idle iterations don't dilute under-load ratios (the
    /// lifetime ratios in [`tripwires`](Self::tripwires) include parks).
    pub fn counters(&self) -> [u64; 6] {
        [
            self.submits,
            self.sqes_total,
            self.cqes_total,
            self.turn.iterations(),
            self.commands_total,
            self.fabric_total,
        ]
    }

    /// Frozen tripwire snapshot for the control-thread scrape (M0-S19):
    /// `(sqes_per_submit, cqes_per_reap, cmds_per_iter, fabric_msgs_per_batch,
    /// loop_iter_p999_us)`, ratios ×1000 to stay integral.
    pub fn tripwires(&self) -> [(&'static str, u64); 5] {
        use inf_foundation::tripwire as tw;
        let per = |total: u64, n: u64| (total * 1000).checked_div(n).unwrap_or(0);
        [
            (tw::SQES_PER_SUBMIT, per(self.sqes_total, self.submits)),
            (tw::CQES_PER_REAP, per(self.cqes_total, self.enters_total)),
            (tw::CMDS_PER_ITER, per(self.commands_total, self.turn.iterations())),
            (tw::FABRIC_MSGS_PER_BATCH, per(self.fabric_total, self.turn.iterations())),
            (tw::LOOP_ITER_P999_US, self.iter_hist_us.percentile(99.9)),
        ]
    }

    /// The ops the plane pushed during the last iteration, not yet
    /// submitted: the next iteration's first driver entry takes them whole,
    /// so between two iterations they wait here and the driver's own queue
    /// holds none of them. Population: this cell's loop.
    pub fn next_submit_ops(&self) -> &[IoOp] {
        &self.ops
    }

    /// This loop's driver as a cell's recovery takes it (ADR-0222 D3): the
    /// one way to a `&Pinned`, so a cell recovers only over the ring its own
    /// loop drives. None where the driver was built without a hold.
    pub fn pinned(&self) -> Option<&Pinned>
    where
        D: HoldsRing,
    {
        self.driver.pin(&LoopSeal(()))
    }

    /// Ends the loop at a clean stop, its driver asked first to give the data
    /// directory's hold back (ADR-0222 D4). The loop is gone with the call, so
    /// nothing is submitted after it. Its plane goes with it: freed after the
    /// ring is closed, and left to the process's end, which is next, while a
    /// request of the ring is over the plane's memory. A closed ring ends no
    /// such request, and what it writes is whatever that memory then holds. A
    /// panic on the way frees nothing of the plane: this frame, which drops
    /// before its caller's [`EndsOnPanic`](crate::EndsOnPanic), drops it at the
    /// driver's answer alone.
    pub fn release<P: CellPlane>(mut self, plane: P)
    where
        D: HoldsRing,
    {
        let plane = ManuallyDrop::new(plane);
        let memory = self.driver.release_hold(&LoopSeal(()));
        drop(self);
        match memory {
            CellMemory::Free => drop(ManuallyDrop::into_inner(plane)),
            CellMemory::InFlight => {}
        }
    }

    pub fn driver(&self) -> &D {
        &self.driver
    }

    pub fn pool(&self) -> &BufferPool {
        &self.pool
    }

    pub fn executor(&self) -> &CellExecutor {
        &self.executor
    }

    /// Timers armed on this cell now: at most the set's positions.
    pub fn armed_timers(&self) -> u32 {
        self.timers.armed()
    }

    /// The cell's timer set, read only: an owner's phase and the earliest
    /// armed deadline, which a harness reads between iterations.
    pub fn timer_set(&self) -> &TimerSet {
        &self.timers
    }

    /// The iteration whose lend last built this loop's cold turn, counted
    /// as [`Self::counters`] counts iterations, from 1; 0 while no lend has
    /// built one. An iteration in which no step lends leaves it as it was.
    pub fn cold_turn_built_at(&self) -> u64 {
        self.turn.cold_built_at()
    }
}

/// Step 1's timer allowance (ADR-0154 D3): the callbacks the turn may
/// still begin, the lesser of `TIMER_DELIVERIES_PER_TURN` and the
/// Maintenance group's budget when step 1 begins. The loop's alone:
/// private and neither `Copy` nor `Clone`, so no plane step can read, keep
/// or reset it, and a cancel, a reserve or a successor refills nothing.
struct Allowance {
    left: u32,
}

impl Allowance {
    fn for_turn(maintenance_budget: u32) -> Allowance {
        Allowance { left: TIMER_DELIVERIES_PER_TURN.min(maintenance_budget) }
    }

    /// Spends one unit for a callback about to begin; `false` once spent.
    fn take(&mut self) -> bool {
        let Some(left) = self.left.checked_sub(1) else { return false };
        // Canary: a begun callback spends no unit.
        #[cfg(not(inf_canary_timer_allowance_unspent))]
        {
            self.left = left;
        }
        #[cfg(inf_canary_timer_allowance_unspent)]
        let _ = left;
        true
    }
}

/// Step 1's timers (ADR-0154 D3): the due arms in (deadline, position)
/// order, one notice at a time — begun, answered by the plane, consumed
/// before the next — each charged one Maintenance unit, while the turn's
/// allowance lasts. `due` is the gate: one compare of the minimum, which is
/// all an iteration with nothing due pays. A timer still due waits for the
/// next turn's step 1, and the park decision polls on it meanwhile.
fn deliver_due(plane: &mut impl CellPlane, cx: &mut LoopCx<'_>, now: Nanos) {
    let mut allowance = Allowance::for_turn(cx.budget(GroupClass::Maintenance));
    while cx.timers.due(now) && allowance.take() {
        let Some(notice) = cx.timers.begin(now) else { break };
        cx.charge(GroupClass::Maintenance, 1);
        let outcome = plane.on_timer(cx, &notice);
        let consumed = cx.timers.consume(&notice, outcome);
        debug_assert_ne!(consumed, Consumed::Stale, "the loop consumes the notice it began");
    }
}

impl<D: BackendDriver, C: Clock> core::fmt::Debug for CellLoop<D, C> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "CellLoop {{ iterations: {}, live_tasks: {}, armed_timers: {} }}",
            self.turn.iterations(),
            self.executor.live_tasks(),
            self.timers.armed()
        )
    }
}

impl<D: BackendDriver, C: Clock> Drop for CellLoop<D, C> {
    /// The cell stops here: the census is marked `Stopping` before the
    /// loop's fields (its executor, timers and driver) drop, so a container
    /// they own drops as process teardown. The cell's plane marks it too,
    /// in its own `Drop`, and the mark is idempotent, so whichever of the
    /// two drops first marks and the order between them is no one's.
    fn drop(&mut self) {
        self.census.mark_stopping();
    }
}

/// The loop's turn accounts (ADR-0181 R2 and R3, as A1.1 to A1.4 amend
/// them), in a module of their own so that its privacy is the rule: the
/// slot's budgets are reached only through [`TurnLedger::lend_delivery`],
/// the call that settles what it lent, and [`TurnLedger::lend_preparation`],
/// both by way of the slot's one accessor.
mod turn {
    use crate::cold::{ColdDeliveryBudget, ColdPreparationBudget, ColdTurn};
    use crate::sched::{GroupClass, GroupScheduler};

    /// The groups, the count of iterations begun, which is the cold turn's
    /// epoch, and the cold turn slot with the iteration that built it.
    pub(super) struct TurnLedger {
        pub(super) sched: GroupScheduler,
        /// Iterations begun: advanced once as each begins, by
        /// [`Self::begin_iteration`] alone, with a wrapping add compared
        /// for equality. A wrap, 2^64 iterations on (5,800 years at 10^8 a
        /// second), lets one iteration spend what a turn that old left: at
        /// most a turn's allowance, never more.
        iterations: u64,
        /// The slot: one turn, both budgets, built whole at an iteration's
        /// first lend; between lends nobody reads or writes it.
        cold: ColdTurn,
        /// The iteration that built the slot. It starts at 0, which no
        /// iteration bears (the first is 1), so no lend spends what the
        /// construction put there.
        cold_built_at: u64,
        /// The iteration that last fed a parser kept bytes, 0 before any: a
        /// mark compared for equality, so no iteration resets it.
        fed_at: u64,
    }

    impl TurnLedger {
        pub(super) fn new(sched: GroupScheduler) -> TurnLedger {
            TurnLedger {
                sched,
                iterations: 0,
                cold: ColdTurn::begin(),
                cold_built_at: 0,
                fed_at: 0,
            }
        }

        /// An iteration begins: the groups refill and the epoch advances,
        /// one add; nothing of the slot is read or written.
        pub(super) fn begin_iteration(&mut self) {
            self.sched.refill();
            self.iterations = self.iterations.wrapping_add(1);
            // Canary: the loop builds a turn as each iteration begins.
            #[cfg(inf_canary_cold_turn_eager)]
            let _ = self.cold_turn();
        }

        /// This iteration fed a parser kept bytes.
        pub(super) fn note_feed(&mut self) {
            self.fed_at = self.iterations;
        }

        /// Whether this iteration fed a parser kept bytes.
        pub(super) fn fed(&self) -> bool {
            self.fed_at == self.iterations
        }

        /// Iterations begun.
        pub(super) fn iterations(&self) -> u64 {
            self.iterations
        }

        /// The iteration that last built the slot; 0 before any.
        pub(super) fn cold_built_at(&self) -> u64 {
            self.cold_built_at
        }

        /// The slot's one accessor: the iteration's turn, built whole here
        /// when another iteration built it, and lent as it stands when this
        /// one did, a spent allowance included.
        fn cold_turn(&mut self) -> &mut ColdTurn {
            let stale = self.cold_built_at != self.iterations;
            // Canary: every lend builds the turn.
            #[cfg(inf_canary_cold_turn_per_lend)]
            let stale = {
                let _ = stale;
                true
            };
            if stale {
                self.cold = ColdTurn::begin();
                self.cold_built_at = self.iterations;
            }
            &mut self.cold
        }

        /// The delivery lend: `serve` spends from the iteration's
        /// allowance, and Foreground is charged the growth of the budget's
        /// spent count across the call. The count is never reset, so the
        /// turn's spent units stay whole and each is charged once.
        pub(super) fn lend_delivery<R>(
            &mut self,
            serve: impl FnOnce(&mut ColdDeliveryBudget) -> R,
        ) -> R {
            let budget = self.cold_turn().delivery();
            let spent_before = budget.spent();
            let served = serve(budget);
            // `serve` holds no path back to this ledger, so nothing rebuilt
            // the turn, and a budget's spent count only grows.
            let spent = self.cold.delivery().spent() - spent_before;
            if spent > 0 {
                self.sched.charge(GroupClass::Foreground, spent);
            }
            served
        }

        /// The preparation lend: the iteration's allowance, built with the
        /// delivery one at the iteration's first lend of either.
        pub(super) fn lend_preparation(&mut self) -> &mut ColdPreparationBudget {
            self.cold_turn().preparation()
        }
    }
}
