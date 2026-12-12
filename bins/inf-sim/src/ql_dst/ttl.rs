//! `m45-ql-ttl`: statements paged across a mass expiry (W1 to W5, W8). Each
//! wave gives a block of documents inside one range one deadline millisecond
//! `D` by `PEXPIREAT`. Readers page the block from before `D`; probes read
//! block documents on their owner cells inside `D`; at the first step
//! boundary past `D`, under whole delivery, a range statement on each cell
//! that holds block documents and a count on cell 0 read their own cell's
//! block in that step's iteration, ahead of the cell's expiry slice. An index
//! leg that meets an expired record serves none of it and lists it to be
//! reaped, so the cell's `expired_lazy` moves in that step: the engagement.
//! Pages and probes follow, then half the block is written again and read.
//! Writers churn the regular documents and set no deadline, and no point is
//! in flight at the crossing, so no other reader of the block moves the
//! counter there.

use std::collections::BTreeSet;

use super::judge::{self, Open};
use super::lines::Class;
use super::shadow::Mark;
use super::statement::{Access, Fields, Projection, Residual, Statement};
use super::{
    Bound, Key, KeyClass, KeyState, Life, Page, QlReport, WAIT_STEPS_MAX, Writer, WriterKind,
};
use crate::net::Delivery;

const NS: &str = "qt";
const INDEX: &str = "by_p";
/// The end of `p`'s domain, exclusive: each wave's block takes its own share.
const P_END: i64 = 1_000;

/// The TTL life's shape: each field a limit of the life.
#[derive(Clone, Copy, Debug)]
pub struct QlTtlScenario {
    pub seed: u64,
    pub cells: u16,
    /// The corpus: `waves × block` block documents, the rest regular.
    pub docs: usize,
    pub waves: u32,
    /// B: the documents one wave's deadline expires at once.
    pub block: usize,
    /// Regular keys no corpus write creates: the writers' creates.
    pub spare: usize,
    pub writers: usize,
    pub writer_commands: u64,
    pub writer_think_max: u32,
    pub readers: usize,
    /// A reader's statements over the life, spread evenly over the waves.
    pub reader_statements: u32,
    /// Block documents probed inside `D`, and again after the crossing.
    pub probes: usize,
    /// `D` lies this many milliseconds past the arm's first send.
    pub arm_ms: u64,
    /// The readers open statements over the block this many milliseconds
    /// before `D`.
    pub lead_ms: u64,
    /// The setup's step: the index serves once the namespace's `everysec`
    /// sync has run, up to a second after its declaration.
    pub setup_step_ns_max: u64,
    /// The waves' step.
    pub step_ns_max: u64,
}

impl QlTtlScenario {
    /// The smoke life: four cells.
    #[must_use]
    pub fn m45_ql_ttl(seed: u64) -> QlTtlScenario {
        QlTtlScenario {
            seed,
            cells: 4,
            docs: 2_400,
            waves: 4,
            block: 400,
            spare: 200,
            writers: 2,
            writer_commands: 400,
            writer_think_max: 0,
            readers: 2,
            reader_statements: 24,
            probes: 8,
            arm_ms: 6,
            lead_ms: 2,
            setup_step_ns_max: 2_000_000,
            // A point read on its owner's cell often starts and ends inside
            // one millisecond.
            step_ns_max: 100_000,
        }
    }
}

/// A connection paging one statement at a time.
struct Pager {
    conn: usize,
    open: Option<Open>,
    inflight: bool,
    think: u32,
}

impl Pager {
    fn idle(conn: usize) -> Pager {
        Pager { conn, open: None, inflight: false, think: 0 }
    }
}

/// The life's paging connections, each opened at setup and answered once
/// before any deadline: a connection that has never been answered is armed
/// only by a later iteration's submit, after that iteration's expiry slice.
struct Rig {
    readers: Vec<Pager>,
    /// Each cell's connection for the writes a wave sends to its owners.
    owners: Vec<usize>,
    /// Each cell's connection for its crossing range statement.
    crossing: Vec<usize>,
    /// Cell 0's connection for the crossing count: a count drains from cell
    /// 0, so only there does it read its own cell first.
    crossing_count: usize,
    /// Each cell's probe connections, one a probe.
    probes: Vec<Vec<usize>>,
}

/// One wave: its block, the block's range and its deadline.
struct Wave {
    index: u32,
    block: Vec<usize>,
    /// The block's range of `p`, half-open.
    range: (i64, i64),
    /// D: every block deadline's millisecond.
    deadline_ms: u64,
}

/// Where a wave's readers stand, which decides what they may draw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    /// Until the crossing's reading: ranges and counts over the block, so no
    /// point is in flight at the crossing.
    Open,
    /// After it: ranges, counts and points over the block.
    After,
    /// Half the block written again: a range over the block.
    Again,
}

/// A reply read and judged: its statement's first send, its request's send
/// and its own mark.
struct Reading {
    first: Mark,
    sent: Mark,
    recv: Mark,
    point: bool,
}

pub fn run(scenario: &QlTtlScenario) -> QlReport {
    let mut life = match Life::boot(scenario.seed, scenario.cells, scenario.setup_step_ns_max) {
        Ok(life) => life,
        Err(why) => {
            let mut report =
                QlReport { seed: scenario.seed, cells: scenario.cells, ..Default::default() };
            report.violations.push_named("ql-premise", why);
            return report;
        }
    };
    let blocks = keys(&mut life, scenario);
    if life.setup(NS).is_none() {
        return life.finish(&[]);
    }
    spare(&mut life, scenario);
    let Some(mut rig) = rig(&mut life, scenario) else { return life.finish(&[]) };
    life.step_ns_max = scenario.step_ns_max;
    life.tally.phase_steps[0] = life.steps;
    for w in 0..scenario.writers {
        let conn = life.connect_ns(w % usize::from(scenario.cells), NS);
        let (remaining, think_max) = (scenario.writer_commands, scenario.writer_think_max);
        let kind = WriterKind::Churn;
        life.writers.push(Writer { conn, kind, remaining, think: 0, think_max, inflight: None });
    }
    for (index, block) in (0..scenario.waves).zip(blocks) {
        let range = share(scenario, index);
        let deadline_ms = life.now_ms() + scenario.arm_ms;
        if !wave(&mut life, scenario, &mut rig, Wave { index, block, range, deadline_ms }) {
            break;
        }
    }
    life.tally.phase_steps[1] = life.steps - life.tally.phase_steps[0];
    life.wait("the writers", WAIT_STEPS_MAX, |life| {
        life.writers.iter().all(|w| w.remaining == 0 && w.inflight.is_none())
    });
    life.writers.clear();
    life.tally.phase_steps[2] = life.steps - life.tally.phase_steps[..2].iter().sum::<u64>();
    let t = life.tally;
    let least = [
        (
            "ql-expired",
            "waves whose crossing reaped",
            t.crossings_reaped,
            Bound::Least(u64::from(scenario.waves)),
        ),
        (
            "ql-expired",
            "probes inside the deadline's millisecond",
            t.probes_inside,
            Bound::Least(1),
        ),
        ("ql-expired", "pages across the deadline", t.pages_across, Bound::Least(4)),
    ];
    life.finish(&least)
}

/// Wave `wave`'s share of `p`'s domain, half-open.
fn share(scenario: &QlTtlScenario, wave: u32) -> (i64, i64) {
    let waves = i64::from(scenario.waves.max(1));
    let wave = i64::from(wave);
    (P_END * wave / waves, P_END * (wave + 1) / waves)
}

/// The corpus's keys: each wave's block, its `p` inside the wave's share,
/// then the regular keys over the whole domain. Returns each wave's block as
/// indexes of the life's keys.
fn keys(life: &mut Life, scenario: &QlTtlScenario) -> Vec<Vec<usize>> {
    let mut blocks = Vec::new();
    for wave in 0..scenario.waves {
        let (lo, hi) = share(scenario, wave);
        let mut block = Vec::new();
        for _ in 0..scenario.block {
            let fields = life.small_fields();
            let p = lo + life.draw((hi - lo) as u64) as i64;
            let pk = format!("b:{}", life.keys.len()).into_bytes();
            block.push(life.keys.len());
            let fields = Fields { p, ..fields };
            life.keys.push(Key { pk, class: KeyClass::Block, state: KeyState::Absent, fields });
        }
        blocks.push(block);
    }
    while life.keys.len() < scenario.docs {
        let pk = format!("d:{}", life.keys.len()).into_bytes();
        let fields = life.small_fields();
        life.keys.push(Key { pk, class: KeyClass::Regular, state: KeyState::Absent, fields });
    }
    blocks
}

/// Regular keys the corpus never wrote: the writers create them.
fn spare(life: &mut Life, scenario: &QlTtlScenario) {
    for _ in 0..scenario.spare {
        let pk = format!("d:{}", life.keys.len()).into_bytes();
        let fields = life.small_fields();
        life.keys.push(Key { pk, class: KeyClass::Regular, state: KeyState::Absent, fields });
    }
}

/// The paging connections, each answered once: else `ql-premise`.
fn rig(life: &mut Life, scenario: &QlTtlScenario) -> Option<Rig> {
    let cells = usize::from(scenario.cells);
    let per_cell = scenario.probes.div_ceil(cells);
    let readers = (0..scenario.readers).map(|r| Pager::idle(life.connect(r % cells))).collect();
    let owners = (0..cells).map(|cell| life.connect_ns(cell, NS)).collect();
    let crossing = (0..cells).map(|cell| life.connect(cell)).collect();
    let crossing_count = life.connect(0);
    let probes = (0..cells).map(|cell| (0..per_cell).map(|_| life.connect(cell)).collect());
    let rig = Rig { readers, owners, crossing, crossing_count, probes: probes.collect() };
    let paging = rig.readers.iter().map(|r| r.conn).chain(rig.crossing.iter().copied());
    let paging: Vec<usize> =
        paging.chain([rig.crossing_count]).chain(rig.probes.iter().flatten().copied()).collect();
    let warm = format!("SELECT COUNT(*) FROM {NS}.{INDEX} WHERE p >= 0 AND p < 1");
    for conn in paging {
        let reply = life.call(conn, &[b"INF.QL", warm.as_bytes()])?;
        if Page::parse(&reply).is_none() {
            let got = String::from_utf8_lossy(&reply[..reply.len().min(160)]).into_owned();
            life.violations.push_named("ql-premise", format!("a paging connection: {got:?}"));
            return None;
        }
    }
    Some(rig)
}

/// One wave: the arm, the readers over the block from before `D`, the
/// probes inside it, the crossing, the pages and probes after it, then half
/// the block written again and read. False when the life cannot go on.
fn wave(life: &mut Life, scenario: &QlTtlScenario, rig: &mut Rig, wave: Wave) -> bool {
    if !arm(life, rig, &wave) {
        return false;
    }
    let lead = wave.deadline_ms.saturating_sub(scenario.lead_ms);
    if !life.wait("a wave's lead", WAIT_STEPS_MAX, |life| life.now_ms() >= lead) {
        return false;
    }
    let quota = scenario.reader_statements / scenario.waves.max(1);
    let mut budget = vec![quota.saturating_sub(1); rig.readers.len()];
    let mut others = Vec::new();
    let d = wave.deadline_ms;
    let reached = |life: &Life, _: &Rig, _: &[Pager], _: &[u32]| life.now_ms() >= d;
    if !run_until(life, rig, (&wave, Stage::Open), (&mut budget, &mut others), reached) {
        return false;
    }
    // Every cell delivers whole from the first boundary inside `D` through
    // the crossing's step: a request sent between steps is read in the next
    // step's iteration (the net's own knob, as `m45-ddl` sets it).
    let deliveries: Vec<Delivery> =
        life.node.nets.iter().map(|net| net.borrow_mut().deliver_whole()).collect();
    if life.now_ms() == d {
        others = probes(life, rig, &wave, scenario.probes);
    }
    let past = |life: &Life, _: &Rig, _: &[Pager], _: &[u32]| life.now_ms() > d;
    let crossed = run_until(life, rig, (&wave, Stage::Open), (&mut budget, &mut others), past)
        && cross(life, rig, &wave, (&mut budget, &mut others));
    for (net, delivery) in life.node.nets.iter().zip(deliveries) {
        net.borrow_mut().restore_delivery(delivery);
    }
    if !crossed {
        return false;
    }
    after(life, scenario, rig, &wave, (&mut budget, &mut others))
}

/// Gives every block document the deadline `D` by `PEXPIREAT` on its owner
/// cell. False when the arm's last reply came at or past `D`'s millisecond:
/// a block document could then expire before its deadline was set.
fn arm(life: &mut Life, rig: &Rig, wave: &Wave) -> bool {
    // The plant: the waves set no deadline, so no crossing leg meets an
    // expired record.
    if cfg!(inf_canary_ql_dst_vacuous) {
        return true;
    }
    let d = wave.deadline_ms;
    if !to_owners(life, rig, &wave.block, |life, pk, _| life.expire(pk, d, true)) {
        return false;
    }
    let now_ms = life.now_ms();
    if now_ms >= d {
        let text = format!("wave {}: the arm ended at {now_ms} ms, its deadline {d}", wave.index);
        life.violations.push_named("ql-premise", text);
        return false;
    }
    !life.stalled
}

/// Sends `command` for each key on its owner cell's connection, all at once,
/// and awaits each reply, the key's state then as its reply says. False with
/// no live namespace, or when a reply never came (its `ql-stall` pushed).
fn to_owners(
    life: &mut Life,
    rig: &Rig,
    keys: &[usize],
    command: impl Fn(&mut Life, &[u8], usize) -> Vec<Vec<u8>>,
) -> bool {
    let Some(ns) = life.shadow_ns else { return false };
    let mut owed = Vec::new();
    for &index in keys {
        let pk = life.keys[index].pk.clone();
        let cell = life.shadow.history(ns, &pk).map_or(0, |h| h.cell);
        let argv = command(life, &pk, index);
        let before = life.keys[index].state;
        life.keys[index].state = KeyState::Busy;
        life.send(rig.owners[cell], &argv);
        owed.push((rig.owners[cell], index, before));
    }
    for (conn, index, before) in owed {
        let Some(reply) = life.await_reply(conn) else { return false };
        life.keys[index].state = life.state_after(index, before, &reply);
    }
    true
}

/// Up to `count` block documents to probe, at most one a probe connection
/// of its owner cell, each a point statement on that connection.
fn probes(life: &mut Life, rig: &Rig, wave: &Wave, count: usize) -> Vec<Pager> {
    let Some(ns) = life.shadow_ns else { return Vec::new() };
    let mut used = vec![0usize; rig.probes.len()];
    let mut pagers = Vec::new();
    let start = life.draw(wave.block.len() as u64) as usize;
    for i in 0..wave.block.len() {
        if pagers.len() == count {
            break;
        }
        let index = wave.block[(start + i) % wave.block.len()];
        let pk = life.keys[index].pk.clone();
        let Some(cell) = life.shadow.history(ns, &pk).map(|h| h.cell) else { continue };
        let Some(&conn) = rig.probes[cell].get(used[cell]) else { continue };
        used[cell] += 1;
        let statement = point(pk, Projection::Rows);
        let label = format!("wave {} probe on cell {cell} at step {}", wave.index, life.steps);
        let open = Open::new(statement, ns, life.mark(), label);
        pagers.push(Pager { open: Some(open), ..Pager::idle(conn) });
    }
    pagers
}

/// The crossing, at the first step boundary past `D`: a range statement over
/// the block on each cell that holds block documents and a count on cell 0,
/// each read in this step's iteration ahead of its cell's expiry slice. The
/// wave is engaged when a holding cell's `expired_lazy` moved in that step
/// with no probe in flight: an index leg listed and reaped what it met.
fn cross(
    life: &mut Life,
    rig: &mut Rig,
    wave: &Wave,
    (budget, others): (&mut [u32], &mut Vec<Pager>),
) -> bool {
    let Some(ns) = life.shadow_ns else { return false };
    let holding: BTreeSet<usize> = wave
        .block
        .iter()
        .filter_map(|&index| life.shadow.history(ns, &life.keys[index].pk).map(|h| h.cell))
        .collect();
    let quiet = others.iter().all(|probe| !probe.inflight);
    let lazy = |life: &Life, cell: usize| life.node.plane(cell).keyspace().stats().expired_lazy;
    let before: Vec<u64> = holding.iter().map(|&cell| lazy(life, cell)).collect();
    let (lo, hi) = wave.range;
    let conns = holding.iter().map(|&cell| (rig.crossing[cell], Projection::Rows));
    for (conn, projection) in conns.chain([(rig.crossing_count, Projection::Count)]) {
        let statement = range(lo, hi, projection);
        let label = format!("wave {} crossing on conn {conn} at step {}", wave.index, life.steps);
        let open = Open::new(statement, ns, life.mark(), label);
        others.push(Pager { open: Some(open), ..Pager::idle(conn) });
    }
    if !tick(life, rig, (wave, Stage::Open), (budget, others)) {
        return false;
    }
    let moved = holding.iter().zip(&before).any(|(&cell, &was)| lazy(life, cell) > was);
    life.tally.crossings_reaped += u64::from(moved && quiet);
    true
}

/// After the crossing's reading: the late probes, the readers' ranges,
/// counts and points over the block and the crossing statements to their
/// ends; then half the block written again with no deadline, and a range a
/// reader over it.
fn after(
    life: &mut Life,
    scenario: &QlTtlScenario,
    rig: &mut Rig,
    wave: &Wave,
    (budget, others): (&mut [u32], &mut Vec<Pager>),
) -> bool {
    others.retain(|pager| pager.open.is_some());
    others.extend(probes(life, rig, wave, scenario.probes));
    let ended = |_: &Life, rig: &Rig, others: &[Pager], budget: &[u32]| {
        budget.iter().all(|&left| left == 0)
            && rig.readers.iter().all(|r| r.open.is_none())
            && others.iter().all(|p| p.open.is_none())
    };
    if !run_until(life, rig, (wave, Stage::After), (budget, others), ended) {
        return false;
    }
    let half = &wave.block[..wave.block.len() / 2];
    let written = to_owners(life, rig, half, |life, pk, index| {
        let mut fields = life.keys[index].fields;
        let argv = life.version(pk, &mut fields);
        life.keys[index].fields = fields;
        argv
    });
    if !written {
        return false;
    }
    let mut again = vec![1; rig.readers.len()];
    run_until(life, rig, (wave, Stage::Again), (&mut again, others), ended)
}

/// Ticks until `done`, at most a wait's bound: past it, `ql-stall`.
fn run_until(
    life: &mut Life,
    rig: &mut Rig,
    (wave, stage): (&Wave, Stage),
    (budget, others): (&mut [u32], &mut Vec<Pager>),
    done: impl Fn(&Life, &Rig, &[Pager], &[u32]) -> bool,
) -> bool {
    for _ in 0..WAIT_STEPS_MAX {
        if done(life, rig, others, budget) {
            return true;
        }
        if !tick(life, rig, (wave, stage), (budget, others)) {
            return false;
        }
    }
    let what = format!("wave {} {stage:?}: past {WAIT_STEPS_MAX} steps", wave.index);
    life.violations.push_named("ql-stall", what);
    life.stalled = true;
    false
}

/// One step of everything that pages: an idle reader with statements left
/// draws one for `stage`, every open statement sends its next request, the
/// node steps, and every reply is judged. False once the life cannot step.
fn tick(
    life: &mut Life,
    rig: &mut Rig,
    (wave, stage): (&Wave, Stage),
    (budget, others): (&mut [u32], &mut Vec<Pager>),
) -> bool {
    let ns = life.shadow_ns.expect("a wave runs over a live namespace");
    for (reader, left) in rig.readers.iter_mut().zip(budget.iter_mut()) {
        if reader.open.is_none() && reader.think == 0 && *left > 0 {
            *left -= 1;
            let statement = draw(life, wave, stage);
            let label = format!("wave {} {stage:?} reader on conn {}", wave.index, reader.conn);
            reader.open = Some(Open::new(statement, ns, life.mark(), label));
        }
        send(life, reader);
    }
    for pager in others.iter_mut() {
        send(life, pager);
    }
    if !life.step() {
        return false;
    }
    let ms = |mark: &Mark| mark.at.0 / 1_000_000;
    let d = wave.deadline_ms;
    for reader in &mut rig.readers {
        let Some(reading) = read(life, reader) else { continue };
        life.tally.pages_across += u64::from(ms(&reading.first) <= d && d < ms(&reading.recv));
    }
    for pager in others.iter_mut() {
        let Some(reading) = read(life, pager) else { continue };
        let inside = ms(&reading.sent) == d && ms(&reading.recv) == d;
        life.tally.probes_inside += u64::from(reading.point && inside);
    }
    true
}

/// A reader's statement over the wave's block: a range, or a count, or after
/// the crossing a block document's point; a range alone once the block is
/// written again.
fn draw(life: &mut Life, wave: &Wave, stage: Stage) -> Statement {
    let (lo, hi) = wave.range;
    let width = (hi - lo).min(100 + life.draw(151) as i64);
    let start = lo + life.draw((hi - lo - width + 1) as u64) as i64;
    let kinds = match stage {
        Stage::Open => 3,
        Stage::After => 4,
        Stage::Again => 1,
    };
    match life.draw(kinds) {
        0 | 1 => range(start, start + width, Projection::Rows),
        2 => range(start, start + width, Projection::Count),
        _ => {
            let index = wave.block[life.draw(wave.block.len() as u64) as usize];
            let projection = if life.draw(2) == 0 { Projection::Rows } else { Projection::Count };
            point(life.keys[index].pk.clone(), projection)
        }
    }
}

fn range(lo: i64, hi: i64, projection: Projection) -> Statement {
    let access = Access::Named { lo, hi };
    Statement { ns: NS, index: INDEX, access, residual: Residual::None, projection, limit: None }
}

fn point(pk: Vec<u8>, projection: Projection) -> Statement {
    let access = Access::Point { pk };
    Statement { ns: NS, index: INDEX, access, residual: Residual::None, projection, limit: None }
}

/// The pager's next request, when its statement is open, nothing is in
/// flight and its think time is spent.
fn send(life: &mut Life, pager: &mut Pager) {
    if pager.inflight || pager.open.is_none() {
        return;
    }
    if pager.think > 0 {
        pager.think -= 1;
        return;
    }
    let open = pager.open.as_mut().expect("an open statement");
    let argv = open.argv();
    open.sent = life.send(pager.conn, &argv);
    pager.inflight = true;
}

/// The pager's reply once it came, judged: its page (W1, W5, W8, and W4 for a
/// point), and W2 and W3 once its statement ends.
fn read(life: &mut Life, pager: &mut Pager) -> Option<Reading> {
    if !pager.inflight {
        return None;
    }
    let reply = life.recv(pager.conn)?;
    pager.inflight = false;
    let recv = life.mark();
    let open = pager.open.as_mut().expect("a reply to an open statement");
    let (shadow, tally, violations) = (&life.shadow, &mut life.tally, &mut life.violations);
    let ending = judge::reply(shadow, open, (&reply, &recv), &[Class::Quiet], (tally, violations));
    let point = open.statement.is_point();
    if point && let Some(page) = Page::parse(&reply) {
        judge::point(&life.shadow, open, &page, &recv, &mut life.violations);
    }
    let reading =
        Reading { first: open.first.clone(), sent: open.sent.clone(), recv: recv.clone(), point };
    let Some(ending) = ending else {
        pager.think = life.draw(4) as u32;
        return Some(reading);
    };
    let open = pager.open.take().expect("the statement that ended");
    let (tally, violations) = (&mut life.tally, &mut life.violations);
    judge::ended(&life.shadow, &open, (ending, &recv), false, (tally, violations));
    Some(reading)
}
