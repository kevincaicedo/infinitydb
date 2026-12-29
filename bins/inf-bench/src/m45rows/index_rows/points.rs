//! The point rows, on the node of eight cells before a write moves its corpus.
//!
//! **Latency.** An equality on a unique indexed value against `JSON.GET`, both
//! by one driver on one schedule: 10⁴ requests a second over 16 connections,
//! where nothing queues. Closed at that depth the waiting would be read, not
//! the path. `JSON.GET` runs twice a replicate, the row's control. A `$key`
//! point stands beside them: its distance to the equality is the index's leg,
//! and its own to `JSON.GET` the statement's. The same equalities over 64
//! texts are printed: what a compile costs.
//!
//! **Rate.** `$key` points and equalities, each offered a twentieth over its
//! bar, the leg twice a replicate. An offered rate reads the node's: a closed
//! loop at that rate would read the generator's.
//!
//! Planted in every session: equalities on the hottest value, which answer a
//! page where a point answers one document, against the latency bar and the
//! equality's rate; and the same page at the `$key` rate against that row's bar.

use crate::m45rows::ql_talk::{Ask, QueryClass};

use super::query_leg::{
    Judge, Leg, Paired, QueryRead, WIDE, both, expect, generator_of, note_rows, paired,
    until_decided,
};
use super::*;

const LATENCY_RATE: u64 = 10_000;
const LATENCY_CONNECTIONS: usize = 16;
const KEY_RATE: u64 = 525_000;
const EQUALITY_RATE: u64 = 25_200;
/// How far apart a control pair may read, and how far from its bar a reading
/// must stand: a p50, a p99, a rate.
const P50_BUDGET_PERCENT: f64 = 3.0;
const P99_BUDGET_PERCENT: f64 = 5.0;
const RATE_BUDGET_PERCENT: f64 = 2.0;

fn timed(size: &Size, ask: Ask, offered: u64, connections: usize) -> Leg {
    Leg {
        ask,
        offered: Some(offered),
        connections,
        placement: crate::load::split::Placement::Balance,
        timed: true,
        turns: crate::m45rows::ql_load::Turns::Alike,
        writes: None,
        duration: size.leg,
    }
}

fn latency(size: &Size, class: QueryClass) -> Leg {
    timed(size, Ask::Only(class), LATENCY_RATE, LATENCY_CONNECTIONS)
}

/// One replicate of the latency legs.
struct Latencies {
    equality: QueryRead,
    key: QueryRead,
    get: [QueryRead; 2],
    hot: QueryRead,
}

impl Latencies {
    fn legs(&self) -> [&QueryRead; 4] {
        [&self.equality, &self.key, &self.get[0], &self.get[1]]
    }

    /// `class`'s p50 in `leg` over the mean of the replicate's two controls'.
    fn over_get(&self, leg: &QueryRead, class: QueryClass) -> f64 {
        let [first, second] = [0, 1].map(|at: usize| self.get[at].ms(QueryClass::Get, 50.0));
        leg.ms(class, 50.0) / ((first + second) / 2.0)
    }
}

/// The three rows of this module, and the latency row read twice.
#[derive(Clone, Copy)]
struct Judges {
    p50: Judge,
    p99: Judge,
    key_rate: Judge,
    equality_rate: Judge,
}

fn short(legs: &[&QueryRead], size: &Size) -> Option<String> {
    legs.iter().find_map(|leg| leg.short_of_points(size.misses_percent))
}

fn fault(legs: &[&QueryRead], size: &Size) -> Option<String> {
    legs.iter().find_map(|leg| leg.fault(size))
}

/// [`fault`] of a row's own legs, whose equalities must have been coordinated
/// evenly too. A plant past its capacity is uneven by being that.
fn row_fault(legs: &[&QueryRead], size: &Size) -> Option<String> {
    let equalities = || legs.iter().filter(|leg| leg.report.ask.asks_every_cell());
    fault(legs, size).or_else(|| equalities().find_map(|leg| leg.unevenly_coordinated(size)))
}

/// A rate's leg. A `$key` leg is read by its rate alone, and a spin before each
/// of its slots would take more CPUs than the generator has; an equality's p99
/// is read too.
fn rate_leg(size: &Size, class: QueryClass, offered: u64) -> Leg {
    let timed = class == QueryClass::Equality;
    Leg { timed, ..self::timed(size, Ask::Only(class), offered, WIDE) }
}

/// The latency row's two readings: the p50 over `JSON.GET`'s, and the p99.
fn latency_readings(read: &[Latencies], size: &Size) -> [Reading; 2] {
    let legs: Vec<&QueryRead> = read.iter().flat_map(Latencies::legs).collect();
    let ratios = |of: &dyn Fn(&Latencies) -> f64| read.iter().map(of).collect::<Vec<f64>>();
    let mut p50 = ratios(&|r| r.over_get(&r.equality, QueryClass::Equality));
    let mut p99 = ratios(&|r| r.equality.ms(QueryClass::Equality, 99.0));
    let side = |at: usize, of: &dyn Fn(&Latencies, usize) -> f64| {
        median(&mut read.iter().map(|r| of(r, at)).collect::<Vec<f64>>())
    };
    let p50_side = |r: &Latencies, at: usize| r.over_get(&r.get[at], QueryClass::Get);
    let p99_side = |r: &Latencies, at: usize| r.get[at].ms(QueryClass::Get, 99.0);
    let generator = generator_of(legs.iter().copied());
    let reading = |values: &mut Vec<f64>, control, [lifted, lowered]: [Option<String>; 2]| {
        let range = [f64::min, f64::max]
            .map(|pick| values.iter().copied().reduce(pick).unwrap_or(f64::NAN));
        Reading {
            fault: row_fault(&legs, size),
            short: short(&legs, size),
            lifted,
            lowered,
            control: Control::Pair(control),
            value: median(values),
            range,
        }
    };
    [
        // Whatever the generator adds stands on both sides of the ratio.
        reading(&mut p50, [side(0, &p50_side), side(1, &p50_side)], [generator.clone(), None]),
        reading(&mut p99, [side(0, &p99_side), side(1, &p99_side)], [None, generator]),
    ]
}

/// A row over a leg run twice a replicate.
fn twice(read: &[[QueryRead; 2]], size: &Size, of: impl Fn(&QueryRead) -> f64) -> Reading {
    let legs: Vec<&QueryRead> = read.iter().flatten().collect();
    let pairs: Vec<[f64; 2]> = read.iter().map(|[first, second]| [of(first), of(second)]).collect();
    let Paired { value, control, range } = paired(&pairs);
    Reading {
        fault: row_fault(&legs, size),
        short: short(&legs, size),
        lifted: None,
        lowered: generator_of(legs.iter().copied()),
        control,
        value,
        range,
    }
}

fn equality_p99(read: &[[QueryRead; 2]], size: &Size) -> Reading {
    twice(read, size, |leg| leg.ms(QueryClass::Equality, 99.0))
}

/// The point rows, the legs printed beside them, and their plants.
pub(super) fn rows(run: &Run<'_>, node: &mut Node, log: &mut Log) -> Result<Session, String> {
    let size = run.size;
    let judges = Judges {
        p50: Judge::of(run, "ql_point_p50_x", P50_BUDGET_PERCENT)?,
        p99: Judge::of(run, "ql_point_p99_ms", P99_BUDGET_PERCENT)?.of_a_tail(),
        key_rate: Judge::of(run, "ql_point_rate", RATE_BUDGET_PERCENT)?,
        equality_rate: Judge::of(run, "ql_equality_rate", RATE_BUDGET_PERCENT)?,
    };
    let latencies = latencies(node, size, judges, log)?;
    let key = rate(node, size, (QueryClass::Key, KEY_RATE), log, |read| {
        vec![judges.key_rate.row(twice(read, size, |leg| leg.per_s(QueryClass::Key)))]
    })?;
    let equality = rate(node, size, (QueryClass::Equality, EQUALITY_RATE), log, |read| {
        let rate = twice(read, size, |leg| leg.per_s(QueryClass::Equality));
        vec![judges.equality_rate.row(rate), judges.p99.row(equality_p99(read, size))]
    })?;
    let [p50, p99] = latency_readings(&latencies, size);
    let rows = vec![
        judges.p50.row(p50),
        // The lightly loaded legs and those at the rate's bar.
        both(judges.p99, [p99, equality_p99(&equality, size)]),
        judges.key_rate.row(twice(&key, size, |leg| leg.per_s(QueryClass::Key))),
        judges.equality_rate.row(twice(&equality, size, |leg| leg.per_s(QueryClass::Equality))),
    ];
    note_rows(&rows, log);
    let faults = printed(node, size, &latencies, log)?;
    let planted = plants(node, size, judges, log)?;
    Ok(Session { rows, faults, planted })
}

fn latencies(
    node: &mut Node,
    size: &Size,
    judges: Judges,
    log: &mut Log,
) -> Result<Vec<Latencies>, String> {
    let replicate = |at: usize, log: &mut Log| {
        let hot = timed(size, Ask::HotTexts, LATENCY_RATE, LATENCY_CONNECTIONS);
        let get = latency(size, QueryClass::Get);
        let legs =
            [get, latency(size, QueryClass::Equality), latency(size, QueryClass::Key), hot, get];
        let [first, equality, key, hot, second] = node.queries(at, legs, log)?;
        Ok(Latencies { equality, key, get: [first, second], hot })
    };
    until_decided(size.pure_replicates, log, replicate, |read| {
        let [p50, p99] = latency_readings(read, size);
        vec![judges.p50.row(p50), judges.p99.row(p99)]
    })
}

fn rate(
    node: &mut Node,
    size: &Size,
    (class, offered): (QueryClass, u64),
    log: &mut Log,
    judge: impl Fn(&[[QueryRead; 2]]) -> Vec<Row>,
) -> Result<Vec<[QueryRead; 2]>, String> {
    let leg = rate_leg(size, class, offered);
    until_decided(size.pure_replicates, log, |at, log| node.queries(at, [leg, leg], log), judge)
}

/// What is printed and gated by nothing: the closed `$key` leg, whose rate is
/// the generator's as much as the node's, and the hot texts.
fn printed(
    node: &mut Node,
    size: &Size,
    latencies: &[Latencies],
    log: &mut Log,
) -> Result<Vec<String>, String> {
    let of = |class, read: fn(&Latencies) -> &QueryRead| {
        median(&mut latencies.iter().map(|r| r.over_get(read(r), class)).collect::<Vec<f64>>())
    };
    log.note(format!(
        "gated by nothing, p50 over JSON.GET's: $key {:.3}, equality over repeated texts {:.3}",
        of(QueryClass::Key, |r| &r.key),
        of(QueryClass::Equality, |r| &r.hot),
    ));
    let closed = Leg { offered: None, ..timed(size, Ask::Only(QueryClass::Key), 0, WIDE) };
    let [closed] = node.queries(0, [closed], log)?;
    log.note(format!(
        "gated by nothing, $key closed: {:.0}/s, the generator at {:.2} of {} CPUs",
        closed.per_s(QueryClass::Key),
        closed.report.generator_cores,
        generator_cpus()
    ));
    let hot = latencies
        .iter()
        .find_map(|r| r.hot.fault(size).or_else(|| r.hot.short_of_points(size.misses_percent)));
    let faults = hot.into_iter().chain(closed.fault(size));
    Ok(faults.map(|why| format!("a printed leg: {why}")).collect())
}

/// The planted reds, each read by the row's own estimator and verdict. A leg
/// alone stands as both sides of its pair: what is planted is the reading.
fn plants(
    node: &mut Node,
    size: &Size,
    judges: Judges,
    log: &mut Log,
) -> Result<Vec<String>, String> {
    let red = |verdict: &Verdict| *verdict == Verdict::Red;
    let slow = decided(size, |at| crowded(node, size, judges, at, log), |row| &row.verdict)?;
    let crowd = timed(size, Ask::Only(QueryClass::Crowded), EQUALITY_RATE, WIDE);
    let [crowd] = node.queries(0, [crowd], log)?;
    let unpaired = |judge: Judge| judge.unpaired(RATE_BUDGET_PERCENT);
    let crowd = unpaired(judges.equality_rate).row(alone(&crowd, size, QueryClass::Crowded));
    let cost = cost_of_an_equality(node, size, log)?;
    let past = Leg { timed: false, ..timed(size, Ask::Only(QueryClass::Crowded), KEY_RATE, WIDE) };
    let [past] = node.queries(0, [past], log)?;
    let past = unpaired(judges.key_rate).row(alone(&past, size, QueryClass::Crowded));
    let read = [
        ("equality on the hottest value, its p50", &slow),
        ("equality on the hottest value, its rate", &crowd),
        ("a leg past its capacity as the $key rate", &past),
    ];
    let missed = read.into_iter().filter_map(|(what, row)| expect(what, row, red, "RED", log));
    Ok(missed.chain(cost).collect())
}

/// Equalities offered at the `$key` rate, more than the cells answer: the median
/// leg's rate is a cell's cost of one, `C_point` (ADR-0140 A1). It is no plant of
/// the `$key` row: it reads near that row's bar. Returns what was wrong with a leg.
fn cost_of_an_equality(
    node: &mut Node,
    size: &Size,
    log: &mut Log,
) -> Result<Option<String>, String> {
    let leg = Leg { timed: false, ..timed(size, Ask::Only(QueryClass::Equality), KEY_RATE, WIDE) };
    let (mut rates, mut wrong) = (Vec::new(), None);
    for at in 0..size.pure_replicates {
        let [read] = node.queries(at, [leg], log)?;
        wrong = wrong.or_else(|| read.report.tally.first_error.clone());
        rates.push(read.per_s(QueryClass::Equality));
    }
    let per_s = median(&mut rates);
    log.note(format!(
        "gated by nothing, equality past capacity: {per_s:.0}/s, {:.0} us of a cell each",
        node.cells.get() as f64 / per_s * 1e6
    ));
    Ok(wrong.map(|why| format!("a printed leg: {why}")))
}

fn crowded(
    node: &mut Node,
    size: &Size,
    judges: Judges,
    attempt: usize,
    log: &mut Log,
) -> Result<Row, String> {
    let get = latency(size, QueryClass::Get);
    let legs = [get, latency(size, QueryClass::Crowded), get];
    let [first, slow, last] = node.queries(attempt, legs, log)?;
    let controls = [&first, &last].map(|leg| leg.ms(QueryClass::Get, 50.0));
    let mean = (controls[0] + controls[1]) / 2.0;
    let value = slow.ms(QueryClass::Crowded, 50.0) / mean;
    let legs = [&first, &slow, &last];
    Ok(judges.p50.row(Reading {
        fault: fault(&legs, size),
        short: short(&legs, size),
        lifted: generator_of(legs.into_iter()),
        lowered: None,
        control: Control::Pair(controls.map(|control| control / mean)),
        value,
        range: [value, value],
    }))
}

fn alone(leg: &QueryRead, size: &Size, class: QueryClass) -> Reading {
    let value = leg.per_s(class);
    Reading {
        fault: fault(&[leg], size),
        short: short(&[leg], size),
        // A plant's red is the node's or the generator's alike: what it shows
        // is that the bar catches a rate under it.
        lifted: None,
        lowered: None,
        control: Control::Pair([value, value]),
        value,
        range: [value, value],
    }
}

#[cfg(test)]
mod tests {
    use super::super::query_leg::tests::leg;
    use super::*;

    fn point(class: QueryClass, per_s: u64, ms: f64) -> QueryRead {
        leg(Ask::Only(class), class, per_s, ms)
    }

    fn latencies(equality_ms: f64, gets_ms: [f64; 2]) -> Latencies {
        Latencies {
            equality: point(QueryClass::Equality, 8_000, equality_ms),
            key: point(QueryClass::Key, 8_000, 0.1),
            get: gets_ms.map(|ms| point(QueryClass::Get, 8_000, ms)),
            hot: leg(Ask::HotTexts, QueryClass::Equality, 8_000, equality_ms),
        }
    }

    fn judge(reading: &Reading, side: Side, threshold: f64, budget: f64) -> Verdict {
        verdict(reading, Bar { side, threshold }, budget)
    }

    /// The histogram's bucket is 0.4 % wide.
    fn near(read: f64, value: f64) -> bool {
        (read / value - 1.0).abs() < 0.005
    }

    /// The ratio is each replicate's own, over the mean of its two controls:
    /// a box that slowed under one replicate moves both sides.
    #[test]
    fn an_equalitys_p50_is_read_over_its_own_replicates_control() {
        let read = [
            latencies(0.20, [0.10, 0.10]),
            latencies(0.60, [0.20, 0.40]),
            latencies(0.30, [0.10, 0.10]),
        ];
        let [p50, p99] = latency_readings(&read, &PASS);
        assert!(near(p50.value, 2.0), "{}", p50.value);
        assert!(near(p99.value, 0.30), "{}", p99.value);
        let Control::Pair(sides) = p50.control else { panic!("a pair") };
        assert_eq!(sides, [1.0, 1.0]);
    }

    /// The plant's red: what answers a page at the point's place is over both
    /// bars, and a pair that drifted voids it.
    #[test]
    fn a_page_in_a_points_place_reads_red() {
        let slow = [latencies(2.0, [0.10, 0.10])];
        let [p50, p99] = latency_readings(&slow, &PASS);
        assert_eq!(judge(&p50, Side::AtMost, 2.5, P50_BUDGET_PERCENT), Verdict::Red);
        assert_eq!(judge(&p99, Side::AtMost, 1.0, P99_BUDGET_PERCENT), Verdict::Red);
        let drifted = [latencies(0.2, [0.10, 0.12])];
        let [p50, _] = latency_readings(&drifted, &PASS);
        let voided = judge(&p50, Side::AtMost, 2.5, P50_BUDGET_PERCENT);
        assert!(matches!(voided, Verdict::Void(_)), "{voided}");
    }

    #[test]
    fn a_rate_under_its_bar_reads_red_and_a_bound_generator_voids_it() {
        let rate = |per_s| [per_s, per_s].map(|per_s| point(QueryClass::Key, per_s, 0.1));
        let read = |pair: &[QueryRead; 2]| {
            twice(std::slice::from_ref(pair), &PASS, |leg| leg.per_s(QueryClass::Key))
        };
        let at = |reading: &Reading| judge(reading, Side::AtLeast, 500_000.0, RATE_BUDGET_PERCENT);
        assert_eq!(at(&read(&rate(96_000))), Verdict::Red);
        assert_eq!(at(&read(&rate(524_800))), Verdict::Pass);
        let mut bound = rate(96_000);
        bound[1].report.generator_cores = generator_cpus() as f64;
        let voided = at(&read(&bound));
        assert!(matches!(voided, Verdict::Void(_)), "{voided}");
    }

    /// A slot met by a sleep is some 55 microseconds late, on both sides of the
    /// p50 ratio: it would read nearer to one than the node is.
    #[test]
    fn a_leg_whose_latency_is_read_meets_its_slots_by_a_spin() {
        for class in [QueryClass::Equality, QueryClass::Key, QueryClass::Get] {
            assert!(latency(&PASS, class).timed);
        }
        assert!(rate_leg(&PASS, QueryClass::Equality, EQUALITY_RATE).timed);
        assert!(!rate_leg(&PASS, QueryClass::Key, KEY_RATE).timed);
    }

    /// A generator over its bar: what it adds stands on both sides of the ratio
    /// and in the p99 alone, so one's red is the node's and the other's may not
    /// be.
    #[test]
    fn a_bound_generator_voids_a_latency_and_not_a_ratios_red() {
        let mut slow = latencies(2.0, [0.10, 0.10]);
        slow.key.report.generator_cores = generator_cpus() as f64;
        let [p50, p99] = latency_readings(&[slow], &PASS);
        assert_eq!(judge(&p50, Side::AtMost, 2.5, P50_BUDGET_PERCENT), Verdict::Red);
        assert!(matches!(judge(&p99, Side::AtMost, 1.0, P99_BUDGET_PERCENT), Verdict::Void(_)));
    }

    /// The equalities of a row are coordinated evenly and by every cell; a
    /// `$key` point is its owner's alone.
    #[test]
    fn a_rows_equalities_ask_every_cell_evenly() {
        let read = |class, change: fn(&mut QueryRead)| {
            let mut pair = [8_000, 8_000].map(|per_s| point(class, per_s, 0.1));
            change(&mut pair[1]);
            let reading = twice(&[pair], &PASS, |leg| leg.per_s(class));
            judge(&reading, Side::AtLeast, 7_000.0, RATE_BUDGET_PERCENT)
        };
        let skew = |leg: &mut QueryRead| {
            let fifth = leg.cells[0].statements / 5;
            leg.cells[0].statements += fifth;
            leg.cells[1].statements -= fifth;
        };
        assert!(matches!(read(QueryClass::Equality, skew), Verdict::Invalid(_)));
        assert_eq!(read(QueryClass::Key, skew), Verdict::Pass);
        let absent = |leg: &mut QueryRead| leg.cells[6].legs = leg.cells[6].legs / 100 * 89;
        assert!(matches!(read(QueryClass::Equality, absent), Verdict::Vacuous(_)));
        assert_eq!(read(QueryClass::Key, |_| ()), Verdict::Pass);
        let none = |leg: &mut QueryRead| leg.cells.iter_mut().for_each(|cell| cell.legs = 0);
        assert!(matches!(read(QueryClass::Key, none), Verdict::Vacuous(_)));
    }

    /// The p99 gate has two readings: the worse decides, a red one whatever
    /// voids the other, and a pass needs both to stand.
    #[test]
    fn the_worse_of_two_p99s_decides_and_a_pass_needs_both() {
        let bar = Bar { side: Side::AtMost, threshold: 1.0 };
        let row = |readings: [Reading; 2]| {
            both(Judge::at("ql_point_p99_ms", bar, P99_BUDGET_PERCENT).of_a_tail(), readings)
        };
        let of = |ms: [f64; 2]| {
            equality_p99(&[ms.map(|ms| point(QueryClass::Equality, 8_000, ms))], &PASS)
        };
        for (first, second) in [([0.4; 2], [0.9; 2]), ([0.9; 2], [0.4; 2])] {
            let Row { reading, verdict, .. } = row([of(first), of(second)]);
            assert!(near(reading.value, 0.9) && verdict == Verdict::Pass, "{verdict}");
        }
        let (moved, slow) = ([0.6, 0.9], [2.0; 2]);
        assert!(matches!(row([of(moved), of([0.9; 2])]).verdict, Verdict::Void(_)));
        assert!(matches!(row([of([0.9; 2]), of([3.0, 5.0])]).verdict, Verdict::Void(_)));
        assert_eq!(row([of(slow), of([3.0, 5.0])]).verdict, Verdict::Red);
        assert_eq!(row([of(moved), of(slow)]).verdict, Verdict::Red);
        assert_eq!(row([of([0.9; 2]), of([0.99; 2])]).verdict, Verdict::Unresolved);
        let broken = Reading { fault: Some("an error".into()), ..of([0.4; 2]) };
        assert_eq!(row([of(slow), broken]).verdict, Verdict::Invalid("an error".into()));
        let short = Reading { short: Some("no leg".into()), ..of([0.4; 2]) };
        assert_eq!(row([short, of(slow)]).verdict, Verdict::Vacuous("no leg".into()));
        // A pair of small tails decides however far it reads apart, but not
        // where its generator was the limit.
        let small = || of([0.035, 0.046]);
        assert_eq!(row([small(), of([0.04; 2])]).verdict, Verdict::Pass);
        let bound = Reading { lowered: Some("its generator".into()), ..small() };
        assert!(matches!(row([bound, of([0.04; 2])]).verdict, Verdict::Void(_)));
        let plain = Judge::at("ql_point_p99_ms", bar, P99_BUDGET_PERCENT);
        assert!(matches!(plain.row(small()).verdict, Verdict::Void(_)));
        // The distance is the pair's own, whatever the reading beside it: a
        // small one passes by no wobble of a leg that is slower than it.
        for (value, pair) in [(0.30, [0.50, 0.90]), (0.04, [0.40, 1.60])] {
            let beside = Reading { value, control: Control::Pair(pair), ..small() };
            assert!(matches!(row([beside, of([0.04; 2])]).verdict, Verdict::Void(_)));
        }
        // A leg with no sample has no p99, and the other's is not the row's.
        let unread = Reading { value: 0.0, ..of([0.4; 2]) };
        assert!(matches!(row([unread, of([0.9; 2])]).verdict, Verdict::Invalid(_)));
    }
}
