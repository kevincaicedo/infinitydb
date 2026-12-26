//! The seeded claims (ADR-0262 D1 to D3): each a row of `CLAIMS`, read over
//! the runner's 97 runs (`claim::seeded_order`) by the tip's `index_admit`
//! plain link, whichever bench printed them. A run is the runner's two heads
//! (`link`'s facts, the pass and the tax) over the binary's output, whose
//! `# <bench> leg=… no_turbo=…` head names the leg it was built as.
//!
//! Every claim reads each run's gate, each run's liveness, each leg's
//! placement, then by one estimator, the Hodges–Lehmann shift of 16 links
//! against 16: the control (each leg's second pass less its first), a planted
//! leg that must see, the offset of two builds of equal work, and each judged
//! figure. `VOID` names what voided it (`void_by=`), for the runner's reread.

use super::claim::{self, Budget, Line, PASSES, Plant, SeededRun, TimedJudged, TimedRow, Void};

/// δ, the time's line where a claim reads it: a share of the base's median.
const TIME_OVER: f64 = 0.02;
/// The sized plant's steps, read in `sizing` order; `off` builds the plant
/// and runs none. The chain's step is a dependent multiply (INF ≈ 1 ns at a
/// fixed clock), so the steps span a pair of ≈ 600 ns to a side row's
/// bracket of a few µs at 2.5 δ.
pub const SIZING_STEPS: [&str; 9] = ["off", "0", "8", "16", "32", "64", "128", "256", "512"];

/// The widest offset of two builds that do equal work on file, by row
/// (ADR-0262 D3.4): the pair of the one-entry write and D15's Δ, then the cap
/// row's apply. A wider one read on any claim raises it here.
const OFFSET_PAIR_NS: f64 = 12.0;
const OFFSET_CAP_NS: f64 = 43_000.0;
/// S04's budget on the one-entry write's pair, in ns.
const S04_NS: f64 = 600.0;

/// How a claim's planted leg is planted: a sized tax, given to half its runs,
/// or the change undone, whose size is the saving's own.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Planted {
    Sized,
    Undone,
}

/// One judged figure of a claim: `field` of `row`, its line and the planted
/// leg's clause on it.
#[derive(Clone, Copy)]
pub struct Judge {
    pub row: &'static str,
    pub field: &'static str,
    pub line: Line,
    pub plant: Option<Planted>,
    /// Read with the claim's other family rows as one family: its bounds are
    /// at `claim::family_lower_rank` of the family's size, else at
    /// `claim::SHIFT_LOWER_RANK`.
    pub family: bool,
}

/// A clause read on each run of `legs`: `row`'s `field` reads `value`, or
/// equals the same row's field `value` names (`same_as`).
#[derive(Clone, Copy)]
pub struct Clause {
    pub row: &'static str,
    pub field: &'static str,
    pub value: &'static str,
    pub same_as: bool,
    pub legs: &'static [&'static str],
}

/// A seeded claim: its bench's head tag, its judged figures, its runs'
/// liveness (`VACUOUS`; a judged row read `VACUOUS` on any run is too), the
/// planted leg's tally (`VOID`), the clauses whose failure is the claim's
/// word (`needs`), and the fields every run shares.
pub struct SeededClaim {
    pub name: &'static str,
    pub bench: &'static str,
    pub judges: &'static [Judge],
    pub live: &'static [Clause],
    pub needs: &'static [(Clause, &'static str)],
    pub same: &'static [(&'static str, &'static str)],
    /// A budget on a figure of the candidate's own.
    pub budget: Option<(&'static str, &'static str, Budget)>,
    /// Rows whose candidate winning voids the claim (negative controls).
    pub control: &'static [&'static str],
}

const ALL: &[&str] = &["base", "candidate", "plant"];
const CANDIDATE: &[&str] = &["candidate"];
const PLANTED: &[&str] = &["candidate", "plant"];

const fn reads(row: &'static str, field: &'static str, value: &'static str) -> Clause {
    Clause { row, field, value, same_as: false, legs: ALL }
}

const fn on(clause: Clause, legs: &'static [&'static str]) -> Clause {
    Clause { legs, ..clause }
}

const fn equals(row: &'static str, field: &'static str, other: &'static str) -> Clause {
    Clause { row, field, value: other, same_as: true, legs: ALL }
}

const fn judge(row: &'static str, field: &'static str, line: Line) -> Judge {
    Judge { row, field, line, plant: Some(Planted::Sized), family: false }
}

/// A side row: read with the others as one family, so the claim's chance of
/// a move under no effect stays within 5 % however many rows it holds.
const fn side(row: &'static str) -> Judge {
    Judge { family: true, ..judge(row, "bracket_ns", Line::Size) }
}

const COMMON_SAME: &[(&str, &str)] = &[
    ("admit_common", "rounds"),
    ("admit_common", "ops"),
    ("admit_common", "fill"),
    ("run_end", "cpus"),
];
const CAP_SAME: &[(&str, &str)] = &[
    ("admit_cap_fixed8", "entries"),
    ("admit_cap_fixed8", "brackets"),
    ("admit_cap_varkey", "key_bytes"),
    ("run_end", "cpus"),
];
/// The side rows, each size on both schemes: one size says where tier 2
/// begins on both.
const SIDE_ROWS: [&str; 14] = [
    "side_1_fixed8",
    "side_2_fixed8",
    "side_3_fixed8",
    "side_4_fixed8",
    "side_5_fixed8",
    "side_6_fixed8",
    "side_8_fixed8",
    "side_1_varkey",
    "side_2_varkey",
    "side_3_varkey",
    "side_4_varkey",
    "side_5_varkey",
    "side_6_varkey",
    "side_8_varkey",
];
/// Row 1 on each scheme, the negative control: tier 2 saves no churn there.
const SIDE_CONTROLS: &[&str] = &[SIDE_ROWS[0], SIDE_ROWS[7]];
const SIDE_JUDGES: [Judge; 14] = {
    let mut judges = [side(SIDE_ROWS[0]); 14];
    let mut at = 1;
    while at < judges.len() {
        judges[at] = side(SIDE_ROWS[at]);
        at += 1;
    }
    judges
};
const SIDE_LIVE: [Clause; 14] = {
    let mut live = [on(reads(SIDE_ROWS[0], "verdict", "LIVE"), PLANTED); 14];
    let mut at = 1;
    while at < live.len() {
        live[at] = on(reads(SIDE_ROWS[at], "verdict", "LIVE"), PLANTED);
        at += 1;
    }
    live
};
/// Every side row's fill and brackets, and the run's CPUs.
const SIDE_SAME: [(&str, &str); 29] = {
    let mut same = [("run_end", "cpus"); 29];
    let mut at = 0;
    while at < SIDE_ROWS.len() {
        same[2 * at] = (SIDE_ROWS[at], "fill");
        same[2 * at + 1] = (SIDE_ROWS[at], "brackets");
        at += 1;
    }
    same
};

/// A one-entry write's runs are live: every timed bracket of a leg whose tree
/// has the skip skipped, and the chunk ratios and the short draws read 0.
const PAIR_LIVE: &[Clause] = &[
    on(reads("admit_common", "live", "true"), PLANTED),
    on(equals("admit_common", "skipped", "timed"), PLANTED),
];
const PAIR_LIVE_ALL: &[Clause] =
    &[reads("admit_common", "live", "true"), equals("admit_common", "skipped", "timed")];
const PAIR_NEEDS: &[(Clause, &str)] = &[
    (on(reads("admit_common", "ratio_10m", "0.0000"), CANDIDATE), "REJECTED"),
    (on(reads("admit_common", "ratio_1", "0.0000"), CANDIDATE), "REJECTED"),
    (on(reads("admit_common", "short", "0"), CANDIDATE), "REJECTED"),
];
/// The one-entry write's pair, a change's saving on it or its guard.
const PAIR_SAVES: Judge =
    judge("admit_common", "pair_ns", Line::Saving { offset_on_file: OFFSET_PAIR_NS });
const PAIR_HOLDS: Judge = judge("admit_common", "pair_ns", Line::Guard);

/// The claims, one home. The budgets on the merged tree (ADR-0262 D2): `f17`,
/// the one-entry write's pair with S04's 600 ns, and `f5`, D15's Δ. A change
/// against its own base (D1): `pair_saves` where it says it saves on the
/// one-entry write, `pair_holds` where that write is its guard. Then the
/// falsifiers ADR-0262's map carries: F17a (the skip), F17b (the single sort,
/// cut by D5), F20 (the `RENAME`) and falsifier 18's side rows (`side`).
pub const CLAIMS: [SeededClaim; 8] = [
    SeededClaim {
        name: "f17",
        bench: "index_admit",
        judges: &[judge("admit_common", "pair_ns", Line::Ceiling(94.1))],
        live: PAIR_LIVE,
        needs: &[(on(reads("admit_common", "ratio_over", "false"), CANDIDATE), "LOST")],
        same: COMMON_SAME,
        budget: Some(("admit_common", "pair_ns", Budget::Held(S04_NS))),
        control: &[],
    },
    SeededClaim {
        name: "f5",
        bench: "index_maint_d15",
        judges: &[judge("d15", "delta_ns", Line::Ceiling(40.0))],
        live: &[on(reads("d15_liveness", "verdict", "LIVE"), PLANTED)],
        needs: &[],
        same: &[("d15", "ops"), ("run_end", "cpus")],
        budget: None,
        control: &[],
    },
    SeededClaim {
        name: "pair_saves",
        bench: "index_admit",
        judges: &[PAIR_SAVES],
        live: PAIR_LIVE_ALL,
        needs: PAIR_NEEDS,
        same: COMMON_SAME,
        budget: Some(("admit_common", "pair_ns", Budget::Crossed(S04_NS))),
        control: &[],
    },
    SeededClaim {
        name: "pair_holds",
        bench: "index_admit",
        judges: &[PAIR_HOLDS],
        live: PAIR_LIVE_ALL,
        needs: PAIR_NEEDS,
        same: COMMON_SAME,
        budget: Some(("admit_common", "pair_ns", Budget::Crossed(S04_NS))),
        control: &[],
    },
    SeededClaim {
        name: "f17a",
        bench: "index_admit",
        judges: &[PAIR_SAVES],
        live: PAIR_LIVE,
        needs: PAIR_NEEDS,
        same: COMMON_SAME,
        budget: None,
        control: &[],
    },
    SeededClaim {
        name: "f17b",
        bench: "index_admit",
        judges: &[
            Judge {
                plant: Some(Planted::Undone),
                ..judge(
                    "admit_cap_fixed8",
                    "apply_ns",
                    Line::Saving { offset_on_file: OFFSET_CAP_NS },
                )
            },
            Judge {
                plant: Some(Planted::Undone),
                ..judge("admit_cap_varkey", "apply_ns", Line::Guard)
            },
            Judge { plant: None, ..judge("admit_cap_fixed8", "bracket_ns", Line::Guard) },
            Judge { plant: None, ..judge("admit_cap_varkey", "bracket_ns", Line::Guard) },
        ],
        live: &[
            on(reads("admit_cap_fixed8", "verdict", "LIVE"), PLANTED),
            on(reads("admit_cap_varkey", "verdict", "LIVE"), PLANTED),
            on(equals("admit_cap_fixed8", "sorts_skipped", "brackets"), PLANTED),
            on(equals("admit_cap_varkey", "sorts_skipped", "brackets"), PLANTED),
        ],
        needs: &[],
        same: CAP_SAME,
        budget: None,
        control: &[],
    },
    SeededClaim {
        name: "f20",
        bench: "index_maint",
        judges: &[judge("rename_4idx_1k", "ns_per_op", Line::Delta)],
        live: &[
            reads("rename_4idx_1k", "prune_counted", "0"),
            reads("rename_4idx_1k_build", "prune_counted", "0"),
            on(reads("rename_count_live", "verdict", "LIVE"), PLANTED),
        ],
        needs: &[],
        same: &[("rename_4idx_1k", "ops"), ("run_end", "cpus")],
        budget: None,
        control: &[],
    },
    SeededClaim {
        name: "side",
        bench: "index_admit",
        judges: &SIDE_JUDGES,
        live: &SIDE_LIVE,
        needs: &[],
        same: &SIDE_SAME,
        budget: None,
        control: SIDE_CONTROLS,
    },
];

fn claim_named(name: &str) -> &'static SeededClaim {
    let found = CLAIMS.iter().find(|claim| claim.name == name);
    found.unwrap_or_else(|| claim::refused(&format!("no seeded claim {name}")))
}

/// Why a clause fails on a run, if it does.
fn clause_fails(clause: &Clause, run: &SeededRun) -> Option<String> {
    if !clause.legs.contains(&run.leg.as_str()) {
        return None;
    }
    let read = run.run.get(clause.row, clause.field);
    let want = if clause.same_as {
        run.run.get(clause.row, clause.value).map(str::to_string)
    } else {
        Ok(clause.value.to_string())
    };
    match (read, want) {
        (Ok(read), Ok(want)) if read == want => None,
        (read, want) => Some(format!(
            "{} seed {}: row={} {}={:?}, wants {:?}",
            run.leg, run.seed, clause.row, clause.field, read, want
        )),
    }
}

/// Every run of the claim, the full count's, with the claim's fields equal
/// to the first run's: else refused.
fn same(claim: &SeededClaim, runs: &[SeededRun]) {
    for (row, key) in claim.same {
        let want = runs[0].run.get(row, key).unwrap_or_else(|why| claim::refused(&why));
        if let Some(run) = runs.iter().find(|run| run.run.get(row, key) != Ok(want)) {
            claim::refused(&format!(
                "{} seed {}: row={row} {key} is not the first run's {want}",
                run.leg, run.seed
            ));
        }
    }
}

/// A judged row's own `VOID` on any run (its bench's own A/A): the claim is
/// `VOID` too, since a run its bench calls noisy is no run to judge.
fn self_void(claim: &SeededClaim, runs: &[SeededRun]) -> Option<String> {
    claim.judges.iter().find_map(|judge| {
        let void = runs.iter().find(|run| run.run.get(judge.row, "verdict") == Ok("VOID"));
        void.map(|run| format!("{} seed {}: row={} reads VOID", run.leg, run.seed, judge.row))
    })
}

/// The runs' liveness and every leg's placement, or why not.
fn live(claim: &SeededClaim, runs: &[SeededRun]) -> Result<(), String> {
    for judge in claim.judges {
        let vacuous = runs.iter().find(|run| run.run.get(judge.row, "verdict") == Ok("VACUOUS"));
        if let Some(run) = vacuous {
            return Err(format!("{} seed {}: row={} is VACUOUS", run.leg, run.seed, judge.row));
        }
    }
    for clause in claim.live {
        if let Some(why) = runs.iter().find_map(|run| clause_fails(clause, run)) {
            return Err(why);
        }
    }
    claim::LEGS.iter().try_for_each(|leg| claim::leg_placement(runs, leg))
}

/// The planted leg's tally on each planted judged row: a run given the plant
/// ran it once a write it taxes (`plant_tally` = `plant_want`), a sized
/// plant's run without its tax ran none, else the claim is `VOID`.
fn plant_ran(claim: &SeededClaim, runs: &[SeededRun]) -> Result<(), String> {
    for judge in claim.judges.iter().filter(|judge| judge.plant.is_some()) {
        let ran = on(equals(judge.row, "plant_tally", "plant_want"), &["plant"]);
        let idle = on(reads(judge.row, "plant_tally", "0"), &["plant"]);
        let fails =
            |run: &SeededRun| clause_fails(if run.tax == Some(false) { &idle } else { &ran }, run);
        if let Some(why) = runs.iter().find_map(fails) {
            return Err(format!("the plant's tally: {why}"));
        }
    }
    Ok(())
}

/// A judge's figures of `leg` by seed, in `pass`.
fn figures(judge: &Judge, runs: &[SeededRun], leg: &str, pass: usize) -> Vec<f64> {
    let on = claim::on_pass(runs, leg, pass);
    let figure = |run: &&SeededRun| run.run.figure(judge.row, judge.field);
    on.iter().map(figure).collect::<Result<_, _>>().unwrap_or_else(|why| claim::refused(&why))
}

fn judged(judge: &Judge, claim: &SeededClaim, runs: &[SeededRun]) -> TimedJudged {
    let passes = |leg: &str| -> [Vec<f64>; PASSES] {
        core::array::from_fn(|at| figures(judge, runs, leg, at + 1))
    };
    let (base, candidate, plant) = (passes("base"), passes("candidate"), passes("plant"));
    let read = |leg: &'_ [Vec<f64>; PASSES], on: bool| -> Vec<f64> {
        let pass = |seed: usize| if claim::taxed(seed, 1) == on { 0 } else { 1 };
        (1..=claim::SEEDS).map(|seed| leg[pass(seed)][seed - 1]).collect()
    };
    let (on, off) = (read(&plant, true), read(&plant, false));
    let family = claim.judges.iter().filter(|judge| judge.family).count();
    claim::judge_timed(&TimedRow {
        base: base.each_ref().map(Vec::as_slice),
        candidate: candidate.each_ref().map(Vec::as_slice),
        plant: judge.plant.map(|kind| match kind {
            Planted::Sized => Plant::Sized { on: &on, off: &off },
            Planted::Undone => Plant::Undone(plant.each_ref().map(Vec::as_slice)),
        }),
        time_over: TIME_OVER,
        line: judge.line,
        lower_rank: if judge.family {
            claim::family_lower_rank(family)
        } else {
            claim::SHIFT_LOWER_RANK
        },
        control_rank: claim::control_rank(claim.judges.len()),
    })
}

/// Whether the claim's plant is a tax given to half its runs.
fn sized(claim: &SeededClaim) -> bool {
    claim.judges.iter().any(|judge| judge.plant == Some(Planted::Sized))
}

/// `order claim <claim>`: a run a line, its leg, seed, pass and tax.
pub fn print_order(name: &str) {
    for place in claim::seeded_order(sized(claim_named(name))) {
        println!("{}", place.words());
    }
}

/// `seeded <claim> <run>…`: the claim's verdict, a line a judged figure and
/// one for the claim.
pub fn verdict(name: &str, paths: &[String]) {
    let claim = claim_named(name);
    let mut runs: Vec<SeededRun> =
        paths.iter().map(|path| claim::seeded_run(path, claim.bench)).collect();
    claim::placed(&mut runs, &claim::seeded_order(sized(claim)))
        .unwrap_or_else(|why| claim::refused(&why));
    let rows: Vec<&str> = claim.judges.iter().map(|judge| judge.row).collect();
    let gated: Result<Vec<bool>, String> =
        runs.iter().map(|run| claim::gate(&run.run, &rows)).collect();
    let turbo_off = gated.unwrap_or_else(|why| claim::refused(&why)).iter().all(|off| *off);
    same(claim, &runs);
    let rows: Vec<TimedJudged> =
        claim.judges.iter().map(|judge| judged(judge, claim, &runs)).collect();
    let live = live(claim, &runs);
    let mut voids = claim::timed_voids(&rows, turbo_off);
    voids.extend(plant_ran(claim, &runs).err().map(|why| (Void::Plant, why)));
    voids.extend(self_void(claim, &runs).map(|why| (Void::Control, why)));
    let wins = |at: usize| claim.control.contains(&claim.judges[at].row);
    if (0..rows.len()).any(|at| wins(at) && rows[at].word == "MERGED") {
        voids.push((Void::Negative, "the negative control's candidate wins".to_string()));
    }
    let words = claim::timed_words(&rows, &voids, &live);
    for (judge, (row, word)) in claim.judges.iter().zip(rows.iter().zip(&words)) {
        print_judged(claim.name, judge, row, word);
    }
    for (void, reason) in &voids {
        println!("# {} void by its {}: {reason}", claim.name, void.word());
    }
    if let Err(why) = &live {
        println!("# {} {why}", claim.name);
    }
    print_claim(claim, &runs, &words, &voids);
    print_size(claim, &runs, &words);
}

/// The size where tier 2 begins, by `claim::size_by_rule` over the family
/// rows' words, each row's size its `ins`: printed where the claim has a
/// control and reads neither `VOID` nor `VACUOUS`, on a leg that has a size.
fn print_size(claim: &SeededClaim, runs: &[SeededRun], words: &[&str]) {
    let void = words.iter().any(|word| ["VOID", "VACUOUS"].contains(word));
    let Some(now) = super::leg::counted_min().filter(|_| !claim.control.is_empty() && !void) else {
        return;
    };
    let rows: Vec<(u32, &str)> = claim
        .judges
        .iter()
        .zip(words)
        .filter(|(judge, _)| judge.family)
        .map(|(judge, word)| {
            let ins = runs[0].run.get(judge.row, "ins").unwrap_or_else(|why| claim::refused(&why));
            let size = ins.parse().unwrap_or_else(|_| claim::refused(&format!("ins={ins}")));
            (size, *word)
        })
        .collect();
    let size = claim::size_by_rule(&rows, now);
    println!("row={}_size size={} moved={}", claim.name, size.word(), size.moved());
    if size.moved() {
        println!("# {} the size moves: the claim is run once more before it stands", claim.name);
    }
}

fn print_judged(name: &str, judge: &Judge, row: &TimedJudged, word: &str) {
    let interval = |shift: Option<&claim::Shift>| {
        shift.map_or("-".to_string(), |at| {
            format!("{:.3},{:.3},{:.3}", at.estimate, at.lower, at.upper)
        })
    };
    let [base, candidate] = &row.controls;
    println!(
        "row={name}_{}_{} line={} shift_ns={:.3} lower_ns={:.3} upper_ns={:.3} delta_ns={:.3} \
         margin_ns={:.3} offset_ns={} control_base_ns={} control_candidate_ns={} spread_ns={:.3} \
         plant_ns={} plant_sees={} verdict={word}",
        judge.row,
        judge.field,
        line_name(judge.line),
        row.shift.estimate,
        row.shift.lower,
        row.shift.upper,
        row.delta_ns,
        row.margin_ns,
        interval(row.offset.as_ref()),
        interval(Some(&base.shift)),
        interval(Some(&candidate.shift)),
        base.spread_ns.max(candidate.spread_ns),
        interval(row.plant.as_ref()),
        row.plant_sees,
    );
}

/// A line's name in one word, a ceiling with its ns.
fn line_name(line: Line) -> String {
    match line {
        Line::Saving { .. } => "saving".to_string(),
        Line::Guard => "guard".to_string(),
        Line::Ceiling(ns) => format!("ceiling:{ns}"),
        Line::Delta => "delta".to_string(),
        Line::Size => "size".to_string(),
    }
}

/// The claim's own word: `VOID` or `VACUOUS` where its rows read so, then a
/// failed need's, then `claim::claim_word` over its rows' and its budget's.
/// `void_by=` is the first thing that voided it.
fn print_claim(
    claim: &SeededClaim,
    runs: &[SeededRun],
    words: &[&'static str],
    voids: &[(Void, String)],
) {
    let mut words = words.to_vec();
    let mut budget = String::new();
    if let Some((row, field, line)) = claim.budget {
        let by_link = |leg: &str| {
            let judge = judge(row, field, Line::Guard);
            let passes: [Vec<f64>; PASSES] =
                core::array::from_fn(|at| figures(&judge, runs, leg, at + 1));
            claim::mean_of(passes.each_ref().map(Vec::as_slice))
        };
        let (base, candidate) = (by_link("base"), by_link("candidate"));
        let (Budget::Held(ns) | Budget::Crossed(ns)) = line;
        let word = claim::budget_word(line, &base, &candidate);
        budget = format!(
            " budget_ns={ns} base_median_ns={:.3} candidate_median_ns={:.3} link_5_ns={:.3} \
             link_12_ns={:.3} budget={word}",
            claim::median_of(&base),
            claim::median_of(&candidate),
            claim::link_at(&candidate, claim::MEDIAN_LOWER_LINK),
            claim::link_at(&candidate, claim::MEDIAN_UPPER_LINK),
        );
        words.push(word);
    }
    for (clause, word) in claim.needs {
        if let Some(why) = runs.iter().find_map(|run| clause_fails(clause, run)) {
            println!("# {} {word}: {why}", claim.name);
            words.push(word);
        }
    }
    let by = voids.iter().map(|(void, _)| *void).min().map_or("-", Void::word);
    println!("row={}_claim{budget} void_by={by} verdict={}", claim.name, claim::claim_word(&words));
}

/// `sizing <claim> <run>…`: each step's runs of the plant built to read its
/// steps (`# sizing steps=N` heads), three each in `sizing_order_of`; the
/// least step whose shift over `off` reaches the sizing factor's δ on every
/// sized row of the claim, δ that row's `off` median's share.
pub fn sizing(name: &str, paths: &[String]) {
    let claim = claim_named(name);
    let sized: Vec<&Judge> =
        claim.judges.iter().filter(|j| j.plant == Some(Planted::Sized)).collect();
    if sized.is_empty() {
        claim::refused(&format!("{name}: no sized plant to size"));
    }
    let mut order = Vec::new();
    let mut by_step: std::collections::BTreeMap<String, Vec<Vec<f64>>> = Default::default();
    let mut turbo_off = true;
    for path in paths {
        let text = std::fs::read_to_string(path)
            .unwrap_or_else(|e| claim::refused(&format!("{path}: {e}")));
        let read = |tag| claim::head(&text, tag, path).unwrap_or_else(|why| claim::refused(&why));
        let (head, bench) = (read("sizing"), read(claim.bench));
        let field = |fields: &[(&str, &str)], key| {
            claim::head_field(fields, key).unwrap_or_else(|why| claim::refused(&why)).to_string()
        };
        let (step, leg) = (field(&head, "steps"), field(&bench, "leg"));
        if leg != "plant" {
            claim::refused(&format!("{path}: a sizing run is the plant's, its binary reads {leg}"));
        }
        let run = claim::Run::parse(path, &text);
        let rows: Vec<&str> = sized.iter().map(|judge| judge.row).collect();
        turbo_off &= claim::gate(&run, &rows).unwrap_or_else(|why| claim::refused(&why));
        let figures = sized.iter().map(|judge| run.number(judge.row, judge.field)).collect();
        by_step.entry(step.clone()).or_default().push(figures);
        order.push((step, 0));
    }
    let want: Vec<(&str, usize)> =
        claim::sizing_order_of(&SIZING_STEPS).into_iter().map(|step| (step, 0)).collect();
    claim::in_order(&order, &want).unwrap_or_else(|why| claim::refused(&why));
    let medians = |step: &str| -> Vec<f64> {
        let runs = &by_step[step];
        let row = |at: usize| claim::median_of(&runs.iter().map(|run| run[at]).collect::<Vec<_>>());
        (0..sized.len()).map(row).collect()
    };
    let off = medians("off");
    let steps: Vec<(&str, Vec<f64>)> =
        SIZING_STEPS[1..].iter().map(|step| (*step, medians(step))).collect();
    for (step, at) in &steps {
        let shifts: Vec<String> =
            at.iter().zip(&off).map(|(m, o)| format!("{:.2}", (m - o) / (TIME_OVER * o))).collect();
        println!("row=sizing_step claim={name} steps={step} shift_delta={}", shifts.join(","));
    }
    match (turbo_off, claim::size(&off, &steps, TIME_OVER)) {
        (true, Some(step)) => println!(
            "row=sizing tax_steps={step} claim={name} factor={} verdict=SIZED",
            claim::SIZING_FACTOR
        ),
        (false, _) => println!("row=sizing claim={name} verdict=VOID reason=turbo"),
        (true, None) => println!("row=sizing claim={name} verdict=VOID reason=no-step-reaches"),
    }
}

/// `hot <callgrind-out> <nm>`: the link's hot symbols, by one callgrind dump
/// of a smoke run (`--dump-instr=no`): its functions' instructions, printed,
/// not judged; the `HOT_SYMBOLS` most that the link holds once.
pub fn hot(dump: &str, nm: &str) {
    let read = |path: &str| {
        std::fs::read_to_string(path).unwrap_or_else(|e| claim::refused(&format!("{path}: {e}")))
    };
    let count = claim::count(&claim::Dump::default(), &claim::parse_dump(&read(dump)), 1.0);
    eprintln!("# hot: {:.0} instructions in the dump", count.instructions);
    for name in claim::hot(&[&count], &read(nm)) {
        println!("{name}");
    }
}

/// `link <nm> <hot>`: a link's facts for its run's head.
pub fn link(nm: &str, hot: &str) {
    let read = |path: &str| {
        std::fs::read_to_string(path).unwrap_or_else(|e| claim::refused(&format!("{path}: {e}")))
    };
    let (nm, hot) = (read(nm), read(hot));
    let names: Vec<&str> = hot.lines().filter(|line| !line.is_empty()).collect();
    let link = claim::link(&nm, &names).unwrap_or_else(|why| claim::refused(&why));
    let addresses: Vec<String> = link.addresses.iter().map(u64::to_string).collect();
    println!("order={:016x} code={:016x} addresses={}", link.order, link.code, addresses.join(","));
}
