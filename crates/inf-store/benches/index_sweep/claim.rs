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
