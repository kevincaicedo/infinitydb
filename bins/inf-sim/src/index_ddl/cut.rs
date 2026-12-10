//! `m45-ddl-cut` (ADR-0216 D3 to D8, ADR-0227 D21 rules 5 and 6): one life a
//! seed, and one power cut in it at a point the seed draws from the stages of
//! `INF.IDX`'s programs. The life declares `a` and `b` on an `everysec`
//! namespace, drops `b` (so the boot's counters cannot be read back from the
//! records), then runs one verb (`CREATE c`, `DROP a` or `REBUILD a`) from a
//! drawn cell and cuts it:
//!
//! | Stage | Where the cut lands | The verb after the boot |
//! |---|---|---|
//! | reserved | the first step a validate leg's reservation stands | as `META` holds it |
//! | before-swap | the writer's acceptance, before the `META` swap | not done; no reply |
//! | after-swap | the same, after the swap, before the answer | done; no reply |
//! | apply-legs | one cell applied the verb, another not yet | done |
//! | reclaim | a `DROP`'s tree still in a cell's reclaim queue | done; the queue empty |
//! | walking | a drawn step after the swap: a walk, the wait for the log, the flip | done |
//!
//! The checks, at the cut and after its boot:
//! - at the cut, a copy of an index `META` reads `Ready` at its generation
//!   has its walk's end durable in its log (no word waits for it), and a
//!   reply came only for a verb `META` holds;
//! - at the boot, each copy is kept over its documents (`was_ready`) exactly
//!   where `META` reads `Ready`;
//! - after the boot and writes during its walks, the fleet agrees with the
//!   model at a quiet point: the catalog, each cell's rows and the board
//!   (the parent's comparison), and `LIST`;
//! - each tree, once `Ready`, is its cell's documents;
//! - a `CREATE` of another name after the boot takes a pair `META` never
//!   named before (ADR-0216 D4).
//!
//! A stage whose window the life passed in one step lands `Missed` and is
//! cut where the life stands; the sweep's fold requires each point drawn
//! often enough to land inside its window somewhere in its shard.

use crate::driver::Clause;
use std::collections::BTreeSet;

use inf_foundation::CellId;
use inf_foundation::fault::{self, FaultSpec};
use inf_foundation::rng::Entropy;
use inf_store::{IndexCatalog, IndexState, NsId};

use inf_server::fault::{CATALOG_CUT_AFTER_SWAP, CATALOG_CUT_BEFORE_SWAP};

use super::{DdlReport, DdlScenario, Node, PATH, Run, STEPS_MAX, create_argv, meta, quiet};
use crate::durable::{MiniClient, TraceObserver};
use crate::resp::{Reply, parse_reply};

const NS: &[u8] = b"dc";
/// Steps a `walking` cut may land after the verb's reply: past one
/// `everysec` sync at the scenario's mean step (about 1 ms), so the draw
/// spans the walk, the wait for the log and the flip.
const WALK_STEPS_MAX: u64 = 1_600;
/// Steps after a reply a reclamation may still begin in.
const RECLAIM_WAIT_STEPS: u64 = 64;
/// The documents of a wide corpus.
const WIDE_DOCS: u64 = 6_000;
/// A wide document's `tag`: its tree's key, near [`WIDE_TAG_BYTES`] bytes.
const WIDE_TAG_BYTES: usize = 120;
/// Documents a corpus batch sends before it reads their replies.
const LOAD_PIPELINE: u64 = 64;
/// Writes sent while the boot's walks run.
const REWALK_WRITES: u64 = 8;
/// Steps between two writes while a `walking` cut's steps run.
const WALK_WRITE_STRIDE: u64 = 16;

/// Where a drawn cut landed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Landing {
    /// Inside the stage's window.
    Exact,
    /// The window passed within one step: cut where the life stood.
    Missed,
    /// A `walking` cut, with a copy still walking.
    Walk,
    /// A `walking` cut, a converged copy's word waiting for its log.
    Log,
    /// A `walking` cut after the flip made `Ready` durable.
    Flipped,
}

/// A life's corpus: the scenario's documents, or a `reclaim` or `walking`
/// cut's, whose wide keys give each tree more chunks than a tick's trim
/// budget frees, and whose count spans a walk over many ticks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Corpus {
    Narrow,
    Wide,
}

impl Corpus {
    fn doc(self, i: u64) -> Vec<u8> {
        match self {
            Corpus::Narrow => super::doc_of(i),
            Corpus::Wide => {
                let tag = format!("w{i:06}-{}", "x".repeat(WIDE_TAG_BYTES));
                format!(r#"{{"price":{},"tag":"{tag}"}}"#, i % 89).into_bytes()
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Reserved,
    BeforeSwap,
    AfterSwap,
    ApplyLegs,
    Reclaim,
    Walking,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verb {
    Create,
    Drop,
    Rebuild,
}

/// The drawn cut points: each stage of a program a crash can cut, and the
/// walk's window. A `CREATE` cut before its swap is followed, as every cut
/// is, by a `CREATE` of another name. Only a `DROP` retires a tree to the
/// reclaim queue.
const POINTS: [(&str, Stage, Verb); 15] = [
    ("reserved/create", Stage::Reserved, Verb::Create),
    ("reserved/drop", Stage::Reserved, Verb::Drop),
    ("reserved/rebuild", Stage::Reserved, Verb::Rebuild),
    ("before-swap/create", Stage::BeforeSwap, Verb::Create),
    ("before-swap/drop", Stage::BeforeSwap, Verb::Drop),
    ("before-swap/rebuild", Stage::BeforeSwap, Verb::Rebuild),
    ("after-swap/create", Stage::AfterSwap, Verb::Create),
    ("after-swap/drop", Stage::AfterSwap, Verb::Drop),
    ("after-swap/rebuild", Stage::AfterSwap, Verb::Rebuild),
    ("apply-legs/create", Stage::ApplyLegs, Verb::Create),
    ("apply-legs/drop", Stage::ApplyLegs, Verb::Drop),
    ("apply-legs/rebuild", Stage::ApplyLegs, Verb::Rebuild),
    ("reclaim/drop", Stage::Reclaim, Verb::Drop),
    ("walking/create", Stage::Walking, Verb::Create),
    ("walking/rebuild", Stage::Walking, Verb::Rebuild),
];

/// Every drawn point's label, in the draw's order: the fold's rows.
pub const CUT_POINTS: [&str; 15] = {
    let mut labels = [""; 15];
    let mut i = 0;
    while i < POINTS.len() {
        labels[i] = POINTS[i].0;
        i += 1;
    }
    labels
};

fn verb_argv(verb: Verb) -> Vec<&'static [u8]> {
    match verb {
        Verb::Create => create_argv(b"c", NS, PATH).to_vec(),
        Verb::Drop => vec![b"INF.IDX", b"DROP", b"a", b"ON", NS],
        Verb::Rebuild => vec![b"INF.IDX", b"REBUILD", b"a", b"ON", NS],
    }
}

/// The verb's effect on the model, once its delta is durable.
fn model_verb(run: &mut Run<'_>, verb: Verb, ns: NsId) {
    match verb {
        Verb::Create => {
            run.model.create(b"c", ns);
        }
        Verb::Drop => {
            run.model.live.remove(b"a".as_slice());
        }
        Verb::Rebuild => run.model.rebuild(b"a"),
    }
}

/// The book as `META` holds it now: what a boot would read.
fn book(run: &Run<'_>) -> Option<IndexCatalog> {
    meta(&run.disk).map(|catalog| catalog.index)
}

/// Every pair `META` holds, into the life's named set.
fn note_named(run: &Run<'_>, named: &mut BTreeSet<(u32, u64)>) {
    if let Some(book) = book(run) {
        named.extend(book.entries.iter().map(|spec| (spec.id.0, spec.generation)));
    }
}

#[must_use]
pub fn run_ddl_cut_scenario(scenario: &DdlScenario) -> DdlReport {
    let observer = TraceObserver::default();
    let mut report = super::run_observed(scenario, observer.clone(), life);
    report.state_hash = observer.seal().state_hash;
    report
}

fn life(run: &mut Run<'_>, mut node: Node) {
    let (label, stage, verb) = POINTS[(run.rng.next_u64() % POINTS.len() as u64) as usize];
    let origin = (run.rng.next_u64() % u64::from(run.scenario.cells)) as usize;
    run.trace.extend_from_slice(label.as_bytes());
    // A reclamation spans steps only where a tick's trim budget cannot free
    // the retired tree whole: wide keys, so the tree holds that many chunks.
    // A walk spans steps only over a corpus more ticks walk than a narrow
    // one's few: the same wide corpus, so a walking cut lands mid-walk.
    let corpus = match stage {
        Stage::Reclaim | Stage::Walking => Corpus::Wide,
        Stage::Reserved | Stage::BeforeSwap | Stage::AfterSwap | Stage::ApplyLegs => Corpus::Narrow,
    };
    let mut named = BTreeSet::new();
    let Some(ns) = prehistory(run, &mut node, corpus, &mut named) else { return };
    let mut client = MiniClient::connect(&mut node, origin);
    let used = run.call(&mut node, &mut client, &[b"INF.NS", b"USE", NS]);
    run.expect_reply("cut: ns use", &used, b"+OK\r\n");
    let before = book(run);
    let Some(landing) = land(run, &mut node, &mut client, stage, verb, ns) else { return };
    run.report.landing = Some((label, landing));
    let moved = book(run) != before;
    let durable = match stage {
        Stage::Reserved => moved,
        Stage::BeforeSwap => false,
        Stage::AfterSwap | Stage::ApplyLegs | Stage::Reclaim | Stage::Walking => true,
    };
    if moved != durable {
        run.report.violations.push(
            Clause::named(label),
            format!("{label}: META moved {moved}, the stage's {durable}"),
        );
    }
    // The verb's reply, if it came, came over a durable delta.
    let answered = client.recv(&mut node);
    if answered.is_some() && !durable {
        run.report
            .violations
            .push(Clause::named(label), format!("{label}: answered {answered:?} before its swap"));
    }
    if durable && stage != Stage::Walking {
        model_verb(run, verb, ns);
    }
    // The book a boot reads: the swap is synced, so the cut keeps it.
    let Some(at_cut) = book(run) else {
        return run
            .report
            .violations
            .push(Clause::named(label), format!("{label}: META unreadable at the cut"));
    };
    at_the_cut(run, &node, label, &at_cut);
    note_named(run, &mut named);
    drop(client);
    fault::disarm_all();
    let Some(node) = run.cut(node, label) else { return };
    was_ready_at_boot(run, &node, label, &at_cut);
    after_the_boot(run, node, ns, label, &named);
}

/// `a` and `b` declared and `Ready`, then `b` dropped and freed: the top id
/// and generation retired, so a boot that read its counters back from the
/// records would name `b`'s pair again.
fn prehistory(
    run: &mut Run<'_>,
    node: &mut Node,
    corpus: Corpus,
    named: &mut BTreeSet<(u32, u64)>,
) -> Option<NsId> {
    let mut c0 = MiniClient::connect(node, 0);
    let argv: [&[u8]; 7] = [b"INF.NS", b"CREATE", NS, b"MODE", b"durable", b"FSYNC", b"everysec"];
    let created = run.call(node, &mut c0, &argv);
    run.expect_reply("prehistory: ns create", &created, b"+OK\r\n");
    let used = run.call(node, &mut c0, &[b"INF.NS", b"USE", NS]);
    run.expect_reply("prehistory: ns use", &used, b"+OK\r\n");
    load(run, node, &mut c0, corpus)?;
    let ns = super::ns_id(node, NS)?;
    if let Some(book) = book(run) {
        run.model.next_id = book.next_id;
        run.model.next_generation = book.next_generation;
    }
    for name in [b"a".as_slice(), b"b"] {
        let reply = run.call(node, &mut c0, &create_argv(name, NS, PATH));
        run.expect_reply("prehistory: create", &reply, b"+OK\r\n");
        run.model.create(name, ns);
    }
    quiet(run, node, "prehistory: created");
    note_named(run, named);
    let reply = run.call(node, &mut c0, &[b"INF.IDX", b"DROP", b"b", b"ON", NS]);
    run.expect_reply("prehistory: drop", &reply, b"+OK\r\n");
    run.model.live.remove(b"b".as_slice());
    let cells = usize::from(run.scenario.cells);
    let freed =
        |node: &Node| (0..cells).all(|c| node.plane(c).keyspace().idx_reclaim_backlog() == (0, 0));
    run.until(node, "prehistory: reclaim", freed);
    quiet(run, node, "prehistory: dropped");
    (!run.red()).then_some(ns)
}

/// Writes the corpus [`LOAD_PIPELINE`] documents at a time, each batch
/// sent whole before its replies are read.
fn load(run: &mut Run<'_>, node: &mut Node, client: &mut MiniClient, corpus: Corpus) -> Option<()> {
    let docs = match corpus {
        Corpus::Narrow => run.scenario.docs,
        Corpus::Wide => WIDE_DOCS,
    };
    let mut next = 0;
    while next < docs {
        let end = (next + LOAD_PIPELINE).min(docs);
        for i in next..end {
            client.send(node, &[b"JSON.SET", &super::key_of(i), b"$", &corpus.doc(i)]);
        }
        let mut replies = 0;
        for _ in 0..STEPS_MAX {
            while let Some(reply) = client.recv(node) {
                if reply != b"+OK\r\n" {
                    run.report
                        .violations
                        .push(Clause::here(), format!("prehistory: a load answered {reply:?}"));
                    return None;
                }
                replies += 1;
            }
            if replies == end - next || !run.step(node) {
                break;
            }
        }
        if replies != end - next {
            run.report.violations.push(Clause::here(), "prehistory: the load stalled".into());
            return None;
        }
        next = end;
    }
    Some(())
}

/// Runs the verb to its drawn stage. `None` is a red that ends the life.
fn land(
    run: &mut Run<'_>,
    node: &mut Node,
    client: &mut MiniClient,
    stage: Stage,
    verb: Verb,
    ns: NsId,
) -> Option<Landing> {
    let cells = usize::from(run.scenario.cells);
    match stage {
        Stage::BeforeSwap => fault_cut(run, node, client, verb, CATALOG_CUT_BEFORE_SWAP),
        Stage::AfterSwap => fault_cut(run, node, client, verb, CATALOG_CUT_AFTER_SWAP),
        Stage::Reserved => {
            client.send(node, &verb_argv(verb));
            let held = move |node: &Node| (0..cells).any(|c| node.plane(c).idx_reservation_held());
            window(run, node, client, held, 0)
        }
        Stage::ApplyLegs => {
            let before = run.model.live.get(b"a".as_slice()).map_or(0, |a| a.generation);
            client.send(node, &verb_argv(verb));
            let partial = move |node: &Node| {
                let applied = (0..cells).filter(|&c| applied(node, c, verb, before)).count();
                (1..cells).contains(&applied)
            };
            window(run, node, client, partial, 0)
        }
        Stage::Reclaim => {
            client.send(node, &verb_argv(verb));
            let freeing = move |node: &Node| {
                (0..cells).any(|c| node.plane(c).keyspace().idx_reclaim_backlog() != (0, 0))
            };
            window(run, node, client, freeing, RECLAIM_WAIT_STEPS)
        }
        Stage::Walking => walking(run, node, client, verb, ns),
    }
}

/// Whether `cell`'s registry shows the verb applied.
fn applied(node: &Node, cell: usize, verb: Verb, generation_before: u64) -> bool {
    let ks = node.plane(cell).keyspace();
    let registry = ks.idx_registry();
    let a = registry.iter().find(|spec| spec.name == b"a");
    match verb {
        Verb::Create => registry.iter().any(|spec| spec.name == b"c"),
        Verb::Drop => a.is_none(),
        Verb::Rebuild => a.is_some_and(|spec| spec.generation != generation_before),
    }
}

/// Arms `point` at the verb's acceptance, the next the writer makes from a
/// quiet node, and steps to it: the drain returns the cut as its error, as a
/// power cut there would stop the writer.
fn fault_cut(
    run: &mut Run<'_>,
    node: &mut Node,
    client: &mut MiniClient,
    verb: Verb,
    point: &'static str,
) -> Option<Landing> {
    let fired = fault::fired(point);
    fault::arm(point, FaultSpec::Nth(1));
    client.send(node, &verb_argv(verb));
    for _ in 0..STEPS_MAX {
        if client.recv(node).is_some() {
            run.report
                .violations
                .push(Clause::named(point), format!("{point}: the verb answered before its cut"));
            return None;
        }
        run.report.scheduler_steps += 1;
        match node.step(&mut run.rng, &run.clock, &run.disk, run.scenario.step_ns_max) {
            Ok(()) => {}
            Err(_) if fault::fired(point) > fired => return Some(Landing::Exact),
            Err(err) => {
                run.report
                    .violations
                    .push(Clause::named(point), format!("{point}: step failed: {err}"));
                return None;
            }
        }
    }
    run.report.violations.push(Clause::named(point), format!("{point}: the cut never fired"));
    None
}

/// Steps until `inside` holds, the window's first step, or until the verb's
/// reply and `grace` steps more pass without it: `Missed`.
fn window(
    run: &mut Run<'_>,
    node: &mut Node,
    client: &mut MiniClient,
    inside: impl Fn(&Node) -> bool,
    grace: u64,
) -> Option<Landing> {
    let mut after_reply = None;
    for _ in 0..STEPS_MAX {
        if inside(node) {
            return Some(Landing::Exact);
        }
        if after_reply.is_none() && client.recv(node).is_some() {
            after_reply = Some(0);
        }
        if let Some(steps) = after_reply.as_mut() {
            if *steps >= grace {
                return Some(Landing::Missed);
            }
            *steps += 1;
        }
        if !run.step(node) {
            return None;
        }
    }
    run.report.violations.push(Clause::here(), "cut: the verb never answered".into());
    None
}

/// The verb's swap, then a drawn count of steps with a write every
/// [`WALK_WRITE_STRIDE`] of them, so a walk's end lies past the log's durable
/// end until the next `everysec` sync: the cut lands in a walk, in the wait
/// for that sync, or after the flip. The reply comes among those steps.
fn walking(
    run: &mut Run<'_>,
    node: &mut Node,
    client: &mut MiniClient,
    verb: Verb,
    ns: NsId,
) -> Option<Landing> {
    let mut writers = [MiniClient::connect(node, 0), MiniClient::connect(node, 1)];
    for writer in &mut writers {
        let used = run.call(node, writer, &[b"INF.NS", b"USE", NS]);
        run.expect_reply("walking: ns use", &used, b"+OK\r\n");
    }
    let before = book(run);
    client.send(node, &verb_argv(verb));
    let disk = run.disk.clone();
    let swapped = move |_: &Node| meta(&disk).map(|catalog| catalog.index) != before;
    if !run.until(node, "walking: the verb's swap", swapped) {
        return None;
    }
    model_verb(run, verb, ns);
    let name: &[u8] = if verb == Verb::Create { b"c" } else { b"a" };
    let expect = *run.model.live.get(name)?;
    let cells = usize::from(run.scenario.cells);
    // Half the draws cut at the first step a copy of the pair walks, so a
    // walk's few ticks are met as often as the log's wait and the flip.
    let mid_walk = run.rng.next_u64().is_multiple_of(2);
    let steps = if mid_walk { WALK_STEPS_MAX } else { run.rng.next_u64() % WALK_STEPS_MAX };
    let walks = |node: &Node| {
        (0..cells).any(|c| {
            let progress = node.plane(c).keyspace().idx_backfill_progress();
            progress.iter().any(|row| {
                (row.id, row.generation) == (expect.id, expect.generation)
                    && row.phase == inf_store::BackfillPhase::Walking
            })
        })
    };
    for step in 0..steps {
        if mid_walk && walks(node) {
            break;
        }
        if step % WALK_WRITE_STRIDE == 0 {
            let [w0, w1] = &mut writers;
            write_one(run, node, w0, w1, "walking");
        } else if !run.step(node) {
            return None;
        }
    }
    let pair = (expect.id, expect.generation);
    let flipped = book(run).is_some_and(|book| {
        let ready = |s: &&inf_store::IndexSpec| s.state == IndexState::Ready;
        book.entries.iter().filter(ready).any(|s| (s.id, s.generation) == pair)
    });
    let waits = (0..cells).any(|c| node.plane(c).keyspace().idx_word_waits_log(ns, expect.id));
    Some(match (flipped, waits) {
        (true, _) => Landing::Flipped,
        (false, true) => Landing::Log,
        (false, false) => Landing::Walk,
    })
}

/// At the cut: a copy of an index `META` reads `Ready` at its generation has
/// its walk's end durable (ADR-0227 D21 rule 5): the boot keeps it
/// (`was_ready`) only over that end. The watermark is the durable plane's
/// own, not the copy the tick hands the keyspace, which this check judges.
fn at_the_cut(run: &mut Run<'_>, node: &Node, label: &'static str, book: &IndexCatalog) {
    for spec in book.entries.iter().filter(|spec| spec.state == IndexState::Ready) {
        for cell in 0..usize::from(run.scenario.cells) {
            let durable = node.plane(cell).durable_seq().unwrap_or(0);
            let ks = node.plane(cell).keyspace();
            let same = ks.idx_registry().get_by_id(spec.id).map(|s| s.generation);
            let unsynced = ks.idx_walk_end(spec.ns, spec.id).is_some_and(|end| end > durable);
            if same == Some(spec.generation) && unsynced {
                run.report.violations.push(
                    Clause::here(),
                    format!(
                        "was-ready-unsynced: {label}: META reads {:?} Ready while cell {cell}'s \
                     walk end is not durable",
                        String::from_utf8_lossy(&spec.name)
                    ),
                );
            }
        }
    }
}

fn after_the_boot(
    run: &mut Run<'_>,
    mut node: Node,
    ns: NsId,
    label: &'static str,
    named: &BTreeSet<(u32, u64)>,
) {
    let mut c0 = MiniClient::connect(&mut node, 0);
    let mut c1 = MiniClient::connect(&mut node, 1);
    for client in [&mut c0, &mut c1] {
        let used = run.call(&mut node, client, &[b"INF.NS", b"USE", NS]);
        run.expect_reply("boot: ns use", &used, b"+OK\r\n");
    }
    rewalk_writes(run, &mut node, &mut c0, &mut c1);
    quiet(run, &mut node, "boot");
    list_agrees(run, &mut node, &mut c0, "boot");
    if run.red() {
        return;
    }
    // A CREATE of another name: a pair META never named (ADR-0216 D4).
    let reply = run.call(&mut node, &mut c0, &create_argv(b"z", NS, PATH));
    run.expect_reply("create-after-cut", &reply, b"+OK\r\n");
    run.model.create(b"z", ns);
    // The pair the writer issued, as `META` holds it once the reply came.
    let issued = book(run).and_then(|book| {
        let z = book.entries.iter().find(|spec| spec.name == b"z");
        z.map(|spec| (spec.id.0, spec.generation))
    });
    match issued {
        Some(pair) if named.contains(&pair) => run.report.violations.push(
            Clause::here(),
            format!(
                "pair-reused: {label}: z takes id {} at generation {}, a pair META named before",
                pair.0, pair.1
            ),
        ),
        Some(_) => {}
        None => run
            .report
            .violations
            .push(Clause::here(), format!("create-after-cut: {label}: META lacks z")),
    }
    if run.red() {
        return;
    }
    quiet(run, &mut node, "create-after-cut");
    list_agrees(run, &mut node, &mut c0, "create-after-cut");
}

/// At the boot each copy is kept (`was_ready`) exactly where the `META` the
/// boot read reads `Ready`.
fn was_ready_at_boot(run: &mut Run<'_>, node: &Node, label: &'static str, book: &IndexCatalog) {
    for spec in &book.entries {
        for cell in 0..usize::from(run.scenario.cells) {
            let kept = node.plane(cell).keyspace().idx_registry().was_ready(spec.id);
            if kept != Some(spec.state == IndexState::Ready) {
                run.report.violations.push(
                    Clause::here(),
                    format!(
                        "was-ready: {label}: cell {cell} boots {:?} kept {kept:?}, META {:?}",
                        String::from_utf8_lossy(&spec.name),
                        spec.state
                    ),
                );
            }
        }
    }
}

/// Deletes and rewrites of drawn documents while the boot's walks run, each
/// through its owner's client.
fn rewalk_writes(run: &mut Run<'_>, node: &mut Node, c0: &mut MiniClient, c1: &mut MiniClient) {
    for _ in 0..REWALK_WRITES {
        write_one(run, node, c0, c1, "boot");
    }
}

/// A delete or a rewrite of a drawn document, through its owner's client.
fn write_one(
    run: &mut Run<'_>,
    node: &mut Node,
    c0: &mut MiniClient,
    c1: &mut MiniClient,
    row: &'static str,
) {
    let i = run.rng.next_u64() % run.scenario.docs;
    let key = super::key_of(i);
    let client = if run.router.is_local(&key, CellId(0)) { c0 } else { c1 };
    let reply = if run.rng.next_u64().is_multiple_of(2) {
        run.call(node, client, &[b"DEL", &key])
    } else {
        let doc = super::doc_of(i + 7);
        run.call(node, client, &[b"JSON.SET", &key, b"$", &doc])
    };
    if reply.first() == Some(&b'-') {
        run.report
            .violations
            .push(Clause::named(row), format!("{row}: a write answered {reply:?}"));
    }
}

/// A `LIST` row as the check reads it: name, id, generation, state.
type ListRow = (Vec<u8>, i64, i64, Vec<u8>);

/// `LIST`, one element a cell: each cell's rows are the model's indexes,
/// each `Ready` at its pair, and no cell frees a retired tree at rest.
fn list_agrees(run: &mut Run<'_>, node: &mut Node, client: &mut MiniClient, row: &'static str) {
    let reply = run.call(node, client, &[b"INF.IDX", b"LIST"]);
    let want: BTreeSet<ListRow> = run
        .model
        .live
        .iter()
        .map(|(name, e)| {
            let state = IndexState::Ready.name().as_bytes().to_vec();
            (name.clone(), i64::from(e.id.0), e.generation as i64, state)
        })
        .collect();
    let Reply::Array(cells) = parse_reply(&reply) else {
        return run
            .report
            .violations
            .push(Clause::here(), format!("list: {row}: answered {reply:?}"));
    };
    if cells.len() != usize::from(run.scenario.cells) {
        run.report.violations.push(Clause::here(), format!("list: {row}: {} cells", cells.len()));
    }
    for element in &cells {
        let (cell, rows, reclaim) = match element {
            Reply::Array(parts) if parts.len() == 3 => (&parts[0], &parts[1], &parts[2]),
            other @ (Reply::Array(_)
            | Reply::Simple(_)
            | Reply::Error(_)
            | Reply::Int(_)
            | Reply::Bulk(_)
            | Reply::Nil) => {
                return run
                    .report
                    .violations
                    .push(Clause::here(), format!("list: {row}: {other:?}"));
            }
        };
        let got = list_rows(rows);
        if got.as_ref() != Some(&want) {
            run.report.violations.push(
                Clause::here(),
                format!("list: {row}: cell {cell:?} lists {got:?}, the model {want:?}"),
            );
        }
        if list_field(reclaim, b"entries") != Some(&Reply::Int(0)) {
            run.report
                .violations
                .push(Clause::here(), format!("list: {row}: cell {cell:?} reclaims {reclaim:?}"));
        }
    }
}

/// A cell's rows as `(name, id, generation, state)`; `None` if malformed.
fn list_rows(rows: &Reply) -> Option<BTreeSet<ListRow>> {
    let Reply::Array(rows) = rows else { return None };
    let mut out = BTreeSet::new();
    for row in rows {
        let bulk = |key: &[u8]| match list_field(row, key) {
            Some(Reply::Bulk(bytes)) => Some(bytes.clone()),
            _ => None,
        };
        let int = |key: &[u8]| match list_field(row, key) {
            Some(Reply::Int(n)) => Some(*n),
            _ => None,
        };
        out.insert((bulk(b"name")?, int(b"id")?, int(b"generation")?, bulk(b"state")?));
    }
    Some(out)
}

/// The value after `key` in a flat key/value array.
fn list_field<'r>(pairs: &'r Reply, key: &[u8]) -> Option<&'r Reply> {
    let Reply::Array(items) = pairs else { return None };
    items.chunks_exact(2).find(|pair| pair[0] == Reply::Bulk(key.to_vec())).map(|pair| &pair[1])
}
