//! The claim's reading, one home for every falsifier bench that judges two
//! legs: a run prints `row=<name>` lines of `key=value` fields (a bare word,
//! `smoke`, a field with no value); a claim is the candidate's two runs, the
//! same-binary A/A, then three runs of each leg in turn, told apart by their
//! `leg=` field. A row's figure on a leg is the median of its three. Any
//! other set of runs is refused, and so is one whose runs differ in a field
//! the row names as the workload's (its counts, `cpus`): no verdict is
//! printed over it.

/// One run's `row=` lines, each `row=<name>` and its `key=value` fields.
pub struct Run {
    path: String,
    rows: Vec<(String, Vec<(String, String)>)>,
    /// The binary's head's `no_turbo=`, read at the run's start.
    turbo_start: Option<String>,
}

impl Run {
    pub fn read(path: &str) -> Run {
        let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{path}: {e}"));
        Run::parse(path, &text)
    }

    /// A run's output, read from `text`; `path` names it in a refusal.
    pub fn parse(path: &str, text: &str) -> Run {
        let rows = text
            .lines()
            .filter_map(|line| line.strip_prefix("row="))
            .map(|line| {
                let mut words = line.split(' ');
                let name = words.next().unwrap_or_default().to_string();
                // A bare word (`smoke`) is a field with no value.
                let fields = words
                    .map(|word| word.split_once('=').unwrap_or((word, "")))
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect();
                (name, fields)
            })
            .collect();
        let turbo_start = text.lines().filter(|line| line.starts_with("# ")).find_map(|line| {
            line.split(' ').find_map(|word| word.strip_prefix("no_turbo=").map(str::to_string))
        });
        Run { path: path.to_string(), rows, turbo_start }
    }

    pub fn field(&self, row: &str, key: &str) -> &str {
        self.get(row, key).unwrap_or_else(|why| panic!("{why}"))
    }

    /// The last `row=<row>` line's `key`, or why there is none.
    pub fn get(&self, row: &str, key: &str) -> Result<&str, String> {
        let fields = self.rows.iter().rev().find(|(name, _)| name == row);
        let fields = fields.ok_or_else(|| format!("{}: no row={row}", self.path))?;
        let value = fields.1.iter().find(|(k, _)| k == key);
        let value = value.ok_or_else(|| format!("{}: row={row} has no {key}", self.path))?;
        Ok(value.1.as_str())
    }

    pub fn number(&self, row: &str, key: &str) -> f64 {
        let value = self.field(row, key);
        value.parse().unwrap_or_else(|_| panic!("{}: row={row} {key}={value}", self.path))
    }

    /// The figure a claim judges: of the row's one line, and finite. A `NaN`
    /// has a place among the ranks and says nothing there.
    pub fn figure(&self, row: &str, key: &str) -> Result<f64, String> {
        let lines = self.rows.iter().filter(|(name, _)| name == row).count();
        if lines > 1 {
            return Err(format!("{}: {lines} lines of row={row}", self.path));
        }
        let value = self.get(row, key)?;
        let figure = value.parse().ok().filter(|figure: &f64| figure.is_finite());
        figure.ok_or_else(|| format!("{}: row={row} {key}={value} is no figure", self.path))
    }

    pub fn smoke(&self, row: &str) -> bool {
        let fields = self.rows.iter().rev().find(|(name, _)| name == row);
        fields.is_some_and(|(_, fields)| fields.iter().any(|(k, _)| k == "smoke"))
    }
}

/// The CPUs this process may run on, as the kernel lists them, printed on
/// every row as `cpus=`: a claim's runs share one (`taskset -c 4`).
pub fn cpus() -> String {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let list = status.lines().find_map(|line| line.strip_prefix("Cpus_allowed_list:"));
    list.map_or_else(|| "unknown".to_string(), |list| list.trim().to_string())
}

/// Whether `list` (`Cpus_allowed_list`'s form) names exactly one CPU.
pub fn one_cpu(list: &str) -> bool {
    let (first, last) = list.split_once('-').unwrap_or((list, list));
    let parse = |cpu: &str| cpu.parse::<u32>().ok();
    !list.contains(',') && parse(first).is_some() && parse(first) == parse(last)
}

/// One gate for every claim's runs, read by the eight-run verdict and the
/// seeded claims alike, so neither prints a word over a run the other
/// refuses: refused (`Err`) where a judged row is a smoke's or `run_end`'s
/// `cpus` is not exactly one CPU; else whether turbo read off at the run's
/// start and its end (`false` voids the claim).
pub fn gate(run: &Run, rows: &[&str]) -> Result<bool, String> {
    if let Some(row) = rows.iter().find(|row| run.smoke(row)) {
        return Err(format!("{}: row={row} is a smoke's", run.path));
    }
    let cpus = run.get("run_end", "cpus")?;
    if !one_cpu(cpus) {
        return Err(format!("{}: cpus={cpus}, not one CPU", run.path));
    }
    let start = run.turbo_start.as_deref().unwrap_or("unknown");
    Ok(turbo_off(start, run.get("run_end", "no_turbo").unwrap_or("unknown")))
}

/// Same-binary runs: their widest pairwise difference, its share of their
/// mean, and whether it is within `max` of that mean.
pub struct Aa {
    pub difference: f64,
    pub share: f64,
    pub steady: bool,
}

pub fn aa(first: f64, second: f64, max: f64) -> Aa {
    aa_of(&[first, second], max)
}

/// The control's spread over every same-binary run: the widest pair.
pub fn aa_of(figures: &[f64], max: f64) -> Aa {
    let high = figures.iter().copied().fold(f64::MIN, f64::max);
    let low = figures.iter().copied().fold(f64::MAX, f64::min);
    let (difference, mean) = (high - low, figures.iter().sum::<f64>() / figures.len() as f64);
    Aa { difference, share: difference / mean, steady: difference <= max * mean }
}

/// An eight-run claim's runs in order, one home: a warm-up, timed for
/// nothing (a sequence's first run reads slow); the candidate's control at
/// the start, after three legs' runs and at the end, so it brackets the
/// claim and a drift past its start is seen; between them base and candidate
/// alternated, three each. The runner asks for it (`order eight`).
pub fn eight_order() -> Vec<(Slot, &'static str)> {
    let (control, base, candidate) =
        ((Slot::Control, "candidate"), (Slot::Seeded, "base"), (Slot::Seeded, "candidate"));
    let mut order = vec![(Slot::Warmup, "candidate"), control, base, candidate, base, control];
    order.extend([candidate, base, candidate, control]);
    order
}

/// A claim's runs, by [`eight_order`]'s slots: the control's three, then
/// each leg's three; the warm-up passes the [`gate`] and is read no further.
pub struct Claim<'a> {
    pub controls: Vec<&'a Run>,
    pub base: Vec<&'a Run>,
    pub candidate: Vec<&'a Run>,
    /// Every run read turbo off at its start and its end ([`gate`]).
    pub turbo_off: bool,
}

impl<'a> Claim<'a> {
    /// The claim on `row`; a set of runs that is not one is refused, and the
    /// combiner prints no verdict.
    pub fn of(runs: &'a [Run], row: &str, same: &[&str]) -> Claim<'a> {
        Claim::try_of(runs, row, same).unwrap_or_else(|why| panic!("verdict refused: {why}"))
    }

    /// The claim on `row`, or why the runs are not one: in argument order
    /// [`eight_order`]'s legs; every run's `same` fields (the workload's
    /// counts and `cpus`) equal to the first run's; and each run past the
    /// [`gate`].
    pub fn try_of(runs: &'a [Run], row: &str, same: &[&str]) -> Result<Claim<'a>, String> {
        let order = eight_order();
        if runs.len() != order.len() {
            return Err(format!(
                "{} runs: a claim is {} in `order eight`",
                runs.len(),
                order.len()
            ));
        }
        let legs = runs.iter().map(|run| run.get(row, "leg")).collect::<Result<Vec<_>, _>>()?;
        let want: Vec<&str> = order.iter().map(|(_, leg)| *leg).collect();
        if legs != want {
            return Err(format!(
                "row={row}: the runs' legs read {legs:?}, `order eight` is {want:?}"
            ));
        }
        let first = &runs[0];
        for key in same {
            let want = first.get(row, key)?;
            for run in runs {
                let read = run.get(row, key)?;
                if read != want {
                    return Err(format!(
                        "{}: row={row} {key}={read}, the first run's {key}={want}",
                        run.path
                    ));
                }
            }
        }
        let mut turbo_off = true;
        for run in runs {
            turbo_off &= gate(run, &[row])?;
        }
        let on = |slot: Slot, leg: &str| -> Vec<&Run> {
            let slots = runs.iter().zip(&order);
            slots.filter(|(_, at)| **at == (slot, leg)).map(|(run, _)| run).collect()
        };
        Ok(Claim {
            controls: on(Slot::Control, "candidate"),
            base: on(Slot::Seeded, "base"),
            candidate: on(Slot::Seeded, "candidate"),
            turbo_off,
        })
    }

    /// The control's spread on `key`: its widest pair against `max`.
    pub fn aa(&self, row: &str, key: &str, max: f64) -> Aa {
        aa_of(&self.controls.iter().map(|run| run.number(row, key)).collect::<Vec<_>>(), max)
    }

    pub fn all(&self) -> impl Iterator<Item = &&'a Run> {
        self.controls.iter().chain(&self.base).chain(&self.candidate)
    }

    pub fn median(runs: &[&Run], row: &str, key: &str) -> f64 {
        let mut xs: Vec<f64> = runs.iter().map(|run| run.number(row, key)).collect();
        xs.sort_by(f64::total_cmp);
        xs[xs.len() / 2]
    }

    pub fn words(&self, row: &str) -> (bool, bool) {
        let vacuous = self.all().any(|run| run.field(row, "verdict") == "VACUOUS");
        let rejected = self.all().any(|run| run.field(row, "verdict") == "REJECT");
        (vacuous, rejected)
    }
}

// ---- The cap rows' eight-run claim (ADR-0227 falsifier 18): (e) and (p)
// judged on both schemes, (r) reported.

/// A cap row's part in its claim: judged by row 2's line and falsifier 18's,
/// or reported, its figures printed and no line read ((r): a removal takes
/// tier 1, so its T_add is D5's deviation's figure).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CapPart {
    Judged,
    Reported,
}

/// A cap row's figures over a claim's runs.
#[derive(Clone, Copy, Debug)]
pub struct CapFigures {
    pub t_add: f64,
    pub t_apply: f64,
    /// The bracket's A/A difference, the line's margin.
    pub aa_difference: f64,
    /// T_count over half T_apply, where the row judges it.
    pub count_over_half_apply: bool,
    pub counted_over_4x_draw: bool,
    /// Turbo off on every run and every A/A within its bound.
    pub steady: bool,
    pub vacuous: bool,
}

/// A cap row's word: `VOID` unless steady, `VACUOUS` where a run's liveness
/// failed; then a reported row reads `REPORTED`, and a judged one `REJECT`
/// where T_add less the A/A's difference exceeds T_apply or a falsifier 18
/// line holds, else `PASS`.
pub fn cap_word(figures: &CapFigures, part: CapPart) -> &'static str {
    let line = figures.t_add - figures.aa_difference > figures.t_apply;
    if !figures.steady {
        "VOID"
    } else if figures.vacuous {
        "VACUOUS"
    } else if part == CapPart::Reported {
        "REPORTED"
    } else if line || figures.count_over_half_apply || figures.counted_over_4x_draw {
        "REJECT"
    } else {
        "PASS"
    }
}

/// Falsifier 18's claim: `VOID` where a judged row reads it; `VACUOUS` where
/// any row does, a reported one's too (falsifier 18 names (r)'s liveness:
/// no bracket counted); `REJECT` where a judged row does; else `PASS`. A
/// reported row's spread and line are never read.
pub fn f18_word(rows: &[(CapPart, &str)]) -> &'static str {
    let any = |word: &str, every: bool| {
        rows.iter().any(|(part, read)| (every || *part == CapPart::Judged) && *read == word)
    };
    [("VOID", false), ("VACUOUS", true), ("REJECT", false)]
        .into_iter()
        .find(|(word, every)| any(word, *every))
        .map_or("PASS", |(word, _)| word)
}

// ---- The seeded reading: a timing across builds judged over each build's
// links (`bracket_entry`). Each leg is linked `SEEDS` times, the links
// differing in section padding alone; a leg's figures are its links', and two
// legs are compared by a rank bound over every pair. Beside it, the count:
// instructions and calls a command under callgrind, which placement does not
// move.

/// Links a leg: seeds `1..=SEEDS`.
pub const SEEDS: usize = 16;
/// The one-sided 95 % lower bound of the Hodges–Lehmann shift at 16 and 16
/// is the 84th smallest of the 256 differences: under the exact Mann–Whitney
/// null P(U ≤ 83) = 0.047 and P(U ≤ 84) = 0.051, so it covers 95.3 %.
pub const SHIFT_LOWER_RANK: usize = 84;

/// The one-sided 95 % upper bound is the lower bound's rank from the top:
/// the 173rd smallest of the 256 differences.
pub const SHIFT_UPPER_RANK: usize = SEEDS * SEEDS - SHIFT_LOWER_RANK + 1;

/// Two legs' figures, `SEEDS` each: the Hodges–Lehmann shift of the first
/// less the second (the median of every pairwise difference) and its
/// one-sided 95 % lower and upper bounds.
pub struct Shift {
    pub estimate: f64,
    pub lower: f64,
    pub upper: f64,
}

/// The chance a family of rows may read a move under no effect, at most.
pub const FAMILY_ERROR_MAX: f64 = 0.05;

/// The orderings of two legs of `SEEDS` figures by their Mann–Whitney U: the
/// exact null's counts, `ways[u]` the orderings whose U is `u`, by
/// U(m, n) = U(m − 1, n) shifted by n, plus U(m, n − 1).
fn mann_whitney_ways() -> Vec<u64> {
    let width = SEEDS * SEEDS + 1;
    let at = |m: usize, n: usize| m * (SEEDS + 1) + n;
    let mut ways = vec![vec![0u64; width]; (SEEDS + 1) * (SEEDS + 1)];
    for m in 0..=SEEDS {
        for n in 0..=SEEDS {
            if m == 0 || n == 0 {
                ways[at(m, n)][0] = 1;
                continue;
            }
            for u in 0..width {
                let first = if u >= n { ways[at(m - 1, n)][u - n] } else { 0 };
                let sum = first + ways[at(m, n - 1)][u];
                ways[at(m, n)][u] = sum;
            }
        }
    }
    ways.swap_remove(at(SEEDS, SEEDS))
}

/// The bounds' rank where `rows` rows are read as one family: the largest
/// rank whose exact null tail, P(U ≤ rank − 1), times `rows` is at most
/// `FAMILY_ERROR_MAX` (Bonferroni), so the family's chance of any move under
/// no effect stays within it however many rows it holds. One row's is
/// `SHIFT_LOWER_RANK`.
pub fn family_lower_rank(rows: usize) -> usize {
    lower_rank_in(&mann_whitney_ways(), rows)
}

/// The orderings of `SEEDS` differences by their Wilcoxon signed rank W: the
/// exact null's counts, `ways[w]` the sign patterns whose positive ranks sum
/// to `w`.
fn signed_rank_ways() -> Vec<u64> {
    let mut ways = vec![0u64; SEEDS * (SEEDS + 1) / 2 + 1];
    ways[0] = 1;
    for rank in 1..=SEEDS {
        for w in (rank..ways.len()).rev() {
            ways[w] += ways[w - rank];
        }
    }
    ways
}

/// `family_lower_rank` for a shift read link by link (`paired_shift_at`), by
/// the signed rank's own null: one row's bounds are the 36th of the 136
/// averages from each end, P(W ≤ 35) = 0.047.
pub fn paired_lower_rank(rows: usize) -> usize {
    lower_rank_in(&signed_rank_ways(), rows)
}

/// The largest rank whose exact null tail over `ways`, times `rows`, is at
/// most `FAMILY_ERROR_MAX`.
fn lower_rank_in(ways: &[u64], rows: usize) -> usize {
    assert!(rows >= 1, "a family holds a row");
    let total: u64 = ways.iter().sum();
    let (mut tail, mut rank) = (0u64, 0);
    for (u, count) in ways.iter().enumerate() {
        tail += count;
        if rows as f64 * tail as f64 > FAMILY_ERROR_MAX * total as f64 {
            break;
        }
        rank = u + 1;
    }
    assert!(rank >= 1, "a bound exists at this family's size");
    rank
}

/// Where tier 2 begins after the side claim, by its rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Size {
    Stays(u32),
    Lowered(u32),
    Raised(u32),
    /// Raised past the last size a row reads.
    PastLast(u32),
}

impl Size {
    pub fn word(self) -> String {
        match self {
            Size::Stays(size) | Size::Lowered(size) | Size::Raised(size) => size.to_string(),
            Size::PastLast(last) => format!("past_{last}"),
        }
    }

    pub fn moved(self) -> bool {
        !matches!(self, Size::Stays(_))
    }
}

/// The size where tier 2 begins, from `now`, by the side rows' words, each
/// row `(its size, its word)`, any number of rows a size (one a scheme). A
/// size loses where any of its rows reads `REJECTED` and wins where none
/// does and one reads `MERGED`. Lowered to the least size under `now` that
/// wins, size 1 apart (the negative control); else, where a size at or past
/// `now` loses, raised to the size after the last that loses.
pub fn size_by_rule(rows: &[(u32, &str)], now: u32) -> Size {
    let mut sizes: Vec<u32> = rows.iter().map(|(size, _)| *size).collect();
    sizes.sort_unstable();
    sizes.dedup();
    let reads = |size: u32, word: &str| rows.contains(&(size, word));
    let loses = |size: u32| reads(size, "REJECTED");
    let wins = |size: u32| !loses(size) && reads(size, "MERGED");
    if let Some(size) = sizes.iter().find(|&&size| size > 1 && size < now && wins(size)) {
        return Size::Lowered(*size);
    }
    match sizes.iter().rposition(|&size| size >= now && loses(size)) {
        None => Size::Stays(now),
        Some(at) => sizes.get(at + 1).map_or(Size::PastLast(sizes[at]), |next| Size::Raised(*next)),
    }
}

pub fn shift(first: &[f64], second: &[f64]) -> Shift {
    shift_at(first, second, SHIFT_LOWER_RANK)
}

/// The shift with its bounds at `lower_rank` from each end.
pub fn shift_at(first: &[f64], second: &[f64], lower_rank: usize) -> Shift {
    assert_eq!((first.len(), second.len()), (SEEDS, SEEDS), "a leg's figures are its links'");
    let mut differences: Vec<f64> =
        first.iter().flat_map(|a| second.iter().map(move |b| a - b)).collect();
    differences.sort_by(f64::total_cmp);
    let middle = differences.len() / 2;
    let estimate = (differences[middle - 1] + differences[middle]) / 2.0;
    Shift {
        estimate,
        lower: differences[lower_rank - 1],
        upper: differences[SEEDS * SEEDS - lower_rank],
    }
}

/// The shift of `first` over `second` read link by link: the middle of the
/// averages of every two of their `SEEDS` differences, each with itself too
/// (Hodges–Lehmann, one sample), its bounds at `lower_rank` from each end.
/// What one link differs from another by is in both its figures and drops out.
pub fn paired_shift_at(first: &[f64], second: &[f64], lower_rank: usize) -> Shift {
    assert_eq!((first.len(), second.len()), (SEEDS, SEEDS), "a leg's figures are its links'");
    let by_link: Vec<f64> = first.iter().zip(second).map(|(a, b)| a - b).collect();
    let mut averages: Vec<f64> = by_link
        .iter()
        .enumerate()
        .flat_map(|(at, a)| by_link[at..].iter().map(move |b| (a + b) / 2.0))
        .collect();
    averages.sort_by(f64::total_cmp);
    Shift {
        estimate: median_of(&averages),
        lower: averages[lower_rank - 1],
        upper: averages[averages.len() - lower_rank],
    }
}

/// A leg's figures' interquartile range, the 13th less the 4th of its 16:
/// printed, not judged.
pub fn spread(figures: &[f64]) -> f64 {
    assert_eq!(figures.len(), SEEDS, "a leg's figures are its links'");
    let mut sorted = figures.to_vec();
    sorted.sort_by(f64::total_cmp);
    sorted[12] - sorted[3]
}

/// The median of any count of figures (the mean of the middle two at an even
/// count).
pub fn median_of(figures: &[f64]) -> f64 {
    assert!(!figures.is_empty(), "a median of no figure");
    let mut sorted = figures.to_vec();
    sorted.sort_by(f64::total_cmp);
    let middle = sorted.len() / 2;
    if sorted.len().is_multiple_of(2) {
        (sorted[middle - 1] + sorted[middle]) / 2.0
    } else {
        sorted[middle]
    }
}

// ---- The order of a claim's runs, one home: the runner asks for it and the
// verdict refuses runs in any other.

/// The legs a seed runs, in its first rotation.
pub const LEGS: [&str; 3] = ["base", "candidate", "plant"];

/// A run's place in a claim, read by position from the claim's order: a
/// warm-up, timed for nothing (a sequence's first run reads slow); a
/// same-binary control, the candidate's seed 1 (the eight-run claim's and row
/// 4's); or a leg's seeded run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slot {
    Warmup,
    Control,
    Seeded,
}

/// Seeds `from..=to`, the three legs each, rotated by one each seed so each
/// leg runs first, second and third alike.
fn rotated(from: usize, to: usize) -> impl Iterator<Item = (Slot, &'static str, usize)> {
    (from..=to).flat_map(|seed| {
        let first = (seed - 1) % LEGS.len();
        (0..LEGS.len()).map(move |at| (Slot::Seeded, LEGS[(first + at) % LEGS.len()], seed))
    })
}

/// Row 4's claim in order (`bracket_entry`): the candidate's seed 1 twice
/// (the same-binary A/A), then the seeds.
pub fn claim_order() -> Vec<(&'static str, usize)> {
    claim_slots().into_iter().map(|(_, leg, seed)| (leg, seed)).collect()
}

/// Row 4's claim's slots: the A/A's two runs are its control.
pub fn claim_slots() -> Vec<(Slot, &'static str, usize)> {
    let control = (Slot::Control, "candidate", 1);
    [control, control].into_iter().chain(rotated(1, SEEDS)).collect()
}

/// Passes a seeded claim makes over its links (ADR-0262 D3.1): the whole
/// order once and then again. A link's figure is the mean of its two runs.
pub const PASSES: usize = 2;

/// A seeded claim's run as its order places it: the pass (0 for the warm-up)
/// and, on a sized plant's leg, whether the run is given the tax.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Place {
    pub slot: Slot,
    pub leg: &'static str,
    pub seed: usize,
    pub pass: usize,
    pub tax: Option<bool>,
}

impl Place {
    /// The run's words in the runner's order and in its `# link` head.
    pub fn words(&self) -> String {
        let tax = tax_word(self.tax);
        format!("leg={} seed={} pass={} tax={tax}", self.leg, self.seed, self.pass)
    }
}

pub fn tax_word(tax: Option<bool>) -> &'static str {
    match tax {
        Some(true) => "on",
        Some(false) => "off",
        None => "-",
    }
}

/// Whether a sized plant's run of `seed` in `pass` is given the tax (ADR-0262
/// D3.3): in the first pass at the odd seeds, in the second at the even, so
/// the tax and its absence each hold half of either pass.
pub fn taxed(seed: usize, pass: usize) -> bool {
    (seed % 2 == 1) == (pass == 1)
}

/// A seeded claim's runs in order (`index_admit`'s): one untimed warm-up,
/// then every link of the three legs in each of the `PASSES`. `sized` says
/// whether the plant is a tax given to half its runs.
pub fn seeded_order(sized: bool) -> Vec<Place> {
    let warmup = Place { slot: Slot::Warmup, leg: "candidate", seed: 1, pass: 0, tax: None };
    let pass = |pass: usize| {
        rotated(1, SEEDS).map(move |(slot, leg, seed)| {
            let tax = (sized && leg == "plant").then(|| taxed(seed, pass));
            Place { slot, leg, seed, pass, tax }
        })
    };
    core::iter::once(warmup).chain((1..=PASSES).flat_map(pass)).collect()
}

/// A seeded claim's runs, each at its place in `order`: the leg, the seed,
/// the pass and the tax its head names, else refused.
pub fn placed(runs: &mut [SeededRun], order: &[Place]) -> Result<(), String> {
    if runs.len() != order.len() {
        return Err(format!("{} runs, the order holds {}", runs.len(), order.len()));
    }
    for (at, (run, place)) in runs.iter_mut().zip(order).enumerate() {
        if run.words() != place.words() {
            return Err(format!("run {at} is {}, the order's {}", run.words(), place.words()));
        }
        run.slot = place.slot;
    }
    Ok(())
}

/// Runs whose leg and seed are `order`'s, in order, each given its slot.
pub fn slotted(runs: &mut [SeededRun], order: &[(Slot, &str, usize)]) -> Result<(), String> {
    let read: Vec<(String, usize)> = runs.iter().map(|run| (run.leg.clone(), run.seed)).collect();
    let want: Vec<(&str, usize)> = order.iter().map(|(_, leg, seed)| (*leg, *seed)).collect();
    in_order(&read, &want)?;
    runs.iter_mut().zip(order).for_each(|(run, (slot, _, _))| run.slot = *slot);
    Ok(())
}

/// The sizing run's plant steps (`off`: the plant built in and not run).
pub const SIZING_STEPS: [&str; 6] = ["off", "0", "4", "8", "16", "24"];
pub const SIZING_RUNS_A_STEP: usize = 3;

/// The sizing run's order: every step once a round, each round the last
/// rotated by one.
pub fn sizing_order() -> Vec<&'static str> {
    sizing_order_of(&SIZING_STEPS)
}

/// A sizing run's order over a plant's own `steps`, as `sizing_order`.
pub fn sizing_order_of<'a>(steps: &[&'a str]) -> Vec<&'a str> {
    let count = steps.len();
    (0..SIZING_RUNS_A_STEP)
        .flat_map(|round| (0..count).map(move |at| steps[(round + at) % count]))
        .collect()
}

/// A run's head line `# <tag> key=value…`: its fields, or why it has none.
pub fn head<'a>(text: &'a str, tag: &str, path: &str) -> Result<Vec<(&'a str, &'a str)>, String> {
    let prefix = format!("# {tag} ");
    let line = text.lines().find_map(|line| line.strip_prefix(prefix.as_str()));
    let line = line.ok_or_else(|| format!("{path}: no `# {tag}` head"))?;
    Ok(line.split(' ').map(|word| word.split_once('=').unwrap_or((word, ""))).collect())
}

pub fn head_field<'a>(fields: &[(&'a str, &'a str)], key: &str) -> Result<&'a str, String> {
    let value = fields.iter().find(|(k, _)| *k == key).map(|(_, v)| *v);
    value.ok_or_else(|| format!("head has no {key}"))
}

/// Whether `runs` (each its head's `leg` and `seed`) are `want` in order.
pub fn in_order(runs: &[(String, usize)], want: &[(&str, usize)]) -> Result<(), String> {
    if runs.len() != want.len() {
        return Err(format!("{} runs, the order holds {}", runs.len(), want.len()));
    }
    for (at, ((leg, seed), (want_leg, want_seed))) in runs.iter().zip(want).enumerate() {
        if leg != want_leg || seed != want_seed {
            return Err(format!(
                "run {at} is {leg} seed {seed}, the order's {want_leg} seed {want_seed}"
            ));
        }
    }
    Ok(())
}

/// The leg a binary was built as: the runner sets `INF_CLAIM_LEG` at the
/// build (`base`, `candidate`, `plant`); a plain build is the candidate.
pub const LEG: &str = match option_env!("INF_CLAIM_LEG") {
    Some(leg) => leg,
    None => "candidate",
};

/// A planted tally between two reads of it, where the build holds one.
pub fn tally(from: Option<u64>, to: Option<u64>) -> String {
    to.zip(from).map_or("-".to_string(), |(to, from)| (to - from).to_string())
}

// ---- Turbo: the plant's shift is cycles at a fixed clock.

/// `intel_pstate/no_turbo` as this process reads it, `unknown` where there
/// is none: a run prints it at its start and at its end.
pub fn no_turbo() -> String {
    let read = std::fs::read_to_string("/sys/devices/system/cpu/intel_pstate/no_turbo");
    read.map_or_else(|_| "unknown".to_string(), |text| text.trim().to_string())
}

/// Whether a run read turbo off at its start and its end.
pub fn turbo_off(start: &str, end: &str) -> bool {
    start == "1" && end == "1"
}

// ---- Placement: a leg's links hold its plain link's order and code, and
// move its hottest symbols' offsets.

/// Symbols whose offsets a link's liveness reads.
pub const HOT_SYMBOLS: usize = 20;
/// Distinct vectors of the hot symbols' addresses mod 4,096 a leg's plain
/// link and its seeds hold: every one.
pub const PLACEMENT_VECTORS: usize = SEEDS + 1;

/// One link as `nm -C -n -S --defined-only` lists it: its text symbols in
/// address order, each address, size and name.
pub fn text_symbols(nm: &str) -> Vec<(u64, u64, &str)> {
    let mut symbols = Vec::new();
    for line in nm.lines() {
        let mut words = line.splitn(4, ' ');
        let (Some(address), Some(size), Some(kind), Some(name)) =
            (words.next(), words.next(), words.next(), words.next())
        else {
            continue;
        };
        let (Ok(address), Ok(size)) =
            (u64::from_str_radix(address, 16), u64::from_str_radix(size, 16))
        else {
            continue;
        };
        if kind == "t" || kind == "T" {
            symbols.push((address, size, name));
        }
    }
    symbols
}

/// FNV-1a over `bytes`, folded into `hash`.
fn fnv(hash: u64, bytes: &[u8]) -> u64 {
    bytes.iter().fold(hash, |hash, byte| (hash ^ u64::from(*byte)).wrapping_mul(0x100_0000_01B3))
}

const FNV_OFFSET: u64 = 0xCBF2_9CE4_8422_2325;

/// A link's facts: a hash of its text symbols' names in address order, a
/// hash of their names and sizes sorted, and the hot symbols' addresses.
#[derive(Clone, PartialEq, Debug)]
pub struct Link {
    pub order: u64,
    pub code: u64,
    pub addresses: Vec<u64>,
}

/// `nm`'s listing of a link, read for `hot`: refused where a hot name is not
/// one text symbol of one address.
pub fn link(nm: &str, hot: &[&str]) -> Result<Link, String> {
    let symbols = text_symbols(nm);
    let order = symbols
        .iter()
        .fold(FNV_OFFSET, |hash, (_, _, name)| fnv(fnv(hash, name.as_bytes()), b"\n"));
    let mut code: Vec<(&str, u64)> = symbols.iter().map(|(_, size, name)| (*name, *size)).collect();
    code.sort_unstable();
    let code = code.iter().fold(FNV_OFFSET, |hash, (name, size)| {
        fnv(fnv(fnv(hash, name.as_bytes()), &size.to_le_bytes()), b"\n")
    });
    let mut addresses = Vec::with_capacity(hot.len());
    for name in hot {
        let mut at = symbols.iter().filter(|(_, _, symbol)| symbol == name).map(|(a, _, _)| *a);
        match (at.next(), at.next()) {
            (Some(address), None) => addresses.push(address),
            _ => return Err(format!("{name}: not one text symbol of one address")),
        }
    }
    Ok(Link { order, code, addresses })
}

/// A leg's placement liveness over its plain link and its seeds' links, or
/// why it is `VACUOUS`: every seed holds the plain link's order and code; the
/// hot symbols' addresses mod 4,096 are `PLACEMENT_VECTORS` distinct vectors,
/// and each symbol starts at two offsets mod 64 or more.
pub fn placement(plain: &Link, seeds: &[Link]) -> Result<(), String> {
    if seeds.len() != SEEDS {
        return Err(format!("{} seeds' links, not {SEEDS}", seeds.len()));
    }
    for (at, seed) in seeds.iter().enumerate() {
        if seed.order != plain.order {
            return Err(format!("seed {}: its text order is not the plain link's", at + 1));
        }
        if seed.code != plain.code {
            return Err(format!(
                "seed {}: its code (names and sizes) is not the plain link's",
                at + 1
            ));
        }
        if seed.addresses.len() != HOT_SYMBOLS || plain.addresses.len() != HOT_SYMBOLS {
            return Err(format!("seed {}: not {HOT_SYMBOLS} hot symbols", at + 1));
        }
    }
    let links: Vec<&Link> = core::iter::once(plain).chain(seeds).collect();
    let mut vectors: Vec<Vec<u64>> =
        links.iter().map(|link| link.addresses.iter().map(|a| a % 4096).collect()).collect();
    vectors.sort_unstable();
    vectors.dedup();
    if vectors.len() != PLACEMENT_VECTORS {
        return Err(format!(
            "{} distinct vectors mod 4096, not {PLACEMENT_VECTORS}",
            vectors.len()
        ));
    }
    for symbol in 0..HOT_SYMBOLS {
        let mut offsets: Vec<u64> = links.iter().map(|link| link.addresses[symbol] % 64).collect();
        offsets.sort_unstable();
        offsets.dedup();
        if offsets.len() < 2 {
            return Err(format!("hot symbol {symbol}: one offset mod 64 over every link"));
        }
    }
    Ok(())
}

// ---- The count: instructions and calls a command under callgrind
// (`--dump-line=yes --dump-after=std::io::stdio::_print`), so a row's dump
// holds its own work: (I(large) − I(small)) / its commands' difference.

/// Files whose instructions the count takes out, matched within the file's
/// name: the allocator's and the string functions'. Their instructions move
/// with heap state from one run size to another, and the zero-index rows'
/// budget was measured without them.
pub const COUNT_TAKEN_OUT: [&str; 6] =
    ["malloc.c", "memmove", "memcpy", "memset", "memcmp", "strlen"];
/// The entry functions whose calls are judged, a callee's name bare of its
/// leading underscores and symbol version: these, exactly…
pub const CALLS_JUDGED: [&str; 8] =
    ["malloc", "calloc", "realloc", "free", "posix_memalign", "aligned_alloc", "memalign", "bcmp"];
/// …and every name these begin (`mem*`, `strlen` and its variants).
pub const CALLS_JUDGED_PREFIXES: [&str; 2] = ["mem", "strlen"];

/// Whether a callee is a judged entry function.
pub fn judged_entry(callee: &str) -> bool {
    if callee.contains("::") {
        return false;
    }
    let bare = callee.trim_start_matches('_');
    let bare = bare.split('@').next().unwrap_or(bare);
    CALLS_JUDGED.contains(&bare) || CALLS_JUDGED_PREFIXES.iter().any(|p| bare.starts_with(p))
}

/// A source file's name from the workspace's root (`crates/…`, `bins/…`), so
/// two checkouts' files compare; any other file (std's `library/…` included)
/// whole, as callgrind names it.
pub fn workspace_file(file: &str) -> &str {
    ["/crates/", "/bins/"]
        .iter()
        .find_map(|root| file.find(root).map(|at| &file[at + 1..]))
        .unwrap_or(file)
}

/// One callgrind dump: exclusive instructions by file and by (function,
/// file), and calls by callee.
#[derive(Default)]
pub struct Dump {
    pub files: std::collections::BTreeMap<String, u64>,
    pub functions: std::collections::BTreeMap<(String, String), u64>,
    pub calls: std::collections::BTreeMap<String, u64>,
}

/// A compressed name (`(id) name` defines, `(id)` refers), resolved.
fn resolve(names: &mut std::collections::BTreeMap<String, String>, rest: &str) -> String {
    let rest = rest.trim();
    let Some(body) = rest.strip_prefix('(') else { return rest.to_string() };
    let Some((id, name)) = body.split_once(')') else { return rest.to_string() };
    let name = name.trim();
    if !name.is_empty() {
        names.insert(id.to_string(), name.to_string());
    }
    names.get(id).cloned().unwrap_or_else(|| format!("({id})"))
}

/// A dump's text read: a cost line after `calls=` is the call's inclusive
/// cost, which the callee's own lines already hold, so it is skipped.
pub fn parse_dump(text: &str) -> Dump {
    let (mut files, mut functions) = (Default::default(), Default::default());
    let mut dump = Dump::default();
    let (mut object_file, mut file, mut function, mut callee) =
        (String::new(), String::new(), String::new(), String::new());
    let mut skip_next = false;
    for line in text.lines() {
        let first = line.chars().next().unwrap_or(' ');
        if first.is_ascii_digit() || matches!(first, '+' | '-' | '*') {
            if core::mem::take(&mut skip_next) {
                continue;
            }
            let cost =
                line.split_whitespace().nth(1).and_then(|n| n.parse::<u64>().ok()).unwrap_or(0);
            *dump.files.entry(file.clone()).or_default() += cost;
            *dump.functions.entry((function.clone(), file.clone())).or_default() += cost;
            continue;
        }
        let Some((key, rest)) = line.split_once('=') else { continue };
        match key {
            "fl" => {
                object_file = workspace_file(&resolve(&mut files, rest)).to_string();
                file.clone_from(&object_file);
            }
            "fi" | "fe" => file = workspace_file(&resolve(&mut files, rest)).to_string(),
            "fn" => {
                function = resolve(&mut functions, rest);
                file.clone_from(&object_file);
            }
            "cfi" | "cfl" => drop(resolve(&mut files, rest)),
            "cfn" => callee = resolve(&mut functions, rest),
            "calls" => {
                let count = rest.split_whitespace().next().and_then(|n| n.parse::<u64>().ok());
                *dump.calls.entry(callee.clone()).or_default() += count.unwrap_or(0);
                skip_next = true;
            }
            _ => {}
        }
    }
    dump
}

/// A row's count a command: two dumps of its work at two run sizes,
/// differenced and divided by the commands between them.
#[derive(Default, Clone)]
pub struct Count {
    /// Every instruction but the taken-out files'.
    pub instructions: f64,
    pub taken_out: f64,
    pub files: std::collections::BTreeMap<String, f64>,
    pub functions: std::collections::BTreeMap<(String, String), f64>,
    pub calls: std::collections::BTreeMap<String, f64>,
}

fn per_command<K: Ord + Clone>(
    small: &std::collections::BTreeMap<K, u64>,
    large: &std::collections::BTreeMap<K, u64>,
    commands: f64,
) -> std::collections::BTreeMap<K, f64> {
    let keys: std::collections::BTreeSet<&K> = small.keys().chain(large.keys()).collect();
    let read = |map: &std::collections::BTreeMap<K, u64>, key: &K| {
        map.get(key).copied().unwrap_or(0) as f64
    };
    keys.into_iter()
        .map(|key| (key.clone(), (read(large, key) - read(small, key)) / commands))
        .collect()
}

pub fn count(small: &Dump, large: &Dump, commands: f64) -> Count {
    assert!(commands > 0.0, "a count over no command");
    let files = per_command(&small.files, &large.files, commands);
    let taken = |file: &str| COUNT_TAKEN_OUT.iter().any(|name| file.contains(name));
    let taken_out = files.iter().filter(|(file, _)| taken(file)).map(|(_, n)| n).sum();
    let instructions = files.iter().filter(|(file, _)| !taken(file)).map(|(_, n)| n).sum();
    Count {
        instructions,
        taken_out,
        functions: per_command(&small.functions, &large.functions, commands),
        calls: per_command(&small.calls, &large.calls, commands),
        files,
    }
}

/// Calls a command to the judged entry functions, by callee.
pub fn judged_calls(count: &Count) -> std::collections::BTreeMap<&str, f64> {
    count
        .calls
        .iter()
        .filter(|(callee, _)| judged_entry(callee))
        .map(|(c, n)| (c.as_str(), *n))
        .collect()
}

/// The guard's file and the store's root: a count's split names them, and
/// every other file past one instruction a command as a suspect.
pub const GUARD_FILE: &str = "crates/inf-server/src/plane/shared.rs";
pub const STORE_ROOT: &str = "crates/inf-store/";
pub const SUSPECT_OVER: f64 = 1.0;

/// `candidate` less `base` by source file: the guard's, the store's, and
/// each other file past `SUSPECT_OVER` a command.
pub fn split(candidate: &Count, base: &Count) -> (f64, f64, Vec<(String, f64)>) {
    let files: std::collections::BTreeSet<&String> =
        candidate.files.keys().chain(base.files.keys()).collect();
    let (mut guard, mut store, mut suspects) = (0.0, 0.0, Vec::new());
    for file in files {
        let difference = candidate.files.get(file).copied().unwrap_or(0.0)
            - base.files.get(file).copied().unwrap_or(0.0);
        if file == GUARD_FILE {
            guard += difference;
        } else if file.starts_with(STORE_ROOT) {
            store += difference;
        } else if difference.abs() > SUSPECT_OVER
            && !COUNT_TAKEN_OUT.iter().any(|name| file.contains(name))
        {
            suspects.push((file.clone(), difference));
        }
    }
    (guard, store, suspects)
}

/// The functions a count runs in the guard's file and the store's, each a
/// command or more: the claim names them as not compared with the server.
pub fn counted_functions(count: &Count) -> Vec<&str> {
    let mut names: Vec<&str> = count
        .functions
        .iter()
        .filter(|((_, file), n)| (file == GUARD_FILE || file.starts_with(STORE_ROOT)) && **n >= 1.0)
        .map(|((function, _), _)| function.as_str())
        .collect();
    names.sort_unstable();
    names.dedup();
    names
}

/// The `HOT_SYMBOLS` functions with the most instructions a command on
/// `rows`' counts, the most of either row, among the link's text symbols of
/// one address (`nm`'s listing): libc's and a name the link holds twice are
/// not the bench binary's one symbol.
pub fn hot<'a>(rows: &[&'a Count], nm: &str) -> Vec<&'a str> {
    let symbols = text_symbols(nm);
    let mut seen: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
    for (_, _, name) in &symbols {
        *seen.entry(name).or_default() += 1;
    }
    let mut most: std::collections::BTreeMap<&'a str, f64> = std::collections::BTreeMap::new();
    for row in rows {
        // A function's instructions over every file its lines come from.
        let mut own: std::collections::BTreeMap<&'a str, f64> = std::collections::BTreeMap::new();
        for ((function, _), n) in &row.functions {
            *own.entry(function.as_str()).or_default() += n;
        }
        for (function, n) in own {
            let at = most.entry(function).or_insert(0.0);
            *at = at.max(n);
        }
    }
    let mut ranked: Vec<(&'a str, f64)> =
        most.into_iter().filter(|(name, _)| seen.get(name) == Some(&1)).collect();
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(b.0)));
    ranked.into_iter().take(HOT_SYMBOLS).map(|(name, _)| name).collect()
}

// ---- A seeded row's verdict: every clause of the zero-index row, read
// together.

/// A row's lines, the bench's: its budget B and the clauses' resolutions.
pub struct RowLines {
    /// Instructions a command the candidate may run over the base (B).
    pub budget: f64,
    /// The count's resolution: `REJECT` past `budget` + this.
    pub count_resolution: f64,
    /// The count's A/A, the candidate's seed 1 counted twice: past this,
    /// `VOID`.
    pub count_aa_max: f64,
    /// Calls a command to a judged entry function over the base's.
    pub calls_over: f64,
    /// δ, a share of the base's median over its seeds.
    pub time_over: f64,
    /// The timing A/A's bound, a share of its two figures' mean.
    pub time_aa_max: f64,
}

/// One row's readings across a claim.
pub struct SeededRow<'a> {
    /// Each leg's figures by seed, in `LEGS`' order.
    pub figures: [&'a [f64]; 3],
    /// The same-binary A/A's two figures.
    pub aa: [f64; 2],
    /// Every run of the claim read turbo off at its start and its end.
    pub turbo_off: bool,
    /// The runs' liveness and each leg's placement, or why not.
    pub live: Result<(), String>,
    /// The count on the base, the candidate, the candidate again (its A/A)
    /// and the planted leg.
    pub counts: [&'a Count; 4],
    /// The planted leg's calls a command to its plant.
    pub plant_calls: f64,
}

/// One clause's reasons for each word a row can read.
#[derive(Default)]
pub struct Reasons {
    pub void: Vec<String>,
    pub vacuous: Vec<String>,
    pub reject: Vec<String>,
}

impl Reasons {
    /// Each word with its reasons, in the order a row reads them.
    pub fn by_word(&self) -> [(&'static str, &[String]); 3] {
        [("VOID", &self.void), ("VACUOUS", &self.vacuous), ("REJECT", &self.reject)]
    }
}

/// A row read: what makes it `VOID`, `VACUOUS` or `REJECT`, by the timed
/// runs and by the count apart, its planted leg's reds, and the figures it
/// prints.
#[derive(Default)]
pub struct Judged {
    /// The timed runs': their A/A and turbo reads (`VOID`), their liveness and
    /// placement (`VACUOUS`), the shift's bound past δ (`REJECT`).
    pub timed: Reasons,
    /// The count's own: its A/A (`VOID`), its plant's calls (`VACUOUS`), the
    /// count past B or a judged call past its line (`REJECT`).
    pub counted: Reasons,
    /// The planted leg against the candidate by the time clause alone.
    pub plant_time_red: bool,
    /// The planted leg against the base by the count alone.
    pub plant_count_red: bool,
    pub delta_ns: f64,
    pub time: Option<Shift>,
    pub plant_time: Option<Shift>,
    pub count_difference: f64,
}

/// The count's clause of `candidate` against `base`: its reasons to reject.
pub fn count_rejects(candidate: &Count, base: &Count, lines: &RowLines) -> Vec<String> {
    let mut reasons = Vec::new();
    let difference = candidate.instructions - base.instructions;
    if difference > lines.budget + lines.count_resolution {
        reasons.push(format!(
            "count {difference:+.2} over B {} + {}",
            lines.budget, lines.count_resolution
        ));
    }
    let (ours, theirs) = (judged_calls(candidate), judged_calls(base));
    for (callee, calls) in &ours {
        let over = calls - theirs.get(callee).copied().unwrap_or(0.0);
        if over > lines.calls_over {
            reasons.push(format!("calls to {callee} {over:+.4} a command over the base"));
        }
    }
    reasons
}

pub fn judge(row: &SeededRow, lines: &RowLines) -> Judged {
    let mut judged = Judged::default();
    let [base, candidate, plant] = row.figures;
    let aa = aa(row.aa[0], row.aa[1], lines.time_aa_max);
    if !aa.steady {
        judged.timed.void.push(format!("time A/A {:.4} of its mean", aa.share));
    }
    if !row.turbo_off {
        judged.timed.void.push("a run read turbo on, or no read".to_string());
    }
    let [base_count, candidate_count, again, plant_count] = row.counts;
    let count_aa = (candidate_count.instructions - again.instructions).abs();
    if count_aa > lines.count_aa_max {
        judged.counted.void.push(format!("count A/A {count_aa:.3} a command"));
    }
    if let Err(why) = &row.live {
        judged.timed.vacuous.push(why.clone());
    }
    if (row.plant_calls - 1.0).abs() > lines.calls_over {
        judged
            .counted
            .vacuous
            .push(format!("the planted count holds its plant {:.4} a command", row.plant_calls));
    }
    judged.delta_ns = lines.time_over * median_of(base);
    let time = shift(candidate, base);
    if time.lower > judged.delta_ns {
        judged
            .timed
            .reject
            .push(format!("time: lower bound {:.3} ns past δ {:.3}", time.lower, judged.delta_ns));
    }
    judged.count_difference = candidate_count.instructions - base_count.instructions;
    judged.counted.reject.extend(count_rejects(candidate_count, base_count, lines));
    let plant_time = shift(plant, candidate);
    judged.plant_time_red = plant_time.lower > judged.delta_ns;
    judged.plant_count_red = !count_rejects(plant_count, base_count, lines).is_empty();
    (judged.time, judged.plant_time) = (Some(time), Some(plant_time));
    judged
}

/// Each row's word. The count's first: `REJECT` when the count rejects and
/// its own clauses hold (its A/A, its plant's calls, the planted leg red by
/// count on every row), whatever the time reads. Else `VOID` on every row when
/// a planted leg fails to reject on any (the instrument could not see), else
/// the row's `VOID`, `VACUOUS`, `REJECT` or `PASS`, either clause's.
pub fn words(rows: &[Judged]) -> Vec<&'static str> {
    let count_sees = rows.iter().all(|row| row.plant_count_red);
    let blind = !count_sees || rows.iter().any(|row| !row.plant_time_red);
    let word = |row: &Judged| {
        let (timed, counted) = (&row.timed, &row.counted);
        let count_holds = count_sees && counted.void.is_empty() && counted.vacuous.is_empty();
        if count_holds && !counted.reject.is_empty() {
            "REJECT"
        } else if blind || !timed.void.is_empty() || !counted.void.is_empty() {
            "VOID"
        } else if !timed.vacuous.is_empty() || !counted.vacuous.is_empty() {
            "VACUOUS"
        } else if !timed.reject.is_empty() {
            "REJECT"
        } else {
            "PASS"
        }
    };
    rows.iter().map(word).collect()
}

// ---- Sizing, the instrument's first run: the plant's steps.

/// The plant's shift on the sizing run reaches this many δ, where every
/// modelled shape of placement rejects in 99.9 % or more.
pub const SIZING_FACTOR: f64 = 2.5;

/// The least step whose shift, its median less the plant-off median,
/// reaches `SIZING_FACTOR` δ on every sized row, δ being `time_over` of
/// that row's plant-off median; `None` (`VOID`) when no step does. `off` is
/// each row's plant-off median; `steps`, in ascending order, each step's.
pub fn size<'a>(off: &[f64], steps: &[(&'a str, Vec<f64>)], time_over: f64) -> Option<&'a str> {
    let reaches = |medians: &Vec<f64>| {
        medians.len() == off.len()
            && medians.iter().zip(off).all(|(m, o)| m - o >= SIZING_FACTOR * time_over * o)
    };
    steps.iter().find(|(_, medians)| reaches(medians)).map(|(step, _)| *step)
}

// ---- A seeded run as the runner writes it: its `# link` and `# plain`
// heads (`link`'s facts), then the binary's output, whose own head
// `# <bench> leg=… no_turbo=…` names the leg it was built as.

/// A claim's run is refused, and no verdict printed over it.
pub fn refused(why: &str) -> ! {
    panic!("verdict refused: {why}")
}

/// A `# link`/`# plain` head's facts, as `link` prints them.
pub fn read_link(fields: &[(&str, &str)]) -> Result<Link, String> {
    let hex = |key| {
        let value = head_field(fields, key)?;
        u64::from_str_radix(value, 16).map_err(|_| format!("{key}={value}: not hex"))
    };
    let addresses = head_field(fields, "addresses")?.split(',');
    let addresses = addresses.map(|a| a.parse().map_err(|_| format!("address {a}")));
    Ok(Link {
        order: hex("order")?,
        code: hex("code")?,
        addresses: addresses.collect::<Result<_, _>>()?,
    })
}

/// One seeded run: its leg and seed, its link's facts and its leg's plain
/// link's, its rows, and whether it read turbo off at its start and end.
pub struct SeededRun {
    /// Its place, `Seeded` until [`slotted`] reads the claim's order.
    pub slot: Slot,
    pub leg: String,
    pub seed: usize,
    /// The pass and the tax its head names; row 4's runs, of one pass, name
    /// none (0, `None`).
    pub pass: usize,
    pub tax: Option<bool>,
    pub link: Link,
    pub plain: Link,
    pub run: Run,
    pub turbo_off: bool,
}

impl SeededRun {
    fn words(&self) -> String {
        let tax = tax_word(self.tax);
        format!("leg={} seed={} pass={} tax={tax}", self.leg, self.seed, self.pass)
    }
}

/// A run's heads and the binary's lines under them: the leg the runner's
/// `# link` and `# plain` heads name is the one the binary (`# <bench>`)
/// printed, or the run is refused (a head written over another leg's binary).
pub fn seeded_run(path: &str, bench: &str) -> SeededRun {
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| refused(&format!("{path}: {e}")));
    let head = |tag| head(&text, tag, path).unwrap_or_else(|why| refused(&why));
    let (link, plain, binary) = (head("link"), head("plain"), head(bench));
    let field = |fields: &[(&'_ str, &'_ str)], key| -> String {
        let value = head_field(fields, key);
        value.unwrap_or_else(|why| refused(&format!("{path}: {why}"))).to_string()
    };
    let leg = field(&binary, "leg");
    for (tag, named) in [("link", field(&link, "leg")), ("plain", field(&plain, "leg"))] {
        if named != leg {
            refused(&format!("{path}: its `# {tag}` head names leg {named}, its binary {leg}"));
        }
    }
    let seed = field(&link, "seed").parse().unwrap_or_else(|_| refused(&format!("{path}: seed")));
    let pass = head_field(&link, "pass").unwrap_or("0");
    let pass = pass.parse().unwrap_or_else(|_| refused(&format!("{path}: pass={pass}")));
    let tax = match head_field(&link, "tax").unwrap_or("-") {
        "on" => Some(true),
        "off" => Some(false),
        "-" => None,
        other => refused(&format!("{path}: tax={other}")),
    };
    let facts = |fields| read_link(fields).unwrap_or_else(|why| refused(&format!("{path}: {why}")));
    let run = Run::parse(path, &text);
    let end = run.get("run_end", "no_turbo").unwrap_or("unknown").to_string();
    SeededRun {
        slot: Slot::Seeded,
        turbo_off: turbo_off(&field(&binary, "no_turbo"), &end),
        leg,
        seed,
        pass,
        tax,
        link: facts(&link),
        plain: facts(&plain),
        run,
    }
}

/// A leg's seeded runs, seeds 1 to `SEEDS`, in seed order: a two-pass
/// claim's in its first pass.
pub fn on_leg<'a>(runs: &'a [SeededRun], leg: &str) -> Vec<&'a SeededRun> {
    runs.iter()
        .filter(|run| run.slot == Slot::Seeded && run.leg == leg && run.pass < PASSES)
        .collect()
}

/// A leg's seeded runs in `pass`, in seed order.
pub fn on_pass<'a>(runs: &'a [SeededRun], leg: &str, pass: usize) -> Vec<&'a SeededRun> {
    runs.iter()
        .filter(|run| run.slot == Slot::Seeded && run.leg == leg && run.pass == pass)
        .collect()
}

/// A leg's placement liveness: one plain link in every run, the A/A's or the
/// warm-up's link its seed 1's, a second pass's the first's, and the seeds'
/// links against the plain one.
pub fn leg_placement(runs: &[SeededRun], leg: &str) -> Result<(), String> {
    let seeds = on_leg(runs, leg);
    let plain = &seeds[0].plain;
    if seeds.iter().any(|run| &run.plain != plain) {
        return Err(format!("{leg}: its runs name two plain links"));
    }
    let mut same_binary = runs.iter().filter(|run| run.slot != Slot::Seeded);
    if leg == "candidate" && same_binary.any(|run| run.link != seeds[0].link) {
        return Err("a control's or the warm-up's link is not the candidate's seed 1".to_string());
    }
    let again = on_pass(runs, leg, PASSES);
    if let Some(at) = seeds
        .iter()
        .zip(&again)
        .position(|(first, second)| first.link != second.link || first.plain != second.plain)
    {
        return Err(format!("{leg}: seed {}'s second run is of another link", at + 1));
    }
    let links: Vec<Link> = seeds.iter().map(|run| run.link.clone()).collect();
    placement(plain, &links).map_err(|why| format!("{leg}: {why}"))
}

// ---- The seeded timing reading (the admit's rows, D15's Δ, the `RENAME`;
// ADR-0262): a row's figure on each leg's links, every link run in two
// passes. The verdict, its control, its plant and the offset of two builds
// are read by one estimator, the shift of 16 figures against 16. No count
// clause.

/// How a judged row reads the candidate's shift over the base.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Line {
    /// A change's saving (D1.3): `MERGED` where the upper bound is under zero
    /// by more than the margin, `REJECTED` where the lower bound is past
    /// zero, else `UNRESOLVED`. The margin (D3.4) is the larger of this
    /// claim's own build offset and `offset_on_file`, the widest read on the
    /// row: one draw may come out near zero, so none is a margin alone.
    Saving { offset_on_file: f64 },
    /// A guard (D1.4): `REJECTED` where the lower bound is past zero, `HOLDS`
    /// where neither it nor the upper bound past δ is, else `UNRESOLVED`.
    Guard,
    /// A budget in ns, read on the merged tree (D2.2): `HELD` where the upper
    /// bound is not past it, `LOST` where the lower bound is, else
    /// `UNRESOLVED`.
    Ceiling(f64),
    /// `REJECT` where the lower bound is past δ, else `PASS`.
    Delta,
    /// Two cfgs of one commit (the size where tier 2 begins): `MERGED` where
    /// the candidate wins, `REJECTED` where it loses, else `UNRESOLVED`.
    Size,
}

/// The planted leg's figures by seed and what they must read, else the claim
/// is `VOID`.
#[derive(Clone, Copy, Debug)]
pub enum Plant<'a> {
    /// A sized cost, one build on the candidate's links (D3.3): with it less
    /// without it, the lower bound past δ.
    Sized { on: &'a [f64], off: &'a [f64] },
    /// The change undone on the candidate (D3.5), its two passes: over the
    /// base, the upper bound not under zero.
    Undone([&'a [f64]; PASSES]),
}

/// One judged row of a seeded timing claim.
pub struct TimedRow<'a> {
    /// A leg's figures by seed, one slice a pass.
    pub base: [&'a [f64]; PASSES],
    pub candidate: [&'a [f64]; PASSES],
    /// The planted leg's, if the claim judges it on this row.
    pub plant: Option<Plant<'a>>,
    /// δ, a share of the base's median over its seeds.
    pub time_over: f64,
    pub line: Line,
    /// The rows whose bounds are read as one family, this one among them: 1
    /// for a row read alone.
    pub family: usize,
    /// The control's rank: `control_rank` of the claim's judged rows.
    pub control_rank: usize,
}

/// A link's figure: the mean of its two runs (D3.1).
pub fn mean_of(passes: [&[f64]; PASSES]) -> Vec<f64> {
    let [first, second] = passes;
    assert_eq!(first.len(), second.len(), "each link runs in both passes");
    first.iter().zip(second).map(|(a, b)| (a + b) / 2.0).collect()
}

/// The control's rank (D3.2): of `rows` judged rows, the base's and the
/// candidate's intervals, two bounds each, read as one family, so a sound
/// claim is `VOID` by its control once in 20.
pub fn control_rank(rows: usize) -> usize {
    family_lower_rank(rows * 2 * 2)
}

/// One leg read against itself (D3.2): the second pass less the first.
pub struct Control {
    /// The bounds at the control's rank.
    pub shift: Shift,
    /// The spread budget's figure (ADR-0262 D3.2, A1): the farther from zero of
    /// the bounds of that shift read link by link, at the verdict's level.
    pub spread_ns: f64,
    /// Whether the interval leaves zero out: the box moved between the passes.
    pub moved: bool,
    /// Whether that figure is past δ: one link's two runs differ by more than
    /// a claim is asked to resolve. How far apart the links lie voids nothing:
    /// it is in the verdict's own bounds.
    pub wide: bool,
}

pub fn control(
    passes: [&[f64]; PASSES],
    delta_ns: f64,
    (control_rank, paired_rank): (usize, usize),
) -> Control {
    let [first, second] = passes;
    let shift = shift_at(second, first, control_rank);
    let by_link = paired_shift_at(second, first, paired_rank);
    let spread_ns = by_link.lower.abs().max(by_link.upper.abs());
    let moved = shift.lower > 0.0 || shift.upper < 0.0;
    Control { shift, spread_ns, moved, wide: spread_ns > delta_ns }
}

/// A row read: its line's word, its two controls, the shifts, whether its
/// plant saw, and the offset of two builds that do equal work.
pub struct TimedJudged {
    pub word: &'static str,
    pub delta_ns: f64,
    pub shift: Shift,
    /// The base's and the candidate's.
    pub controls: [Control; 2],
    pub plant: Option<Shift>,
    pub plant_sees: bool,
    /// D3.4: a sized plant's build without its tax less the candidate, or a
    /// fixed plant less the base.
    pub offset: Option<Shift>,
    /// What a saving's upper bound must clear; 0 on any other line.
    pub margin_ns: f64,
}

/// The line's word over a shift, `margin_ns` a saving's alone.
pub fn line_word(line: Line, shift: &Shift, delta_ns: f64, margin_ns: f64) -> &'static str {
    match line {
        Line::Saving { .. } if shift.upper < -margin_ns => "MERGED",
        Line::Size if shift.upper < 0.0 => "MERGED",
        Line::Saving { .. } | Line::Size if shift.lower > 0.0 => "REJECTED",
        Line::Guard if shift.lower > 0.0 => "REJECTED",
        Line::Guard if shift.upper <= delta_ns => "HOLDS",
        Line::Ceiling(ns) if shift.lower > ns => "LOST",
        Line::Ceiling(ns) if shift.upper <= ns => "HELD",
        Line::Saving { .. } | Line::Size | Line::Guard | Line::Ceiling(_) => "UNRESOLVED",
        Line::Delta if shift.lower > delta_ns => "REJECT",
        Line::Delta => "PASS",
    }
}

pub fn judge_timed(row: &TimedRow) -> TimedJudged {
    let (base, candidate) = (mean_of(row.base), mean_of(row.candidate));
    let delta_ns = row.time_over * median_of(&base);
    let lower_rank = family_lower_rank(row.family);
    let ranks = (row.control_rank, paired_lower_rank(row.family));
    let controls = [row.base, row.candidate].map(|leg| control(leg, delta_ns, ranks));
    let over = |figures: &[f64], than: &[f64]| shift_at(figures, than, lower_rank);
    let (plant, plant_sees, offset) = match row.plant {
        None => (None, true, None),
        Some(Plant::Sized { on, off }) => {
            let tax = over(on, off);
            let sees = tax.lower > delta_ns;
            (Some(tax), sees, Some(over(off, &candidate)))
        }
        Some(Plant::Undone(passes)) => {
            let undone = over(&mean_of(passes), &base);
            let sees = undone.upper >= 0.0;
            (Some(undone), sees, Some(over(&mean_of(passes), &base)))
        }
    };
    let margin_ns = match row.line {
        Line::Saving { offset_on_file } => {
            offset.as_ref().map_or(offset_on_file, |at| at.estimate.abs().max(offset_on_file))
        }
        Line::Guard | Line::Ceiling(_) | Line::Delta | Line::Size => 0.0,
    };
    let shift = over(&candidate, &base);
    TimedJudged {
        word: line_word(row.line, &shift, delta_ns, margin_ns),
        delta_ns,
        shift,
        controls,
        plant,
        plant_sees,
        offset,
        margin_ns,
    }
}

/// What makes a claim `VOID`, in the order it is named (D4): the box and the
/// control are read whole once more, a plant goes back to its sizing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Void {
    Box,
    Control,
    Plant,
    /// The negative control's candidate wins (`side`).
    Negative,
}

impl Void {
    pub fn word(self) -> &'static str {
        match self {
            Void::Box => "box",
            Void::Control => "control",
            Void::Plant => "plant",
            Void::Negative => "negative",
        }
    }
}

/// The reasons the timed rows give for `VOID`: a run that read turbo on, a
/// control that moved or is wide, a planted leg that does not see.
pub fn timed_voids(rows: &[TimedJudged], turbo_off: bool) -> Vec<(Void, String)> {
    let mut voids = Vec::new();
    if !turbo_off {
        voids.push((Void::Box, "a run read turbo on, or no read".to_string()));
    }
    for (at, row) in rows.iter().enumerate() {
        for (leg, control) in LEGS.iter().zip(&row.controls) {
            if control.moved {
                voids.push((
                    Void::Control,
                    format!(
                        "row {at}: the {leg}'s second pass less its first leaves zero out, \
                         {:.3} to {:.3} ns",
                        control.shift.lower, control.shift.upper
                    ),
                ));
            }
            if control.wide {
                voids.push((
                    Void::Control,
                    format!(
                        "row {at}: link by link the {leg}'s two passes are up to {:.3} ns apart, \
                         past δ {:.3}",
                        control.spread_ns, row.delta_ns
                    ),
                ));
            }
        }
        if !row.plant_sees {
            voids.push((Void::Plant, format!("row {at}: the planted leg does not see")));
        }
    }
    voids
}

/// The claim's words, a row each: `VOID` on every row for any of `voids`;
/// else `VACUOUS` on every row when a liveness clause failed; else each row's
/// line word.
pub fn timed_words(
    rows: &[TimedJudged],
    voids: &[(Void, String)],
    live: &Result<(), String>,
) -> Vec<&'static str> {
    let word = if !voids.is_empty() {
        Some("VOID")
    } else if live.is_err() {
        Some("VACUOUS")
    } else {
        None
    };
    rows.iter().map(|row| word.unwrap_or(row.word)).collect()
}

/// The fifth and the twelfth of 16 links: the one-sided 95 % bounds of their
/// median (P(U ≤ 4) = 0.038 of a binomial of 16 at one half).
pub const MEDIAN_LOWER_LINK: usize = 5;
pub const MEDIAN_UPPER_LINK: usize = 12;

/// A budget on the candidate's own figure, S04's 600 ns: read on the merged
/// tree with its row's ceiling (D2.2), or not to be crossed by a change
/// (D2.4).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Budget {
    Held(f64),
    Crossed(f64),
}

/// The `at`th smallest of a leg's figures, from 1.
pub fn link_at(figures: &[f64], at: usize) -> f64 {
    assert_eq!(figures.len(), SEEDS, "a leg's figures are its links'");
    let mut sorted = figures.to_vec();
    sorted.sort_by(f64::total_cmp);
    sorted[at - 1]
}

/// The budget's word over the two legs' figures: `LOST` where the median's
/// lower bound is past it and `HELD` where its upper bound is not, else
/// `UNRESOLVED`; a change that takes the median from within it to past it is
/// `REJECTED`, any other `HOLDS`.
pub fn budget_word(budget: Budget, base: &[f64], candidate: &[f64]) -> &'static str {
    match budget {
        Budget::Held(ns) if link_at(candidate, MEDIAN_LOWER_LINK) > ns => "LOST",
        Budget::Held(ns) if link_at(candidate, MEDIAN_UPPER_LINK) <= ns => "HELD",
        Budget::Held(_) => "UNRESOLVED",
        Budget::Crossed(ns) if median_of(base) <= ns && median_of(candidate) > ns => "REJECTED",
        Budget::Crossed(_) => "HOLDS",
    }
}

/// The claim's own word over its rows' and its budget's: a red one first,
/// then `UNRESOLVED`, since neither merges nor holds; then `MERGED` where a
/// saving merged, every guard holding; then the budget's `HELD` or a guard's
/// `HOLDS`; else `PASS`.
pub fn claim_word(words: &[&'static str]) -> &'static str {
    const ORDER: [&str; 9] =
        ["VOID", "VACUOUS", "LOST", "REJECT", "REJECTED", "UNRESOLVED", "MERGED", "HELD", "HOLDS"];
    ORDER.into_iter().find(|word| words.contains(word)).unwrap_or("PASS")
}
