//! The retained account's DST oracle (DRR REPLY-BYTES-oracle §1.7): the
//! port of the model's `Oracle` (`oracle`), its trace reader (`trace`), and
//! the replay that holds the port to the model on the checked-in fixtures.
//!
//! The fixtures (`bins/inf-sim/fixtures/retained/`) are the model's
//! `sweep.py trace` at `b7298255`: `plain-<config>` is each configuration at
//! seed 0 and the model's step count; `<letter>-<plant>` is each plant of
//! `PLANT_PROPERTY` at its least seed red on its letter, in that plant's
//! configuration, cut to the fewest steps still red on it.

pub(crate) mod adapter;
pub(crate) mod oracle;
#[cfg(test)]
pub(crate) mod trace;

#[cfg(test)]
use oracle::{Letter, Oracle, Seen};
#[cfg(test)]
use trace::Trace;

#[cfg(test)]
/// The first place the port disagrees with a trace, or `None` (the model's
/// `sweep.replay`): each step's violations by letter and step, the drain's,
/// the engagement counts and the verdict. A violation's text is the
/// oracle's prose, not compared: FB14's resolution is one step, one letter.
pub(crate) fn replay(trace: &Trace) -> Option<String> {
    let mut oracle = Oracle::new(trace.config);
    let mut seen = Seen { counts: [Some(0); 5], queue: Vec::new() };
    for step in &trace.steps {
        let before = oracle.violations.len();
        oracle.begin(step.command.clone());
        oracle.observe(&step.effects);
        seen = step.seen.clone();
        oracle.end(Some(&seen));
        let ours = letters(&oracle.violations[before..]);
        if oracle.tick() != step.tick || ours != sorted(&step.found) {
            return Some(format!(
                "step {}: port {ours:?} against model {:?}",
                step.tick, step.found
            ));
        }
    }
    let before = oracle.violations.len();
    oracle.drained(&seen);
    let ours = letters(&oracle.violations[before..]);
    if ours != sorted(&trace.drained) {
        return Some(format!("drained: port {ours:?} against model {:?}", trace.drained));
    }
    let engaged = oracle.engaged();
    if engaged != trace.engaged {
        let differ: Vec<_> = engaged
            .iter()
            .filter(|(k, n)| trace.engaged.get(*k) != Some(n))
            .chain(trace.engaged.iter().filter(|(k, n)| engaged.get(*k) != Some(n)))
            .collect();
        return Some(format!("engaged: {differ:?}"));
    }
    let mut red: Vec<Letter> = oracle.violations.iter().map(|v| v.0).collect();
    red.sort_unstable();
    red.dedup();
    let red = if red.is_empty() { None } else { Some(red) };
    (red != trace.red).then(|| format!("verdict {red:?} against {:?}", trace.red))
}

#[cfg(test)]
fn letters(found: &[oracle::Violation]) -> Vec<(Letter, i64)> {
    sorted(&found.iter().map(|(letter, tick, _)| (*letter, *tick)).collect::<Vec<_>>())
}

#[cfg(test)]
fn sorted(found: &[(Letter, i64)]) -> Vec<(Letter, i64)> {
    let mut found = found.to_vec();
    found.sort_unstable();
    found
}

#[cfg(test)]
mod tests;
