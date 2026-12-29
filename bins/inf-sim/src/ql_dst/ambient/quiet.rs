//! The faults off: what stands is what the documents and the answered verbs
//! say. A tree is read against its cell's documents before anything repairs
//! it, and again once every copy serves.

use std::path::Path;

use inf_foundation::time::Clock;
use inf_store::{NsCatalog, RebuildRequest};

use super::super::judge::{self, Ending, Open};
use super::super::{DIR, Life, Page, WAIT_STEPS_MAX};
use super::clients::{FORMS, form};
use super::verbs::{self, Held, Row, Verb, declared, held_on, listed};
use super::{NS, Rig};
use crate::index_truth;

/// Reads of the catalog one check may take.
const CATALOG_READS_MAX: u32 = 16;

/// Polls, then steps under the watch, until `poll` yields: `ql-stall` past
/// `WAIT_STEPS_MAX`.
pub(super) fn until<T>(
    life: &mut Life,
    rig: &mut Rig,
    what: &str,
    mut poll: impl FnMut(&mut Life, &mut Rig) -> Option<T>,
) -> Option<T> {
    for _ in 0..WAIT_STEPS_MAX {
        if let Some(value) = poll(life, rig) {
            return Some(value);
        }
        if !life.step_watched(Some(&mut rig.watch)) {
            return None;
        }
    }
    let copies: Vec<_> = rig.watch.copies().filter(|(_, _, copy)| !copy.serves()).collect();
    life.violations.push_named("ql-stall", format!("{what}: past its bound; {copies:?}"));
    life.stalled = true;
    None
}

/// One command and its reply under the watch.
fn call(life: &mut Life, rig: &mut Rig, conn: usize, argv: &[Vec<u8>]) -> Option<Vec<u8>> {
    life.send(conn, argv);
    until(life, rig, "a reply", |life, _| life.recv(conn))
}

/// Steps until no program holds the DDL ticket, every copy read.
pub(super) fn ticket_free(life: &mut Life, rig: &mut Rig) -> bool {
    let started = life.steps;
    let free = until(life, rig, "the DDL ticket", |life, _| {
        (life.steps > started && life.node.control.ddl_holder().is_none()).then_some(())
    });
    free.is_some()
}

/// The quiet point: the programs and the walks end, a parked copy is rebuilt
/// by an operator and a vetoed one by its own cell; then every check.
pub(super) fn quiet(life: &mut Life, rig: &mut Rig) {
    if !settle(life, rig) || !rest(life, rig) {
        return;
    }
    catalog(life, rig, "quiet");
    explain(life, rig);
    trees(life, rig, "quiet");
    control(life, rig);
}

/// Every copy serves. Only a copy that parked waits for an operator.
fn settle(life: &mut Life, rig: &mut Rig) -> bool {
    let conn = life.connect(0);
    for _ in 0..=verbs::NAMES.len() {
        let ended = until(life, rig, "the quiet point", |life, rig| {
            (verbs::NAMES.iter().all(|name| rig.watch.settled(name))
                && life.node.control.ddl_holder().is_none())
            .then_some(())
        });
        if ended.is_none() {
            return false;
        }
        let parked = rig.watch.copies().find(|(_, _, copy)| copy.parked());
        let Some((_, name, _)) = parked else { return true };
        rig.counts.repaired += 1;
        let Some(reply) = call(life, rig, conn, &verbs::argv(Verb::Rebuild, name)) else {
            return false;
        };
        if reply != b"+OK\r\n" {
            let got = String::from_utf8_lossy(&reply).into_owned();
            life.violations.push_named("amb-line", format!("the repair of {name}: {got:?}"));
            return false;
        }
        rig.verbs.adopt(name, held_on(&rig.watch, 0, name));
    }
    life.violations.push_named("ql-stall", "a repaired index parked again".to_owned());
    false
}

/// `amb-rest`: no reservation held, no request standing, and every retired
/// tree freed.
fn rest(life: &mut Life, rig: &mut Rig) -> bool {
    let cells = usize::from(life.cells);
    for cell in 0..cells {
        if life.node.plane(cell).idx_reservation_held() {
            let text = format!("cell {cell} holds a reservation with no ticket held");
            life.violations.push_named("amb-rest", text);
        }
    }
    let freed = until(life, rig, "the reclaim queues", |life, _| {
        let backlog = |cell| life.node.plane(cell).keyspace().idx_reclaim_backlog();
        (0..cells).all(|cell| backlog(cell) == (0, 0)).then_some(())
    });
    for (cell, name, copy) in rig.watch.copies() {
        let ks = life.node.plane(cell).keyspace();
        let request = ks.idx_rebuild_request(rig.ns, copy.id);
        if request != Some(RebuildRequest::None) {
            let text = format!("cell {cell}'s {name} rests with {request:?}");
            life.violations.push_named("amb-rest", text);
        }
    }
    freed.is_some()
}

/// `amb-catalog`: `META`, every cell and `LIST` from every cell hold the
/// model's names, ids and generations. A cell's own rebuild may begin while
/// the lists are read: they are then read again once it ended.
pub(super) fn catalog(life: &mut Life, rig: &mut Rig, when: &str) {
    for _ in 0..CATALOG_READS_MAX {
        let started = life.steps;
        let fault = catalog_fault(life, rig);
        let moved = verbs::NAMES.iter().any(|name| rig.watch.moved(name, started + 1));
        if !moved {
            if let Some(why) = fault {
                life.violations.push_named("amb-catalog", format!("{when}: {why}"));
                return;
            }
            // A cell's own rebuild accepted here is what the next round, with
            // no strike to excuse it, starts from.
            for name in verbs::NAMES {
                rig.verbs.adopt(name, held_on(&rig.watch, 0, name));
            }
            return;
        }
        if !ticket_free(life, rig) {
            return;
        }
    }
    let text = format!("{when}: the indexes moved in {CATALOG_READS_MAX} reads of them");
    life.violations.push_named("ql-stall", text);
}

fn catalog_fault(life: &mut Life, rig: &mut Rig) -> Option<String> {
    let mut want: Vec<Row> = Vec::new();
    for (&name, held) in &rig.verbs.held {
        let now = held_on(&rig.watch, 0, name);
        if !now.is_some_and(|now| held.stands_as(now, rig.watch.strikes.degraded())) {
            return Some(format!("cell 0 holds {name} as {now:?}, the model {held:?}"));
        }
        let generation = now.map_or(held.generation, |now| now.generation);
        want.push(Row { name: name.to_owned(), id: held.id.0, generation });
    }
    want.sort();
    let of_meta = meta(life);
    if of_meta != want {
        return Some(format!("META holds {of_meta:?}, the model {want:?}"));
    }
    for cell in 0..usize::from(life.cells) {
        let conn = life.connect(cell);
        let reply = call(life, rig, conn, &verbs::argv(Verb::List, ""))?;
        let mut lists = listed(&reply).unwrap_or_default();
        lists.iter_mut().for_each(|rows| rows.sort());
        if lists.len() != usize::from(life.cells) || lists.iter().any(|rows| *rows != want) {
            return Some(format!("LIST from cell {cell} answers {lists:?}, owed {want:?}"));
        }
    }
    None
}

/// The indexes `META` holds, in name order; none where it holds no catalog.
fn meta(life: &Life) -> Vec<Row> {
    let payload = inf_log::meta::read_meta(&life.disk, Path::new(DIR)).ok().flatten();
    let catalog = payload.and_then(|payload| NsCatalog::decode(&payload).ok());
    let entries = catalog.iter().flat_map(|catalog| &catalog.index.entries);
    let row = |spec: &inf_store::IndexSpec| Row {
        name: String::from_utf8_lossy(&spec.name).into_owned(),
        id: spec.id.0,
        generation: spec.generation,
    };
    let mut rows: Vec<Row> = entries.map(row).collect();
    rows.sort();
    rows
}

/// `EXPLAIN` from every cell names the index the model holds.
fn explain(life: &mut Life, rig: &mut Rig) {
    let held: Vec<(&str, Held)> = rig.verbs.held.iter().map(|(&n, &held)| (n, held)).collect();
    for cell in 0..usize::from(life.cells) {
        let conn = life.connect(cell);
        for &(name, _) in &held {
            let Some(now) = held_on(&rig.watch, cell, name) else { continue };
            let field = &declared(name).0[2..];
            let edge = if name == "by_p" { "1" } else { "'a'" };
            let text = format!("SELECT * FROM {NS}.{name} WHERE {field} = {edge}");
            let argv = [b"INF.QL".to_vec(), b"EXPLAIN".to_vec(), text.into_bytes()];
            let Some(reply) = call(life, rig, conn, &argv) else { return };
            let reply = String::from_utf8_lossy(&reply).into_owned();
            if !reply.contains(&format!("index={} gen={} ", now.id.0, now.generation)) {
                let text = format!("EXPLAIN of {name} from cell {cell}: {reply:?}, owed {now:?}");
                life.violations.push_named("amb-catalog", text);
            }
        }
    }
}

/// `amb-tree`: every copy that serves holds what its cell's documents
/// derive, in its order. Read once the clock is past every deadline and no
/// store owes a sweep, so an entry of a dead document is a fault.
pub(super) fn trees(life: &mut Life, rig: &mut Rig, when: &str) {
    let ns = rig.ns;
    let swept = until(life, rig, "the stores' sweeps", |life, _| {
        let now_ms = life.now_ms();
        let mut live = vec![0usize; usize::from(life.cells)];
        for (_, history) in life.shadow.keys(ns) {
            let last = history.segments.last().filter(|segment| segment.version.is_some());
            match last.map(|segment| segment.deadline_ms) {
                Some(Some(deadline)) if deadline >= now_ms => return None,
                Some(None) => live[history.cell] += 1,
                Some(Some(_)) | None => {}
            }
        }
        let held = |cell| life.node.plane(cell).keyspace().ns_store(ns).map_or(0, |s| s.len());
        live.iter().enumerate().all(|(cell, &live)| held(cell) == live).then_some(())
    });
    if swept.is_none() {
        return;
    }
    let now = life.clock.now();
    for (cell, name, copy) in rig.watch.copies().filter(|(_, _, copy)| copy.serves()) {
        let (path, _, key_type) = declared(name);
        let ks = life.node.plane(cell).keyspace();
        let truth = index_truth::truth_rows(&ks, ns, path, key_type, now);
        let tree = index_truth::tree_rows(&ks, ns, copy.id, key_type);
        rig.counts.trees += 1;
        rig.counts.trees_struck += u64::from(rig.watch.met_refusal(cell, name));
        if truth != tree {
            let why = index_truth::difference(&truth, &tree);
            life.violations.push_named("amb-tree", format!("{when}: cell {cell}'s {name}: {why}"));
        }
    }
}

/// `ql-control`: each form of a statement, drained with no fault and no
/// write, answers the shadow's set exactly.
fn control(life: &mut Life, rig: &mut Rig) {
    for nth in 0..FORMS {
        let statement = form(life, nth);
        if !rig.verbs.held.contains_key(statement.index) && !statement.is_scan() {
            continue;
        }
        let conn = life.connect(nth % usize::from(life.cells));
        let label = format!("quiet form {nth}");
        let mut open = Open::new(statement, rig.ns, life.mark(), label);
        loop {
            open.sent = life.mark();
            let argv = open.argv();
            let Some(reply) = call(life, rig, conn, &argv) else { return };
            let recv = life.mark();
            let (tally, violations) = (&mut life.tally, &mut life.violations);
            let ending =
                judge::reply(&life.shadow, &mut open, (&reply, &recv), &[], (tally, violations));
            if let Some(page) = Page::parse(&reply) {
                judge::point(&life.shadow, &open, &page, &recv, &mut life.violations);
            }
            let Some(ending) = ending else { continue };
            let (tally, violations) = (&mut life.tally, &mut life.violations);
            judge::ended(&life.shadow, &open, (ending, &recv), true, (tally, violations));
            if ending != Ending::Drained {
                let text = format!("{} ended {ending:?}", open.label);
                life.violations.push_named("ql-control", text);
            }
            break;
        }
    }
}
