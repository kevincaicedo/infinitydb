//! What a user who never makes a tiered namespace pays in memory, beside the
//! baseline (ADR-0271 D2): what a load adds, the same with an expiry on every
//! key, the same at the ten million keys of milestone 0's memory row, and at
//! rest what no decision names. The node's whole memory at rest is `gate-run
//! m1`'s idle RSS row's; no reading here is the node's peak.
//!
//! Estimator: one node at a time in [`LEG_ORDER`], three boots an arm. A boot
//! is read [`SETTLE`] after the first `+PONG` (its rest) and [`SETTLE`] after
//! its load, with `DBSIZE` at the load's count. A load's bytes are `VmRSS`'s
//! rise; a rest is compared without the program file's pages, which the page
//! cache maps as it likes. A row is the tip's median less the baseline's, over
//! the baseline's, in per cent. Resolution: 1 % of a load's measure is 1.9 B a
//! key at a million keys and 1.1 at ten million. Control: an arm's three
//! readings span at most [`CONTROL_PCT`] of the same measure. Plant: one boot
//! more a row, on the tip, whose known bytes the row must read over the
//! milestone sweep's bar. A row whose control or plant fails stays unset, which
//! fails the run: an unset gate is a STOP.

use std::time::{Duration, SystemTime};

use crate::gaterun::{Measurements, ProcSample, ServerGuard, median, spawn_serving};
use crate::gates::Gate;
use crate::idle_resident::{Arm, LEG_ORDER};
use crate::load::{LoadSpec, run_checked as run_load};
use crate::m1rows::{EMPTY_NODE_CELLS, RECEIVE_BUFFER_BYTES, RECEIVE_BUFFERS_DEFAULT};
use crate::node::NodeBinary;
use crate::resident_delta::{Host, NoVerdictReason, RISE, preflight};
use crate::resp::{connect, request};

/// What a cell reserves at boot by a decision made since the baseline, bytes at
/// 4 cells: the task slots, the gate's holders, the wait pool and its entries
/// (ADR-0233 D8), the reply hold table, the streams' tables and the fabric
/// drain's rooms (ADR-0229 D9). The bill's test in `inf-server` computes it from
/// the strides and refuses another figure here, so it moves with them alone.
const NAMED_RESERVES_BYTES_CELL: u64 = 16_150_064;

/// What a load writes: `SET`s, one a key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Shape {
    keys: u64,
    expiry: bool,
}

const PLAIN: Shape = Shape { keys: 1_000_000, expiry: false };
const EXPIRY: Shape = Shape { expiry: true, ..PLAIN };
/// Milestone 0's memory row's own data, which the exit's sweep read beside the
/// baseline as a rounded multiple of Redis: a table's next sizes.
const M0: Shape = Shape { keys: 10_000_000, ..PLAIN };
/// The loads a run takes, one leg each; a row reads the leg of its own shape.
const SHAPES: [Shape; 3] = [PLAIN, EXPIRY, M0];

const VALUE_BYTES: usize = 64;
/// How far off an expiry lies: no key ends inside a leg.
const EXPIRY_AHEAD: Duration = Duration::from_secs(3_600);
/// The pause before each reading: after the first `+PONG`, and after a load.
const SETTLE: Duration = Duration::from_secs(1);

/// The most one arm's three readings may span, per cent of the row's measure.
const CONTROL_PCT: f64 = 0.5;
/// What a plant must read over, whatever the row's own bar: the milestone
/// sweep judges each of these rows at 5 %, so a plant under it proves nothing.
const PLANT_OVER_PCT: f64 = 5.0;
/// The load rows' plant: values of 96 B for 64.
const PLANT_VALUE_BYTES: usize = 96;
/// The rest row's plant: receive buffers a cell past the default, 4 MiB a node
/// that no decision names.
const PLANT_BUFFERS: u64 = RECEIVE_BUFFERS_DEFAULT + 256;

/// The four rows, one table: every per-row decision is a column here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Row {
    Load,
    LoadExpiry,
    LoadM0,
    Rest,
}

impl Row {
    const ALL: [Row; 4] = [Row::Load, Row::LoadExpiry, Row::LoadM0, Row::Rest];

    /// The load the row's boots took; at rest, the first leg's.
    fn shape(self) -> Shape {
        match self {
            Row::Load | Row::Rest => PLAIN,
            Row::LoadExpiry => EXPIRY,
            Row::LoadM0 => M0,
        }
    }

    /// The measurement key the row's `source` names in `m4-gates.toml`.
    fn key(self) -> &'static str {
        match self {
            Row::Load => "ab:degenerate_rss_load_delta_pct",
            Row::LoadExpiry => "ab:degenerate_rss_expiry_delta_pct",
            Row::LoadM0 => "ab:degenerate_rss_10m_delta_pct",
            Row::Rest => "ab:degenerate_rss_rest_delta_pct",
        }
    }

    /// The bytes compared: what the load added, or the node's own at rest.
    fn compared(self, boot: &Boot) -> f64 {
        match self {
            Row::Load | Row::LoadExpiry | Row::LoadM0 => boot.loaded as f64 - boot.rest as f64,
            Row::Rest => boot.rest_own as f64,
        }
    }

    /// The bytes a per cent is of: the baseline after the load, or at rest.
    fn whole(self, boot: &Boot) -> f64 {
        match self {
            Row::Load | Row::LoadExpiry | Row::LoadM0 => boot.loaded as f64,
            Row::Rest => boot.rest_own as f64,
        }
    }

    /// The tip's bytes a decision names, taken off before the comparison.
    fn named_bytes(self) -> f64 {
        match self {
            Row::Load | Row::LoadExpiry | Row::LoadM0 => 0.0,
            Row::Rest => (NAMED_RESERVES_BYTES_CELL * u64::from(EMPTY_NODE_CELLS)) as f64,
        }
    }

    /// The bytes the row's plant adds to a node.
    fn plant_bytes(self) -> f64 {
        match self {
            Row::Load | Row::LoadExpiry | Row::LoadM0 => {
                (self.shape().keys * (PLANT_VALUE_BYTES - VALUE_BYTES) as u64) as f64
            }
            Row::Rest => {
                let buffers = (PLANT_BUFFERS - RECEIVE_BUFFERS_DEFAULT) * RECEIVE_BUFFER_BYTES;
                (buffers * u64::from(EMPTY_NODE_CELLS)) as f64
            }
        }
    }
}

/// One boot's readings in bytes: `VmRSS` at rest, the same without the program
/// file's pages, and `VmRSS` after the load.
#[derive(Clone, Copy, Debug)]
struct Boot {
    rest: u64,
    rest_own: u64,
    loaded: u64,
}

/// One load on both arms, and on the tip with [`PLANT_VALUE_BYTES`] a value.
#[derive(Debug)]
struct Leg {
    shape: Shape,
    base: [Boot; BOOTS],
    tip: [Boot; BOOTS],
    plant: Boot,
}

/// The boots of one arm in [`LEG_ORDER`].
const BOOTS: usize = LEG_ORDER.len() / 2;

/// A row's value with its control within budget and its plant red.
#[derive(Debug)]
struct Checked {
    value_pct: f64,
    detail: String,
}

/// Why a row stays unset.
#[derive(Debug, PartialEq, Eq)]
enum Refusal {
    Spread(String),
    Vacuous(String),
}

/// The row's value over `leg`, which only a control within [`CONTROL_PCT`] and
/// a plant that rises by [`RISE`] of its bytes and reads over both bars give.
fn check(row: Row, gates: &[Gate], leg: &Leg, plant: &Boot) -> Result<Checked, Refusal> {
    let of = |boots: &[Boot], read: &dyn Fn(&Boot) -> f64| -> Vec<f64> {
        boots.iter().map(read).collect()
    };
    let compared = |boot: &Boot| row.compared(boot);
    let (mut base, mut tip) = (of(&leg.base, &compared), of(&leg.tip, &compared));
    let whole = median(&mut of(&leg.base, &|boot| row.whole(boot)));
    let (spread_base, spread_tip) = (span(&base) / whole * 100.0, span(&tip) / whole * 100.0);
    let (at_base, at_tip) = (median(&mut base), median(&mut tip));
    let pct = |bytes: f64| (bytes - at_base - row.named_bytes()) / whole * 100.0;
    let detail = format!(
        "{:+.2} %: {at_base:.0} B on the baseline, {at_tip:.0} on this build, {:.0} of them named, \
         over {whole:.0}; arms span {spread_base:.2} and {spread_tip:.2} % of {CONTROL_PCT}",
        pct(at_tip),
        row.named_bytes()
    );
    if spread_base > CONTROL_PCT || spread_tip > CONTROL_PCT {
        return Err(Refusal::Spread(detail));
    }
    let gate = gates.iter().find(|gate| gate.source == row.key());
    let Some(gate) = gate else {
        return Err(Refusal::Vacuous("the gates file has no such row".into()));
    };
    let (rise, read) = (row.compared(plant) - at_tip, pct(row.compared(plant)));
    let floor = row.plant_bytes() * RISE.0 as f64 / RISE.1 as f64;
    let told = format!("plant {read:+.2} %, a rise of {rise:.0} B for at least {floor:.0}");
    if rise < floor || read <= PLANT_OVER_PCT || gate.passes(read) {
        return Err(Refusal::Vacuous(format!("{told}; {detail}")));
    }
    Ok(Checked { value_pct: pct(at_tip), detail: format!("{detail}; {told}") })
}

/// The largest reading less the smallest.
fn span(values: &[f64]) -> f64 {
    let largest = values.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    largest - values.iter().copied().fold(f64::INFINITY, f64::min)
}

/// Sets the row, or says why it stays unset. A value under zero is told and
/// set at zero, as the other rows beside the baseline are.
fn publish(m: &mut Measurements, row: Row, checked: Result<Checked, Refusal>) {
    match checked {
        Ok(Checked { value_pct, detail }) => {
            m.note(format!("{}: {detail}", row.key()));
            m.set(row.key(), value_pct.max(0.0));
        }
        Err(Refusal::Spread(why)) => {
            m.fail(format!("{}: the control does not hold: {why}", row.key()));
        }
        Err(Refusal::Vacuous(why)) => m.fail(format!("VACUOUS canary {}: {why}", row.key())),
    }
}

/// Why no boot can be judged here: the bytes named are 4 cells', and under
/// huge pages `[always]` the kernel maps memory no byte of a node asked for.
fn admit(cells: u16, host: Result<Host, NoVerdictReason>) -> Result<Host, Withheld> {
    if cells != EMPTY_NODE_CELLS {
        let why = format!("--cells {cells}; the named reserves are {EMPTY_NODE_CELLS} cells'");
        return Err(Withheld::Declared(why));
    }
    host.map_err(|why| Withheld::Unproven(why.to_string()))
}

/// A scope the caller chose is a note; a host that proves nothing fails a run
/// that binds.
#[derive(Debug, PartialEq, Eq)]
enum Withheld {
    Declared(String),
    Unproven(String),
}

fn withhold(m: &mut Measurements, why: Withheld, reference_box: bool) {
    match why {
        Withheld::Unproven(why) if reference_box => {
            m.fail(format!("memory beside the baseline, unproven: {why}"));
        }
        Withheld::Unproven(why) | Withheld::Declared(why) => {
            m.note(format!("memory beside the baseline withheld: {why}"));
        }
    }
}

/// The two builds, and what both are started with.
pub(super) struct Builds<'a> {
    pub(super) base: &'a NodeBinary,
    pub(super) tip: &'a NodeBinary,
    pub(super) cells: u16,
    pub(super) server_extra: &'a [&'a str],
}

/// The four rows. A leg that fails leaves them unset and fails the run; the
/// campaign's other rows still print.
pub(super) fn run(m: &mut Measurements, gates: &[Gate], builds: &Builds<'_>, reference_box: bool) {
    println!("\n== rows: memory beside the baseline ==");
    run_on(m, gates, builds, reference_box, preflight());
}

/// The rows on a host the caller has read.
fn run_on(
    m: &mut Measurements,
    gates: &[Gate],
    builds: &Builds<'_>,
    reference_box: bool,
    host: Result<Host, NoVerdictReason>,
) {
    match admit(builds.cells, host) {
        Ok(host) => m.note(format!("memory beside the baseline: {host}")),
        Err(why) => return withhold(m, why, reference_box),
    }
    let mut log = String::new();
    let measured = measure(builds, &mut log);
    m.raw_section("memory beside the baseline", &log);
    match measured {
        Ok((legs, rest_plant)) => publish_all(m, gates, &legs, &rest_plant),
        Err(why) => m.fail(format!("memory beside the baseline, rows unset: {why}")),
    }
}

/// Every row by the leg of its own shape. A row no leg was taken for stays
/// unset, which the report ends on.
fn publish_all(m: &mut Measurements, gates: &[Gate], legs: &[Leg], rest_plant: &Boot) {
    for row in Row::ALL {
        for leg in legs.iter().filter(|leg| leg.shape == row.shape()) {
            let plant = match row {
                Row::Load | Row::LoadExpiry | Row::LoadM0 => &leg.plant,
                Row::Rest => rest_plant,
            };
            publish(m, row, check(row, gates, leg, plant));
        }
    }
}

/// Each load's leg, and the boot of the plant at rest.
fn measure(builds: &Builds<'_>, log: &mut String) -> Result<(Vec<Leg>, Boot), String> {
    let buffers = PLANT_BUFFERS.to_string();
    let extra = [builds.server_extra, &["--buffers", &buffers]].concat();
    let server = spawn_serving(builds.tip, builds.cells, &extra)?;
    let at_rest = settled(&server)?;
    let (rest, rest_own) = (at_rest.rss_bytes(), at_rest.own_bytes());
    let rest_plant = Boot { rest, rest_own, loaded: rest };
    note_boot(log, &format!("plant, {buffers} buffers, no load"), &rest_plant);
    drop(server);
    let legs = SHAPES.iter().map(|shape| leg(builds, *shape, log)).collect::<Result<_, _>>()?;
    Ok((legs, rest_plant))
}

/// The load on both arms, then its plant on the tip.
fn leg(builds: &Builds<'_>, shape: Shape, log: &mut String) -> Result<Leg, String> {
    let (mut base, mut tip) = (Vec::new(), Vec::new());
    for arm in LEG_ORDER {
        let (bin, boots) = match arm {
            Arm::Base => (builds.base, &mut base),
            Arm::Candidate => (builds.tip, &mut tip),
        };
        boots.push(boot(builds, bin, arm.name(), &load(VALUE_BYTES, shape, now()?), log)?);
    }
    let planted = load(PLANT_VALUE_BYTES, shape, now()?);
    let plant = boot(builds, builds.tip, "plant, values of 96 B", &planted, log)?;
    let arm = |boots: Vec<Boot>| {
        let read = boots.len();
        boots.try_into().map_err(|_| format!("{read} boots of one arm, {BOOTS} owed"))
    };
    Ok(Leg { shape, base: arm(base)?, tip: arm(tip)?, plant })
}

/// The unix time a load begins at.
fn now() -> Result<Duration, String> {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_err(|e| format!("the clock reads before 1970: {e}"))
}

/// `shape`'s `SET`s of 16 B keys on 64 connections, 16 deep; an expiry ends
/// [`EXPIRY_AHEAD`] of `now`.
fn load(value_size: usize, shape: Shape, now: Duration) -> LoadSpec {
    let ends_at = (now + EXPIRY_AHEAD).as_millis();
    LoadSpec {
        conns: 64,
        pipeline: 16,
        key_size: 16,
        value_size,
        fill: Some(shape.keys),
        pxat_ms: shape.expiry.then(|| u64::try_from(ends_at).unwrap_or(u64::MAX)),
        ..Default::default()
    }
}

/// One node from its boot to its second reading; its guard then ends it.
fn boot(
    builds: &Builds<'_>,
    bin: &NodeBinary,
    label: &str,
    spec: &LoadSpec,
    log: &mut String,
) -> Result<Boot, String> {
    let server = spawn_serving(bin, builds.cells, builds.server_extra)?;
    let at_rest = settled(&server)?;
    run_load(&LoadSpec { port: server.port, ..spec.clone() })?;
    let loaded = settled(&server)?.rss_bytes();
    let held = request(&mut connect("127.0.0.1", server.port)?, &[b"DBSIZE"])?;
    let keys = spec.fill.unwrap_or(0);
    holds(&held, keys).map_err(|why| format!("{label}: {why}"))?;
    let read = Boot { rest: at_rest.rss_bytes(), rest_own: at_rest.own_bytes(), loaded };
    let with = if spec.pxat_ms.is_some() { " with an expiry" } else { "" };
    note_boot(log, &format!("{label}, {keys} keys{with}"), &read);
    Ok(read)
}

/// Refuses a node whose `DBSIZE` is not the load's count: its bytes are
/// another load's.
fn holds(dbsize: &[u8], keys: u64) -> Result<(), String> {
    if dbsize == format!(":{keys}\r\n").as_bytes() {
        return Ok(());
    }
    Err(format!("DBSIZE {} after {keys} SETs", String::from_utf8_lossy(dbsize).trim()))
}

fn settled(server: &ServerGuard) -> Result<ProcSample, String> {
    std::thread::sleep(SETTLE);
    server.proc_sample().map_err(|e| e.to_string())
}

fn note_boot(log: &mut String, label: &str, Boot { rest, rest_own, loaded }: &Boot) {
    let line = format!("{label}: at rest {rest} B, {rest_own} its own; after {loaded}");
    println!("  {line}");
    log.push_str(&line);
    log.push('\n');
}

#[cfg(test)]
mod tests;
