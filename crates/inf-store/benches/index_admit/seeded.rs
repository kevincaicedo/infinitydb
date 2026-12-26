//! The seeded claims: each a row of `CLAIMS`, read over the runner's 52
//! runs (`claim::seeded_order`) by the tip's `index_admit` plain link,
//! whichever bench printed them. A run is the runner's two heads (`link`'s
//! facts) over the binary's output, whose `# <bench> leg=… no_turbo=…` head
//! names the leg it was built as.
//!
//! Every claim reads the same-binary control (the candidate's seed 1 at the
//! start, the middle and the end, its widest pair), each run's gate, each
//! run's liveness, each leg's placement and a planted leg that must see
//! (else `VOID`), then each judged figure by a bound of the Hodges–Lehmann
//! shift at the judge's rank or its mirror.

use super::claim::{self, Line, Plant, SeededRun, TimedJudged, TimedRow};

/// δ, the time's line where a claim reads it: a share of the base's median.
const TIME_OVER: f64 = 0.02;
/// The sized plant's steps, read in `sizing` order; `off` builds the plant
/// and runs none. The chain's step is a dependent multiply (INF ≈ 1 ns at a
/// fixed clock), so the steps span a pair of ≈ 600 ns to a side row's
/// bracket of a few µs at 2.5 δ.
pub const SIZING_STEPS: [&str; 9] = ["off", "0", "8", "16", "32", "64", "128", "256", "512"];

/// One judged figure of a claim: `field` of `row`, its line, its A/A's bound
/// and the planted leg's clause on it.
#[derive(Clone, Copy)]
pub struct Judge {
    pub row: &'static str,
    pub field: &'static str,
    pub line: Line,
    pub aa_max: f64,
    pub plant: Option<Plant>,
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
    /// A ceiling on the candidate's median over its seeded runs, in ns.
    pub budget: Option<(&'static str, &'static str, f64)>,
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

const fn judge(row: &'static str, field: &'static str, line: Line, aa_max: f64) -> Judge {
    Judge { row, field, line, aa_max, plant: Some(Plant::Sized), family: false }
}

/// A side row: read with the others as one family, so the claim's chance of
/// a move under no effect stays within 5 % however many rows it holds.
const fn side(row: &'static str) -> Judge {
    Judge { family: true, ..judge(row, "bracket_ns", Line::Saving, 0.01) }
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

/// The claims, one home: ADR-0227's falsifiers 17 (F17a, F17), 5 (F5) and 20
/// (F20) on the admit's rows, A2's single sort (F17b), and falsifier 18's
/// side rows, which move the size where tier 2 begins (`side`).
pub const CLAIMS: [SeededClaim; 6] = [
    SeededClaim {
        name: "f17a",
        bench: "index_admit",
        judges: &[judge("admit_common", "pair_ns", Line::Saving, 0.02)],
        live: &[
            on(reads("admit_common", "live", "true"), PLANTED),
            on(equals("admit_common", "skipped", "timed"), PLANTED),
        ],
        needs: &[
            (on(reads("admit_common", "ratio_10m", "0.0000"), CANDIDATE), "NOT_MERGED"),
            (on(reads("admit_common", "ratio_1", "0.0000"), CANDIDATE), "NOT_MERGED"),
            (on(reads("admit_common", "short", "0"), CANDIDATE), "NOT_MERGED"),
        ],
        same: COMMON_SAME,
        budget: None,
        control: &[],
    },
    SeededClaim {
        name: "f17",
        bench: "index_admit",
        judges: &[judge("admit_common", "pair_ns", Line::Ceiling(94.1), 0.02)],
        live: &[
            on(reads("admit_common", "live", "true"), PLANTED),
            on(equals("admit_common", "skipped", "timed"), PLANTED),
        ],
        needs: &[(on(reads("admit_common", "ratio_over", "false"), CANDIDATE), "REJECT")],
        same: COMMON_SAME,
        budget: Some(("admit_common", "pair_ns", 600.0)),
        control: &[],
    },
    SeededClaim {
        name: "f17b",
        bench: "index_admit",
        judges: &[
            Judge {
                plant: Some(Plant::Undone),
                ..judge("admit_cap_fixed8", "apply_ns", Line::Saving, 0.01)
            },
            Judge {
                plant: Some(Plant::Undone),
                ..judge("admit_cap_varkey", "apply_ns", Line::Guard, 0.01)
            },
            Judge { plant: None, ..judge("admit_cap_fixed8", "bracket_ns", Line::Guard, 0.05) },
            Judge { plant: None, ..judge("admit_cap_varkey", "bracket_ns", Line::Guard, 0.05) },
            Judge { plant: None, ..judge("admit_cap_fixed8", "commit_ns", Line::Control, 0.05) },
            Judge { plant: None, ..judge("admit_cap_varkey", "commit_ns", Line::Control, 0.05) },
            Judge { plant: None, ..judge("admit_cap_fixed8", "close_ns", Line::Control, 0.05) },
            Judge { plant: None, ..judge("admit_cap_varkey", "close_ns", Line::Control, 0.05) },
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
        name: "f5",
        bench: "index_maint_d15",
        judges: &[judge("d15", "delta_ns", Line::Ceiling(40.0), 0.02)],
        live: &[on(reads("d15_liveness", "verdict", "LIVE"), PLANTED)],
        needs: &[],
        same: &[("d15", "ops"), ("run_end", "cpus")],
        budget: None,
        control: &[],
    },
    SeededClaim {
        name: "f20",
        bench: "index_maint",
        judges: &[judge("rename_4idx_1k", "ns_per_op", Line::Delta, 0.02)],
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

/// The planted leg's tally on each sized judged row: the plant ran once a
/// write it taxes (`plant_tally` = `plant_want`), else the claim is `VOID`.
fn plant_ran(claim: &SeededClaim, runs: &[SeededRun]) -> Result<(), String> {
    for judge in claim.judges.iter().filter(|judge| judge.plant.is_some()) {
        let clause = on(equals(judge.row, "plant_tally", "plant_want"), &["plant"]);
        if let Some(why) = runs.iter().find_map(|run| clause_fails(&clause, run)) {
            return Err(format!("the plant's tally: {why}"));
        }
    }
    Ok(())
}

fn judged(judge: &Judge, family: usize, runs: &[SeededRun]) -> TimedJudged {
    let figures = claim::LEGS.map(|leg| {
        let on = claim::on_leg(runs, leg);
        on.iter().map(|run| run.run.number(judge.row, judge.field)).collect::<Vec<_>>()
    });
    let aa: Vec<f64> =
        claim::controls(runs).iter().map(|run| run.run.number(judge.row, judge.field)).collect();
    claim::judge_timed(&TimedRow {
        figures: [&figures[0], &figures[1], &figures[2]],
        aa: &aa,
        aa_max: judge.aa_max,
        time_over: TIME_OVER,
        line: judge.line,
        plant: judge.plant,
        lower_rank: if judge.family {
            claim::family_lower_rank(family)
        } else {
            claim::SHIFT_LOWER_RANK
        },
    })
}

/// `seeded <claim> <run>…`: the claim's verdict, a line a judged figure and
/// one for the claim.
pub fn verdict(name: &str, paths: &[String]) {
    let claim = claim_named(name);
    let mut runs: Vec<SeededRun> =
        paths.iter().map(|path| claim::seeded_run(path, claim.bench)).collect();
    claim::slotted(&mut runs, &claim::seeded_order()).unwrap_or_else(|why| claim::refused(&why));
    let rows: Vec<&str> = claim.judges.iter().map(|judge| judge.row).collect();
    let gated: Result<Vec<bool>, String> =
        runs.iter().map(|run| claim::gate(&run.run, &rows)).collect();
    let turbo_off = gated.unwrap_or_else(|why| claim::refused(&why)).iter().all(|off| *off);
    same(claim, &runs);
    let family = claim.judges.iter().filter(|judge| judge.family).count();
    let rows: Vec<TimedJudged> =
        claim.judges.iter().map(|judge| judged(judge, family, &runs)).collect();
    let liveness = live(claim, &runs);
    let (mut words, mut why) = claim::timed_words(&rows, turbo_off, &liveness);
    for void in [plant_ran(claim, &runs).err(), self_void(claim, &runs)].into_iter().flatten() {
        words.iter_mut().for_each(|word| *word = "VOID");
        why.push(void);
    }
    let control = |at: usize| claim.control.contains(&claim.judges[at].row);
    if (0..words.len()).any(|at| control(at) && words[at] == "MERGED") {
        words.iter_mut().for_each(|word| *word = "VOID");
        why.push("the negative control's candidate wins".to_string());
    }
    let unmet = claim.needs.iter().find_map(|(clause, word)| {
        runs.iter().find_map(|run| clause_fails(clause, run)).map(|why| (*word, why))
    });
    for (judge, (row, word)) in claim.judges.iter().zip(rows.iter().zip(&words)) {
        print_judged(claim.name, judge, row, word);
    }
    for reason in &why {
        println!("# {} {reason}", claim.name);
    }
    if let Some((word, unmet)) = &unmet {
        println!("# {} {word}: {unmet}", claim.name);
    }
    print_claim(claim, &runs, &words, unmet.map(|(word, _)| word));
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
    let plant = row.plant.as_ref();
    println!(
        "row={name}_{}_{} line={:?} shift_ns={:.3} lower_ns={:.3} upper_ns={:.3} delta_ns={:.3} \
         aa_share={:.4} aa_max={} plant_lower_ns={} plant_upper_ns={} plant_sees={} verdict={word}",
        judge.row,
        judge.field,
        judge.line,
        row.shift.estimate,
        row.shift.lower,
        row.shift.upper,
        row.delta_ns,
        row.aa.share,
        judge.aa_max,
        plant.map_or("-".to_string(), |at| format!("{:.3}", at.lower)),
        plant.map_or("-".to_string(), |at| format!("{:.3}", at.upper)),
        row.plant_sees,
    );
}

/// The claim's own word: `VOID` or `VACUOUS` where its rows read so; then a
/// failed need's word (`needs`); then `REJECT` or `REJECTED` where any row
/// reads so; then `UNRESOLVED` where any saving does; `MERGED` where a
/// saving merged and every guard holds; else `PASS`.
fn print_claim(claim: &SeededClaim, runs: &[SeededRun], words: &[&str], need: Option<&str>) {
    let any = |word: &str| words.contains(&word);
    let word = if any("VOID") {
        "VOID"
    } else if any("VACUOUS") {
        "VACUOUS"
    } else if let Some(need) = need {
        need
    } else if any("REJECT") {
        "REJECT"
    } else if any("REJECTED") {
        "REJECTED"
    } else if any("UNRESOLVED") {
        "UNRESOLVED"
    } else if any("MERGED") {
        "MERGED"
    } else {
        "PASS"
    };
    let budget = claim.budget.map_or(String::new(), |(row, field, ns)| {
        let on: Vec<f64> =
            claim::on_leg(runs, "candidate").iter().map(|run| run.run.number(row, field)).collect();
        let median = claim::median_of(&on);
        let lost = if median > ns { "LOST" } else { "HELD" };
        format!(" budget_ns={ns} candidate_median_ns={median:.3} budget={lost}")
    });
    println!("row={}_claim{budget} verdict={word}", claim.name);
}

/// `sizing <claim> <run>…`: each step's runs of the plant built to read its
/// steps (`# sizing steps=N` heads), three each in `sizing_order_of`; the
/// least step whose shift over `off` reaches the sizing factor's δ on every
/// sized row of the claim, δ that row's `off` median's share.
pub fn sizing(name: &str, paths: &[String]) {
    let claim = claim_named(name);
    let sized: Vec<&Judge> =
        claim.judges.iter().filter(|j| j.plant == Some(Plant::Sized)).collect();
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
