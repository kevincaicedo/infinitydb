//! The claim's reading, one home for every falsifier bench that judges two
//! legs: a run prints `row=<name>` lines of `key=value` fields (a bare word,
//! `smoke`, a field with no value); a claim is the candidate's two runs, the
//! same-binary A/A, then three runs of each leg in turn, told apart by their
//! `leg=` field. A row's figure on a leg is the median of its three.

/// One run's `row=` lines, each `row=<name>` and its `key=value` fields.
pub struct Run {
    path: String,
    rows: Vec<(String, Vec<(String, String)>)>,
}

impl Run {
    pub fn read(path: &str) -> Run {
        let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{path}: {e}"));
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
        let fields = self.rows.iter().rev().find(|(name, _)| name == row);
        let fields = fields.unwrap_or_else(|| panic!("{}: no row={row}", self.path));
        let value = fields.1.iter().find(|(k, _)| k == key);
        value.unwrap_or_else(|| panic!("{}: row={row} has no {key}", self.path)).1.as_str()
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

/// The A/A's difference and whether it is within `max` of its mean.
pub fn aa(first: f64, second: f64, max: f64) -> (f64, bool) {
    let difference = (first - second).abs();
    (difference, difference <= max * (first + second) / 2.0)
}

/// A claim's runs: the A/A's two, then each leg's three, by their `leg=`.
pub struct Claim<'a> {
    pub aa: [&'a Run; 2],
    pub base: Vec<&'a Run>,
    pub candidate: Vec<&'a Run>,
}

impl<'a> Claim<'a> {
    pub fn of(runs: &'a [Run], row: &str) -> Claim<'a> {
        let [first, second, rest @ ..] = runs else { panic!("verdict: two A/A runs, then six") };
        let on = |leg: &str| -> Vec<&Run> {
            rest.iter().filter(|run| run.field(row, "leg") == leg).collect()
        };
        let claim = Claim { aa: [first, second], base: on("base"), candidate: on("candidate") };
        assert_eq!(first.field(row, "leg"), "candidate", "the A/A is the candidate's");
        assert_eq!(second.field(row, "leg"), "candidate", "the A/A is the candidate's");
        assert_eq!(claim.base.len(), 3, "three base runs");
        assert_eq!(claim.candidate.len(), 3, "three candidate runs");
        claim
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
