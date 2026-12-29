//! `m45-ambient`: the index commands under faults that strike at random
//! (ADR-0215 D2's second half for E5). Every point of [`points::POINTS`] is
//! armed at its odds while clients write, create, rebuild, drop, list and
//! query; the storm ends by its budget, by the power or by a stopping strike,
//! and a boot follows with the points still armed. Then the faults go off.
//!
//! The clauses, beside the statements' own (`ql-*`):
//! - `amb-line`: a refusal, a page's line and a refused boot need a strike of
//!   their own span, or an index that did not serve in it; a write answered is
//!   one its owner applied;
//! - `amb-cause`: a copy stops by a strike of its own step, or by the mark of a
//!   cell that parked it;
//! - `amb-kept`, `amb-landing`: a boot holds each key's and each verb's last
//!   answered state, or its one unanswered command's;
//! - `amb-tree`, `amb-catalog`, `amb-rest`: the trees are what the documents
//!   derive, the catalog what the verbs left, and nothing is still held.
//!
//! A run's faults are its seed's.

mod clients;
mod ends;
mod pipeliner;
mod points;
mod quiet;
mod report;
mod verbs;
mod watch;

use inf_store::NsId;
use inf_store::limits::BACKFILL_TICK_DOCS_MAX;

use super::storm::RESERVED_P;
use super::{Key, KeyClass, KeyState, LARGE_PAD, Life, QlReport};
use clients::{Reader, Writer};
use ends::End;
use pipeliner::Pipeliner;
use points::Command;
use report::Counts;
pub(super) use report::run_cli;
pub use report::{AmbientFold, AmbientReport, run_ambient_single};
use verbs::{Verbs, held_on};
pub(crate) use watch::Watch;

const NS: &str = "qs";
/// Small documents of a life, and a cell of one at two cells: past two ticks of
/// a walk, so writes meet a build. Those the corpus leaves out are the writers'
/// to create.
const DOCS: usize = 600;
const TWO_CELLS_DOCS: usize = 2 * BACKFILL_TICK_DOCS_MAX as usize + 200;
const SPARE: usize = 40;
/// A short pad's bytes, at least, and at most twice as many.
const SHORT_PAD: u32 = 23;
/// Keys the writers give deadlines, and documents past one leg's bytes.
const TTL_KEYS: usize = 24;
const LARGE: usize = 4;
/// A life's rounds: the second storms over a tree the first left or a boot
/// recovered.
const ROUNDS: u32 = 2;
/// Each client's commands a storm.
const WRITERS: usize = 8;
const WRITES: u32 = 35;
const READERS: usize = 2;
const STATEMENTS: u32 = 10;
const VERBS: u32 = 7;
const PIPELINES: u32 = 2;
/// Buffers a net still delivers past a stopped reader's disarm, at most.
const LATE_BUFFERS: u32 = 4;
/// A storm cut by the power is cut inside this many steps, one in three.
const CUT_STEPS: u64 = 700;
/// Steps the cells run on once the catalog's writer stopped, at most.
const RUN_ON_STEPS: u64 = 8;
/// Steps a storm may take: past them it hangs.
const STORM_STEPS_MAX: u64 = 50_000;

/// A life's clients, its model and what it saw.
struct Rig {
    ns: NsId,
    watch: Watch,
    verbs: Verbs,
    writers: Vec<Writer>,
    readers: Vec<Reader>,
    pipeliner: Pipeliner,
    counts: Counts,
}

/// One life of `m45-ambient`.
pub(super) fn run(seed: u64, cells: u16) -> AmbientReport {
    let mut life = match Life::boot(seed, cells, 2_000_000) {
        Ok(life) => life,
        Err(why) => {
            let mut report = QlReport { seed, cells, ..Default::default() };
            report.violations.push_named("ql-premise", why);
            return AmbientReport::unarmed(report);
        }
    };
    keys(&mut life);
    let Some(mut rig) = setup(&mut life) else {
        return AmbientReport::unarmed(life.finish(&[]));
    };
    // Half the lives boot once with nothing armed: their first storm meets the
    // boot's walks, and their first verb the counters a boot reads.
    if life.draw(2) == 0 {
        life = match ends::reboot(life, &mut rig, End::Budget) {
            Ok(life) => life,
            Err(ql) => return AmbientReport::of(*ql, rig),
        };
    }
    for _ in 0..ROUNDS {
        if life.stalled || !life.violations.is_empty() {
            break;
        }
        life = match round(life, &mut rig) {
            Ok(life) => life,
            Err(ql) => return AmbientReport::of(*ql, rig),
        };
    }
    rig.watch.strikes.disarm();
    AmbientReport::of(life.finish(&[]), rig)
}

/// The life's keys: the large documents, each at a reserved `p`, the keys
/// with deadlines, the small rest.
fn keys(life: &mut Life) {
    life.reserved_p = RESERVED_P.to_vec();
    for (i, p) in RESERVED_P.into_iter().take(LARGE).enumerate() {
        let fields = super::Fields { p, t: b'a', pad: LARGE_PAD, seed: 0 };
        push(life, format!("L:{i}"), KeyClass::Large, fields);
    }
    let docs = if life.cells == 2 { 2 * TWO_CELLS_DOCS } else { DOCS };
    for i in 0..TTL_KEYS + docs {
        let class = if i < TTL_KEYS { KeyClass::Ttl } else { KeyClass::Regular };
        let fields = small(life);
        push(life, format!("d:{i}"), class, fields);
    }
}

/// A small document's fields, half of them with a short `x`: a longer one's
/// first write doubles its cell's scratch past what the build's share needs.
fn small(life: &mut Life) -> super::Fields {
    let fields = life.small_fields();
    let pad = if life.draw(2) == 0 { SHORT_PAD + fields.pad % SHORT_PAD } else { fields.pad };
    super::Fields { pad, ..fields }
}

fn push(life: &mut Life, pk: String, class: KeyClass, fields: super::Fields) {
    life.keys.push(Key { pk: pk.into_bytes(), class, state: KeyState::Absent, fields });
}

/// The namespace at `FSYNC always`, so an answered write is a promise a power
/// cut must keep; its corpus; `by_p`, serving. The storm's first verb declares
/// `by_x`.
fn setup(life: &mut Life) -> Option<Rig> {
    let ns = life.setup_at(NS, "always")?;
    for i in 0..SPARE {
        let fields = small(life);
        push(life, format!("s:{i}"), KeyClass::Regular, fields);
    }
    let watch = Watch::new(life.seed, ns);
    let mut rig = Rig {
        ns,
        watch,
        verbs: Verbs::default(),
        writers: Vec::new(),
        readers: Vec::new(),
        pipeliner: Pipeliner::default(),
        counts: Counts::default(),
    };
    quiet::until(life, &mut rig, "the setup's index", |life, rig| {
        let serve = rig.watch.copies().filter(|(_, _, copy)| copy.serves()).count();
        let free = life.node.control.ddl_holder().is_none();
        (free && serve == usize::from(life.cells)).then_some(())
    })?;
    rig.verbs.adopt("by_p", held_on(&rig.watch, 0, "by_p"));
    Some(rig)
}

/// One round: a storm, its end, a boot where the node is gone, the quiet
/// checks. The life's report where no boot came up.
fn round(mut life: Life, rig: &mut Rig) -> Result<Life, Box<QlReport>> {
    rig.watch.begin_round();
    clients(&mut life, rig);
    rig.watch.strikes.arm();
    let end = storm(&mut life, rig);
    let sound = |life: &Life| !life.stalled && life.violations.is_empty();
    match end {
        None => return Ok(life),
        Some(End::Budget) => {
            rig.counts.ended_budget += 1;
            rig.watch.strikes.disarm();
            quiet::trees(&mut life, rig, "the storm's end");
        }
        Some(end) => {
            let ended = if end == End::Cut {
                &mut rig.counts.ended_cut
            } else {
                &mut rig.counts.ended_stop
            };
            *ended += 1;
            if !sound(&life) {
                return Ok(life);
            }
            life = ends::reboot(life, rig, end)?;
        }
    }
    if sound(&life) {
        quiet::quiet(&mut life, rig);
    }
    Ok(life)
}

/// The storm's clients, each on a cell of its own turn.
fn clients(life: &mut Life, rig: &mut Rig) {
    let cells = usize::from(life.cells);
    rig.writers = (0..WRITERS)
        .map(|w| Writer { conn: life.connect_ns(w % cells, NS), left: WRITES, sent: None })
        .collect();
    rig.readers =
        (0..READERS).map(|r| Reader::new(life.connect((r + 1) % cells), STATEMENTS)).collect();
    let cell = life.draw(cells as u64) as usize;
    rig.pipeliner = Pipeliner::new(cell, PIPELINES);
    for net in &life.node.nets {
        net.borrow_mut().deliver_after_disarm(LATE_BUFFERS);
    }
    let cell = life.draw(cells as u64) as usize;
    (rig.verbs.conn, rig.verbs.left) = (life.connect(cell), VERBS);
    (rig.verbs.think, rig.verbs.opening) = (0, true);
}

/// The clients run until each spent its budget, the power goes, or a strike
/// stops the catalog's writer. `None` where the life cannot go on.
fn storm(life: &mut Life, rig: &mut Rig) -> Option<End> {
    let started = life.steps;
    let cut_at = (life.draw(3) == 0).then(|| started + 10 + life.draw(CUT_STEPS));
    let mut checkpoint = (life.draw(2) == 0).then(|| started + life.draw(CUT_STEPS));
    let admin = life.connect(0);
    let mut owed = false;
    while life.steps - started < STORM_STEPS_MAX {
        if cut_at.is_some_and(|at| life.steps >= at) {
            return Some(End::Cut);
        }
        if spent(rig) && !owed {
            return Some(End::Budget);
        }
        if checkpoint.is_some_and(|at| life.steps >= at) {
            (checkpoint, owed) = (None, true);
            life.send(admin, &[b"INF.CKPT".to_vec()]);
        }
        rig.verbs.send(life, &rig.watch);
        rig.writers.iter_mut().for_each(|writer| writer.send(life, rig.ns));
        rig.readers.iter_mut().for_each(|reader| reader.send(life, rig.ns));
        rig.pipeliner.send(life, rig.ns);
        // A red life goes no further: what it steps into may end the process
        // before its red is read.
        if !turn(life, rig) || !life.violations.is_empty() {
            return None;
        }
        if owed && let Some(reply) = life.recv(admin) {
            owed = false;
            if reply != b"+OK\r\n" {
                let got = String::from_utf8_lossy(&reply).into_owned();
                life.violations.push_named("amb-line", format!("INF.CKPT answered {got:?}"));
            }
        }
        if rig.watch.stopped.is_some() {
            for _ in 0..life.draw(RUN_ON_STEPS + 1) {
                if !turn(life, rig) {
                    return None;
                }
            }
            return Some(End::Stop);
        }
    }
    let Rig { verbs, writers, readers, pipeliner, .. } = &*rig;
    let text = format!(
        "a storm passed {STORM_STEPS_MAX} steps: {verbs:?} {writers:?} {readers:?} {pipeliner:?}"
    );
    life.violations.push_named("ql-stall", text);
    life.stalled = true;
    None
}

fn spent(rig: &Rig) -> bool {
    rig.verbs.left == 0
        && rig.verbs.flight.is_none()
        && rig.writers.iter().all(|writer| writer.left == 0 && writer.sent.is_none())
        && rig.readers.iter().all(|reader| reader.left == 0 && reader.idle())
        && rig.pipeliner.idle()
}

/// One step under the watch, then every client's reply read and judged.
fn turn(life: &mut Life, rig: &mut Rig) -> bool {
    let verb = rig.verbs.in_flight(&rig.watch);
    let writes = rig.writers.iter().any(|writer| writer.sent.is_some());
    let asks = rig.readers.iter().any(Reader::in_flight) || rig.pipeliner.in_flight();
    let clients = [writes.then_some(Command::Write), asks.then_some(Command::Query), verb];
    rig.watch.in_flight = clients.into_iter().flatten().collect();
    if !life.step_watched(Some(&mut rig.watch)) {
        return false;
    }
    rig.verbs.read(life, &mut rig.watch);
    for writer in &mut rig.writers {
        writer.read(life, rig.ns, &mut rig.watch);
    }
    for reader in &mut rig.readers {
        reader.read(life, &mut rig.watch, &mut rig.counts.pages_struck);
    }
    rig.pipeliner.read(life, &mut rig.watch);
    true
}
