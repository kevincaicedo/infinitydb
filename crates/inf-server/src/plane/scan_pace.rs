//! A cell's pace of `.SCAN` legs (ADR-0241 D6): one token bucket of
//! `QL_SCAN_BURST` token at `QL_SCAN_LEGS_PER_SEC`, and a FIFO of at most
//! `QL_SCAN_PARKED_MAX` parked legs. A leg that finds a token and nothing
//! parked walks at once; one that finds no token, or legs parked, parks
//! behind them, and the cell's `scan_pace` timer, armed for the next token,
//! starts the oldest at its fire and is re-armed while a leg is parked; one
//! that finds the set full is refused, nothing walked.
//!
//! A parked leg waits on the injected clock alone: it is parked before it
//! takes any borrow, lease or gate unit, and holds only its own bytes, on
//! the cell's `scan_parked_bytes`. The pace decides; its caller arms the
//! timer for the deadline the pace answers and walks the leg it hands out
//! through [`ScanPace::run`], with the [`PaceToken`] only the pace
//! constructs: the walk takes a [`Paced`] that `run` alone builds, and
//! `run` debits the units the walk returns, on its answer and on its error,
//! in the one call (ADR-0241 A2.1): no walk runs past the
//! pace, and none goes undebited. A leg past `QL_SCAN_QUOTA` moves the
//! bucket's next token one interval later for each quota past the first,
//! a part counting as one; under it, no refund. A leg is built for its park
//! alone: one that walks at once, or is refused, is read where it arrived
//! and copies nothing.
//!
//! The tokens sit on the timer set's grid (ADR-0154): the next is one
//! interval past the clock read rounded down to the set's resolution, so a
//! parked leg's fire lands at the loop's first read at or after its token,
//! never a resolution late, and parked legs start at least one interval
//! apart: a push moves the next token whole intervals.
//!
//! | Tokens | Parked | Event | Next |
//! |---|---|---|---|
//! | one | none | a leg arrives | it walks; no token is left |
//! | none | none | a leg arrives | parked; the timer armed for the next token |
//! | any | some, under the cap | a leg arrives | parked behind them |
//! | any | at the cap | a leg arrives | refused `Busy` |
//! | one | some | the timer fires | the oldest walks; re-armed while one is parked |
//! | none | some | the timer fires | nothing walks; re-armed for the next token (a push's fire) |
//! | any | none | the timer fires | nothing; the timer stays disarmed |
//! | any | any | a walk returns u units | the next token ⌈u ÷ quota⌉ − 1 intervals later |

use core::cell::RefCell;
use core::marker::PhantomData;

use inf_foundation::time::Nanos;
use inf_query::limits::QL_SCAN_QUOTA;
use inf_runtime::TIMER_RESOLUTION;

use crate::limits::{QL_SCAN_PARKED_MAX, QL_SCAN_TOKEN_INTERVAL};

// A token interval is whole ticks of the timer set, so a token on its grid
// is a deadline the set keeps exactly.
const _: () = assert!(
    QL_SCAN_TOKEN_INTERVAL.0.is_multiple_of(TIMER_RESOLUTION.0),
    "the token interval is whole timer ticks"
);

/// A cell's scan pace over parked legs of type `L`.
pub(in crate::plane) struct ScanPace<L> {
    parked: Parked<L>,
    /// When the bucket's one token is next whole: a token exists when the
    /// clock reads at or past it.
    token_at: Nanos,
    /// The deadline the timer is armed for, if the pace armed it.
    armed: Option<Nanos>,
    counters: PaceCounters,
}

/// The pace's counters, cell population.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::plane) struct PaceCounters {
    /// Legs that parked before they walked (`scan_paced_waits`).
    pub(in crate::plane) paced_waits: u64,
    /// Legs refused at a full parked set (`scan_parked_refusals`).
    pub(in crate::plane) parked_refusals: u64,
    /// Token intervals pushed by legs past their quota
    /// (`scan_pace_pushed_intervals`).
    pub(in crate::plane) pushed_intervals: u64,
}

/// The pace's receipt for one scan leg's walk (ADR-0241 D6): constructed
/// here alone, by an arrival that took a token or a fire that started the
/// oldest parked leg, and taken by the walk, so a walk without one does not
/// compile. Neither `Clone` nor `Copy`: one walk a token.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::plane) struct PaceToken(());

/// A walk under way inside [`ScanPace::run`], which alone builds it: a scan
/// leg's walk takes it, so every walk is one whose units the pace debits.
/// Its lifetime is `run`'s borrow of the token, so none outlives its call.
pub(in crate::plane) struct Paced<'t>(PhantomData<&'t PaceToken>);

/// What an arrival meets.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::plane) enum Arrived {
    /// It walks now, a token taken.
    Walk(PaceToken),
    /// Parked; `arm` is the timer's deadline when this park armed it.
    Parked { arm: Option<Nanos> },
    /// The parked set is full: refused, nothing walked.
    Busy,
}

/// What a fire does: the oldest parked leg it starts, with its token, if a
/// token exists, and the deadline the timer is re-armed for while a leg is
/// parked.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::plane) struct Fired<L> {
    pub(in crate::plane) walk: Option<(L, PaceToken)>,
    pub(in crate::plane) rearm: Option<Nanos>,
}

impl<L> ScanPace<L> {
    /// A pace with its token whole and nothing parked.
    pub(in crate::plane) fn new() -> ScanPace<L> {
        ScanPace {
            parked: Parked::new(),
            token_at: Nanos(0),
            armed: None,
            counters: PaceCounters::default(),
        }
    }

    /// A leg arrives at `now`; `park` builds it, and the bytes it retains,
    /// when it parks.
    pub(in crate::plane) fn arrive(
        &mut self,
        now: Nanos,
        park: impl FnOnce() -> (L, usize),
    ) -> Arrived {
        // The plant: an arrival that finds a token walks past the parked.
        let behind = !self.parked.is_empty() && !cfg!(inf_canary_scan_pace_arrival_jumps);
        if !behind && self.take_token(now) {
            return Arrived::Walk(PaceToken(()));
        }
        if self.parked.is_full() {
            // The plant: a full set walks its arrival, unpaced.
            if cfg!(inf_canary_scan_pace_no_cap) {
                return Arrived::Walk(PaceToken(()));
            }
            self.counters.parked_refusals += 1;
            return Arrived::Busy;
        }
        let (leg, bytes) = park();
        if self.parked.push(leg, bytes).is_err() {
            debug_assert!(false, "a set not full takes its arrival");
            return Arrived::Busy;
        }
        self.counters.paced_waits += 1;
        if self.armed.is_some() {
            return Arrived::Parked { arm: None };
        }
        let arm = self.arm_for_token();
        Arrived::Parked { arm: Some(arm) }
    }

    /// The timer armed for the pace fires at `now`.
    pub(in crate::plane) fn fire(&mut self, now: Nanos) -> Fired<L> {
        self.armed = None;
        if self.parked.is_empty() {
            return Fired { walk: None, rearm: None };
        }
        let walk = if self.take_token(now) {
            self.parked.pop().map(|leg| (leg, PaceToken(())))
        } else {
            None
        };
        // The plants: a fire that started a leg, or one that found the token
        // pushed past it, arms nothing, so the rest wait for an arrival's
        // arm that never comes.
        let skip = match walk {
            Some(_) => cfg!(inf_canary_scan_pace_fire_no_rearm),
            None => cfg!(inf_canary_scan_pace_no_token_fire_no_rearm),
        };
        let rearm = (!self.parked.is_empty() && !skip).then(|| self.arm_for_token());
        Fired { walk, rearm }
    }

    /// Takes the token if one exists at `now`; the next is one interval past
    /// `now` rounded down to the timer set's resolution, on the set's grid,
    /// so the fire armed for it lands at the first read at or after it.
    fn take_token(&mut self, now: Nanos) -> bool {
        // The plant: the bucket always holds a token.
        if now < self.token_at && !cfg!(inf_canary_scan_pace_no_token) {
            return false;
        }
        let tick = Nanos(now.0 - now.0 % TIMER_RESOLUTION.0);
        self.token_at = tick.saturating_add(QL_SCAN_TOKEN_INTERVAL);
        debug_assert!(self.token_at > now, "the next token is past the read that took one");
        true
    }

    /// Runs the walk `token` started and debits the units it returns, on its
    /// answer and on its error alike (ADR-0241 A2.1): one call, so no
    /// caller settles and none can skip it. The pace is borrowed for the
    /// debit alone, after the walk.
    pub(in crate::plane) fn run<R>(
        pace: &RefCell<ScanPace<L>>,
        token: PaceToken,
        walk: impl for<'t> FnOnce(Paced<'t>) -> (R, u64),
    ) -> R {
        let (answer, units) = walk(Paced(PhantomData));
        pace.borrow_mut().debit(token, units);
        answer
    }

    /// A walk of `units` under `token`: past the quota, the next token moves
    /// one interval later for each quota past the first, a part counting as
    /// one; at or under it, nothing (no refund). A push is whole intervals,
    /// so the token stays on the timer set's grid.
    fn debit(&mut self, token: PaceToken, units: u64) {
        let PaceToken(()) = token;
        let quota = u64::from(QL_SCAN_QUOTA.get());
        let intervals = units.div_ceil(quota).saturating_sub(1);
        // The plant: a leg past its quota pushes nothing.
        if intervals == 0 || cfg!(inf_canary_scan_pace_overrun_undebited) {
            return;
        }
        let push = QL_SCAN_TOKEN_INTERVAL.0.saturating_mul(intervals);
        self.token_at = self.token_at.saturating_add(Nanos(push));
        self.counters.pushed_intervals = self.counters.pushed_intervals.saturating_add(intervals);
    }

    /// The timer's deadline for the next token, recorded as armed.
    fn arm_for_token(&mut self) -> Nanos {
        // The plant: armed an interval past the token, so the head starts
        // a token late.
        let arm = if cfg!(inf_canary_scan_pace_arm_late) {
            self.token_at.saturating_add(QL_SCAN_TOKEN_INTERVAL)
        } else {
            self.token_at
        };
        self.armed = Some(arm);
        arm
    }

    /// The legs parked now.
    #[cfg(test)]
    fn parked(&self) -> usize {
        self.parked.len
    }

    /// The bytes the parked legs hold, the cell's `scan_parked_bytes` (L5).
    pub(in crate::plane) fn parked_bytes(&self) -> usize {
        self.parked.bytes
    }

    pub(in crate::plane) fn counters(&self) -> PaceCounters {
        self.counters
    }
}

/// The parked legs, oldest first: an array of `QL_SCAN_PARKED_MAX`, so the
/// cap is the type's, and the bytes they hold.
struct Parked<L> {
    slots: [Option<(L, usize)>; QL_SCAN_PARKED_MAX],
    head: usize,
    len: usize,
    bytes: usize,
}

impl<L> Parked<L> {
    fn new() -> Parked<L> {
        Parked { slots: [const { None }; QL_SCAN_PARKED_MAX], head: 0, len: 0, bytes: 0 }
    }

    fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn is_full(&self) -> bool {
        self.len == QL_SCAN_PARKED_MAX
    }

    /// Parks `leg` at the back, or hands it back when the set is full.
    fn push(&mut self, leg: L, bytes: usize) -> Result<(), L> {
        if self.is_full() {
            return Err(leg);
        }
        let at = (self.head + self.len) % QL_SCAN_PARKED_MAX;
        debug_assert!(self.slots[at].is_none(), "a free slot past the back");
        self.slots[at] = Some((leg, bytes));
        self.len += 1;
        self.bytes += bytes;
        Ok(())
    }

    /// The oldest parked leg.
    fn pop(&mut self) -> Option<L> {
        if self.len == 0 {
            return None;
        }
        let (leg, bytes) = self.slots[self.head].take()?;
        self.head = (self.head + 1) % QL_SCAN_PARKED_MAX;
        self.len -= 1;
        self.bytes -= bytes;
        Some(leg)
    }
}

#[cfg(test)]
mod tests {
    use inf_runtime::TIMER_RESOLUTION;

    use super::*;

    const TOKEN: Nanos = QL_SCAN_TOKEN_INTERVAL;

    fn ms(n: u64) -> Nanos {
        Nanos(n * 1_000_000)
    }

    /// Drives `pace` as a cell's loop does: each armed deadline is rounded
    /// up to the timer set's resolution, as the set rounds it, and fires at
    /// the first clock read at or after that, `reads` the instants the loop
    /// reads the clock; every leg that walks is logged with its start.
    fn drive(
        pace: &mut ScanPace<u32>,
        mut armed: Option<Nanos>,
        reads: &[Nanos],
    ) -> Vec<(u32, Nanos)> {
        let due = |at: Nanos| Nanos(at.0.div_ceil(TIMER_RESOLUTION.0) * TIMER_RESOLUTION.0);
        let mut started = Vec::new();
        for &now in reads {
            let Some(deadline) = armed.filter(|&at| due(at) <= now) else { continue };
            assert!(deadline <= now);
            let fired = pace.fire(now);
            if let Some((leg, _token)) = fired.walk {
                started.push((leg, now));
            }
            armed = fired.rearm;
        }
        assert_eq!(armed, None, "the timer disarms once nothing is parked");
        started
    }

    /// Five legs arrive at once: the first walks; the rest park in order,
    /// the head at its token, each fire starting the oldest one token after
    /// the last, and the timer re-armed while a leg is parked: one leg a
    /// token, oldest first, each parked leg started within its depth of
    /// tokens.
    #[test]
    fn a_cell_starts_one_scan_leg_a_token_oldest_first() {
        let mut pace = ScanPace::new();
        let mut arms = Vec::new();
        let mut walked_at_once = Vec::new();
        for leg in 0..5u32 {
            match pace.arrive(ms(0), || (leg, 100)) {
                Arrived::Walk(_) => walked_at_once.push(leg),
                Arrived::Parked { arm } => arms.extend(arm),
                Arrived::Busy => panic!("five legs are under the cap"),
            }
        }
        assert_eq!(walked_at_once, vec![0], "one leg a token");
        assert_eq!(arms, vec![TOKEN], "the head starts at its token");
        assert_eq!((pace.parked(), pace.parked_bytes()), (4, 400));
        let reads: Vec<Nanos> = (0..=40).map(|tick| Nanos(tick * 500_000)).collect();
        let started = drive(&mut pace, arms.first().copied(), &reads);
        let order: Vec<u32> = started.iter().map(|(leg, _)| *leg).collect();
        assert_eq!(order, vec![1, 2, 3, 4], "re-armed while a leg is parked, oldest first");
        let times: Vec<Nanos> = started.iter().map(|(_, at)| *at).collect();
        assert_eq!(times, vec![ms(2), ms(4), ms(6), ms(8)], "one leg a token");
        assert_eq!(pace.parked_bytes(), 0, "a walked leg's bytes leave the gauge");
        assert_eq!(pace.counters().paced_waits, 4);
    }

    /// Five legs arrive off the timer set's grid, at 0.317 ms, and the loop
    /// reads the clock every 0.1 ms, off the grid too, as a busy cell does:
    /// the tokens sit on the grid, 2 ms apart, so each parked leg starts at
    /// the loop's first read at or after its token. A token an interval
    /// past the clock read would fall due at the set's next whole
    /// millisecond, and each start an interval past that late fire: legs
    /// 3 ms apart, at 3, 6, 9 and 12 ms.
    #[test]
    fn parked_legs_start_one_interval_apart_off_the_timers_grid() {
        let mut pace = ScanPace::new();
        let arrived = Nanos(300_017);
        let mut arm = None;
        for leg in 0..5u32 {
            match pace.arrive(arrived, || (leg, 1)) {
                Arrived::Walk(_) => assert_eq!(leg, 0, "one leg a token"),
                Arrived::Parked { arm: first } => arm = arm.or(first),
                Arrived::Busy => panic!("five legs are under the cap"),
            }
        }
        let reads: Vec<Nanos> = (0..200).map(|tick| Nanos(arrived.0 + tick * 100_000)).collect();
        let started = drive(&mut pace, arm, &reads);
        let times: Vec<Nanos> = started.iter().map(|(_, at)| *at).collect();
        let first_read_at = |token: u64| Nanos(ms(token).0 + 17);
        let want: Vec<Nanos> = [2, 4, 6, 8].into_iter().map(first_read_at).collect();
        assert_eq!(times, want, "each parked leg starts at the first read at or after its token");
    }

    /// A leg that arrives at a token while legs are parked parks behind them,
    /// oldest first: the clock jumps past the head's token, the arrival
    /// comes before the fire, and the head still starts first.
    #[test]
    fn an_arrival_at_a_token_parks_behind_the_parked() {
        let mut pace = ScanPace::new();
        assert_eq!(pace.arrive(ms(0), || (0, 1)), Arrived::Walk(PaceToken(())));
        let arm = match pace.arrive(ms(1), || (1, 1)) {
            Arrived::Parked { arm } => arm,
            other => panic!("parked: {other:?}"),
        };
        let jumped = ms(10_000);
        assert_eq!(pace.arrive(jumped, || (2, 1)), Arrived::Parked { arm: None }, "oldest first");
        let started = drive(&mut pace, arm, &[jumped, jumped.saturating_add(TOKEN)]);
        assert_eq!(started, vec![(1, jumped), (2, jumped.saturating_add(TOKEN))]);
    }

    /// The parked set holds `QL_SCAN_PARKED_MAX` legs: past it an arrival is
    /// refused `Busy` and counted; a clock that steps by 10 s
    /// still starts one leg a fire, the bucket holding one token.
    #[test]
    fn the_parked_set_refuses_past_its_cap_and_a_long_step_starts_one() {
        let mut pace = ScanPace::new();
        assert_eq!(pace.arrive(ms(0), || (0, 7)), Arrived::Walk(PaceToken(())));
        let mut arm = None;
        for leg in 1..=QL_SCAN_PARKED_MAX as u32 {
            match pace.arrive(ms(0), || (leg, 7)) {
                Arrived::Parked { arm: first } => arm = arm.or(first),
                other => panic!("parked under the cap: {other:?}"),
            }
        }
        let over = QL_SCAN_PARKED_MAX as u32 + 1;
        let refused = pace.arrive(ms(0), || panic!("a refused leg is never built: {over}"));
        assert_eq!(refused, Arrived::Busy, "the 65th parked leg is refused");
        assert_eq!(pace.counters().parked_refusals, 1);
        assert_eq!(pace.parked_bytes(), 7 * QL_SCAN_PARKED_MAX);
        let fired = pace.fire(ms(10_000));
        assert_eq!(fired.walk, Some((1, PaceToken(()))), "one leg a fire, however long the step");
        assert_eq!(fired.rearm, Some(ms(10_000).saturating_add(TOKEN)));
        assert_eq!(pace.fire(ms(10_001)), Fired { walk: None, rearm: Some(ms(10_002)) });
    }

    /// Drives `pace` as `drive` does, each started leg walked through
    /// [`ScanPace::run`], returning `units(leg)` on an answer, or on an error
    /// when `err`.
    fn drive_run(
        pace: &RefCell<ScanPace<u32>>,
        mut armed: Option<Nanos>,
        reads: &[Nanos],
        (units, err): (&dyn Fn(u32) -> u64, bool),
    ) -> Vec<(u32, Nanos)> {
        let due = |at: Nanos| Nanos(at.0.div_ceil(TIMER_RESOLUTION.0) * TIMER_RESOLUTION.0);
        let mut started = Vec::new();
        for &now in reads {
            let Some(_) = armed.filter(|&at| due(at) <= now) else { continue };
            let fired = pace.borrow_mut().fire(now);
            if let Some((leg, token)) = fired.walk {
                let answer = ScanPace::run(pace, token, |_paced| {
                    (if err { Err(leg) } else { Ok(leg) }, units(leg))
                });
                assert_eq!(
                    answer,
                    if err { Err(leg) } else { Ok(leg) },
                    "run hands the answer back"
                );
                started.push((leg, now));
            }
            armed = fired.rearm;
        }
        started
    }

    /// ADR-0241 Falsifier 8, the debit (A2.1): three legs arrive at once;
    /// the first walks `QL_SCAN_QUOTA` units, no push; the second, started
    /// at its token, walks 2 × quota + 1, so the next token moves two
    /// intervals later; the fire at the old token finds none and re-arms for
    /// the next, and the third starts at it, at 8 ms, not 4. An error debits
    /// as an answer does. Control: the second walks the quota and the third
    /// starts at 4 ms. Planted: `scan_pace_overrun_undebited`, the third
    /// starts at 4 ms; `scan_pace_no_token_fire_no_rearm`, it never starts.
    #[test]
    fn a_leg_past_its_quota_pushes_the_next_token() {
        let quota = u64::from(QL_SCAN_QUOTA.get());
        let reads: Vec<Nanos> = (0..=40).map(|tick| Nanos(tick * 500_000)).collect();
        let legs = |second: u64, err: bool| {
            let pace = RefCell::new(ScanPace::new());
            let mut arm = None;
            for leg in 0..3u32 {
                let arrived = pace.borrow_mut().arrive(ms(0), || (leg, 1));
                match arrived {
                    Arrived::Walk(token) => {
                        let _: Result<u32, u32> = ScanPace::run(&pace, token, |_| (Ok(leg), quota));
                    }
                    Arrived::Parked { arm: first } => arm = arm.or(first),
                    Arrived::Busy => panic!("three legs are under the cap"),
                }
            }
            assert_eq!(
                pace.borrow().counters().pushed_intervals,
                0,
                "a leg at its quota pushes none"
            );
            let units = move |leg: u32| if leg == 1 { second } else { quota };
            let started = drive_run(&pace, arm, &reads, (&units, err));
            let pushed = pace.borrow().counters().pushed_intervals;
            (started, pushed)
        };
        let (control, pushed) = legs(quota, false);
        assert_eq!(
            (control, pushed),
            (vec![(1, ms(2)), (2, ms(4))], 0),
            "the control: one a token"
        );
        for err in [false, true] {
            let (started, pushed) = legs(2 * quota + 1, err);
            let order: Vec<u32> = started.iter().map(|(leg, _)| *leg).collect();
            assert_eq!(
                order,
                vec![1, 2],
                "a fire that finds the token pushed re-arms for the next"
            );
            let times: Vec<Nanos> = started.iter().map(|(_, at)| *at).collect();
            assert_eq!(times, vec![ms(2), ms(8)], "a leg past its quota pushes the next token");
            assert_eq!(pushed, 2, "scan_pace_pushed_intervals counts the push (err {err})");
        }
    }
}
