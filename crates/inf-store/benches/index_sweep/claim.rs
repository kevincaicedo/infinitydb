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
        Run { path: path.to_string(), rows }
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

/// Two runs of one binary: their difference, its share of their mean, and
/// whether it is within `max` of that mean.
pub struct Aa {
    pub difference: f64,
    pub share: f64,
    pub steady: bool,
}

pub fn aa(first: f64, second: f64, max: f64) -> Aa {
    let (difference, mean) = ((first - second).abs(), (first + second) / 2.0);
    Aa { difference, share: difference / mean, steady: difference <= max * mean }
}

/// A claim's runs: the A/A's two, then each leg's three, by their `leg=`.
pub struct Claim<'a> {
    pub aa: [&'a Run; 2],
    pub base: Vec<&'a Run>,
    pub candidate: Vec<&'a Run>,
}

impl<'a> Claim<'a> {
    /// The claim on `row`; a set of runs that is not one is refused, and the
    /// combiner prints no verdict.
    pub fn of(runs: &'a [Run], row: &str, same: &[&str]) -> Claim<'a> {
        Claim::try_of(runs, row, same).unwrap_or_else(|why| panic!("verdict refused: {why}"))
    }

    /// The claim on `row`, or why the runs are not one: in argument order the
    /// candidate twice (the A/A), then six runs alternating base and
    /// candidate, three each; and every run's `same` fields (the workload's
    /// counts and `cpus`) equal to the first run's.
    pub fn try_of(runs: &'a [Run], row: &str, same: &[&str]) -> Result<Claim<'a>, String> {
        let [first, second, rest @ ..] = runs else {
            return Err(format!("{} runs: two A/A runs, then six", runs.len()));
        };
        if rest.len() != 6 {
            return Err(format!("{} runs: two A/A runs, then six", runs.len()));
        }
        let legs = runs.iter().map(|run| run.get(row, "leg")).collect::<Result<Vec<_>, _>>()?;
        if legs[..2] != ["candidate", "candidate"] {
            return Err(format!("row={row}: the A/A is the candidate's, read {:?}", &legs[..2]));
        }
        let alternate = legs[2..].windows(2).all(|pair| pair[0] != pair[1]);
        if !alternate || legs[2..].iter().any(|leg| !["base", "candidate"].contains(leg)) {
            return Err(format!(
                "row={row}: the six runs alternate base and candidate, read {:?}",
                &legs[2..]
            ));
        }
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
        let on = |leg: &str| -> Vec<&Run> {
            rest.iter().filter(|run| run.field(row, "leg") == leg).collect()
        };
        Ok(Claim { aa: [first, second], base: on("base"), candidate: on("candidate") })
    }

    pub fn all(&self) -> impl Iterator<Item = &&'a Run> {
        self.aa.iter().chain(&self.base).chain(&self.candidate)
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

    pub fn tag(&self, row: &str) -> &'static str {
        if self.all().any(|run| run.smoke(row)) { " smoke" } else { "" }
    }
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

/// Two legs' figures, `SEEDS` each: the Hodges–Lehmann shift of the first
/// less the second (the median of every pairwise difference) and its
/// one-sided 95 % lower bound.
pub struct Shift {
    pub estimate: f64,
    pub lower: f64,
}

pub fn shift(first: &[f64], second: &[f64]) -> Shift {
    assert_eq!((first.len(), second.len()), (SEEDS, SEEDS), "a leg's figures are its links'");
    let mut differences: Vec<f64> =
        first.iter().flat_map(|a| second.iter().map(move |b| a - b)).collect();
    differences.sort_by(f64::total_cmp);
    let middle = differences.len() / 2;
    let estimate = (differences[middle - 1] + differences[middle]) / 2.0;
    Shift { estimate, lower: differences[SHIFT_LOWER_RANK - 1] }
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

/// A claim's runs in order: the candidate's seed 1 twice (the same-binary
/// A/A), then seed by seed the three legs, rotated by one each seed so each
/// leg runs first, second and third alike.
pub fn claim_order() -> Vec<(&'static str, usize)> {
    let mut order = vec![("candidate", 1), ("candidate", 1)];
    for seed in 1..=SEEDS {
        let first = (seed - 1) % LEGS.len();
        order.extend((0..LEGS.len()).map(|at| (LEGS[(first + at) % LEGS.len()], seed)));
    }
    order
}

/// The sizing run's plant steps (`off`: the plant built in and not run).
pub const SIZING_STEPS: [&str; 6] = ["off", "0", "4", "8", "16", "24"];
pub const SIZING_RUNS_A_STEP: usize = 3;

/// The sizing run's order: every step once a round, each round the last
/// rotated by one.
pub fn sizing_order() -> Vec<&'static str> {
    let count = SIZING_STEPS.len();
    (0..SIZING_RUNS_A_STEP)
        .flat_map(|round| (0..count).map(move |at| SIZING_STEPS[(round + at) % count]))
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
