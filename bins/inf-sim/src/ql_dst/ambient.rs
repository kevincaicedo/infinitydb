//! `m45-ambient`: the index commands under faults that strike at random
//! (ADR-0215 D2's second half for E5). Every point of [`points::POINTS`] is
//! armed at its odds while clients create, rebuild, drop and query indexes; a
//! reply is judged by the strikes its own span saw (`amb-line`), and with the
//! faults off each cell's trees and catalog by the documents and the replies
//! (`amb-tree`, `amb-catalog`). A run's faults are its seed's.

mod points;
mod report;

use inf_store::{AttachState, IndexKeyType, IndexState, NsId};

use super::{Key, KeyClass, KeyState, Life, QlReport};
use crate::index_truth;
use points::{Command, Strikes};
pub(super) use report::run_cli;
pub use report::{AmbientFold, AmbientReport};

const NS: &str = "qs";
const INDEX: &str = "by_p";
/// Small documents of a life.
const DOCS: usize = 600;
/// `REBUILD`s one storm sends.
const PROGRAMS: u32 = 12;
const REFUSED: &[u8] = b"-OOM index reservation refused\r\n";

/// One life of `m45-ambient`.
pub(super) fn run(seed: u64, cells: u16) -> AmbientReport {
    let mut strikes = Strikes::new(seed);
    let ql = life(seed, cells, &mut strikes);
    AmbientReport::of(ql, &strikes)
}

fn life(seed: u64, cells: u16, strikes: &mut Strikes) -> QlReport {
    let mut life = match Life::boot(seed, cells, 2_000_000) {
        Ok(life) => life,
        Err(why) => {
            let mut report = QlReport { seed, cells, ..Default::default() };
            report.violations.push_named("ql-premise", why);
            return report;
        }
    };
    for i in 0..DOCS {
        let (pk, fields) = (format!("d:{i}").into_bytes(), life.small_fields());
        life.keys.push(Key { pk, class: KeyClass::Regular, state: KeyState::Absent, fields });
    }
    let Some(ns) = life.setup(NS) else { return life.finish(&[]) };
    strikes.arm();
    storm(&mut life, ns, strikes);
    strikes.disarm();
    quiet(&mut life, ns);
    life.finish(&[])
}

/// The index's generation on `cell`.
fn generation(life: &Life, cell: usize, ns: NsId) -> Option<u64> {
    let ks = life.node.plane(cell).keyspace();
    ks.idx_registry().get(ns, INDEX.as_bytes()).map(|spec| spec.generation)
}

/// `REBUILD`s one after another, each answered `+OK`, a new generation on
/// every cell, or refused by a strike inside its own span, nothing moved.
fn storm(life: &mut Life, ns: NsId, strikes: &mut Strikes) {
    let conn = life.connect(0);
    let argv: [&[u8]; 5] = [b"INF.IDX", b"REBUILD", INDEX.as_bytes(), b"ON", NS.as_bytes()];
    for _ in 0..PROGRAMS {
        let (sent, before) = (life.steps, generation(life, 0, ns));
        life.conns[conn].send(&mut life.node, &argv);
        let reply = life.until("a REBUILD", super::WAIT_STEPS_MAX, |life| {
            strikes.after_step(life.steps, &[Command::Rebuild]);
            life.recv(conn)
        });
        let Some(reply) = reply else { return };
        let struck = strikes.since(inf_store::fault::IDX_VALIDATE_REFUSE, sent);
        let moved = generation(life, 0, ns) != before;
        let legal = match reply.as_slice() {
            b"+OK\r\n" => moved,
            REFUSED => struck && !moved,
            _ => false,
        };
        if !legal {
            let got = String::from_utf8_lossy(&reply).into_owned();
            let text = format!("REBUILD answered {got:?}: struck {struck}, moved {moved}");
            life.violations.push_named("amb-line", text);
        }
    }
}

/// The faults off: every copy converges, and each cell's tree is what the
/// cell's documents derive, at one generation the catalog names.
fn quiet(life: &mut Life, ns: NsId) {
    let cells = usize::from(life.cells);
    let settled = life.wait("the quiet point", super::WAIT_STEPS_MAX, |life| {
        life.node.control.ddl_holder().is_none() && (0..cells).all(|c| serves(life, c, ns))
    });
    if !settled {
        return;
    }
    let wanted = generation(life, 0, ns);
    for cell in 0..cells {
        let ks = life.node.plane(cell).keyspace();
        let Some(spec) = ks.idx_registry().get(ns, INDEX.as_bytes()) else { return };
        let (id, held) = (spec.id, Some(spec.generation));
        let now = inf_foundation::time::Clock::now(&*life.clock);
        let truth = index_truth::truth_rows(&ks, ns, "$.p", IndexKeyType::I64, now);
        let tree = index_truth::tree_rows(&ks, ns, id, IndexKeyType::I64);
        let differs = (truth != tree).then(|| index_truth::difference(&truth, &tree));
        if held != wanted {
            let text = format!("cell {cell} holds generation {held:?}, cell 0 {wanted:?}");
            life.violations.push_named("amb-catalog", text);
        }
        if let Some(why) = differs {
            life.violations.push_named("amb-tree", format!("cell {cell} {INDEX}: {why}"));
        }
    }
}

/// Whether `cell`'s copy serves: its replica `Ready`, its tree converged.
fn serves(life: &Life, cell: usize, ns: NsId) -> bool {
    let ks = life.node.plane(cell).keyspace();
    let Some(spec) = ks.idx_registry().get(ns, INDEX.as_bytes()) else { return false };
    spec.state == IndexState::Ready && ks.idx_phase(ns, spec.id) == Some(AttachState::Converged)
}
