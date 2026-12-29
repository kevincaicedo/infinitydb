//! The index DDL client and its model: the indexes its answered verbs leave,
//! by name, id and generation.

use std::collections::BTreeMap;

use inf_store::{IndexId, IndexKeyType, IndexSpec, IndexState, NsId};

use super::super::{Life, bulk, header};
use super::NS;
use super::points::Command;
use super::watch::Watch;

/// The indexes' names: `by_p` stands from the setup, `by_x` is the first verb's.
pub(super) const NAMES: [&str; 3] = ["by_p", "by_x", "by_t"];

/// `(path, type's name, type)` of an index by its name.
pub(super) fn declared(name: &str) -> (&'static str, &'static str, IndexKeyType) {
    match name {
        "by_p" => ("$.p", "i64", IndexKeyType::I64),
        "by_x" => ("$.x", "string", IndexKeyType::Utf8),
        _ => ("$.t", "string", IndexKeyType::Utf8),
    }
}

/// An index as an answered verb left it. A cell's own rebuild, asked by a
/// degrade, moves the generation past this one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Held {
    pub(super) id: IndexId,
    pub(super) generation: u64,
}

impl Held {
    /// Whether `now` is this index: its id, and its generation or, where a
    /// cell may have asked its own rebuild, a later one.
    pub(super) fn stands_as(self, now: Held, own_rebuilds: bool) -> bool {
        let past = own_rebuilds && now.generation > self.generation;
        now.id == self.id && (now.generation == self.generation || past)
    }
}

/// Whether `now` is what `held` says stands: that index, or none.
pub(super) fn stands(held: Option<Held>, now: Option<Held>, own_rebuilds: bool) -> bool {
    match (held, now) {
        (None, None) => true,
        (Some(held), Some(now)) => held.stands_as(now, own_rebuilds),
        _ => false,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Verb {
    Create,
    Rebuild,
    Drop,
    List,
}

/// A verb sent and unanswered: the step before which it was sent and the
/// index as the client's cell held it then.
#[derive(Clone, Copy, Debug)]
pub(super) struct Flight {
    pub(super) verb: Verb,
    pub(super) name: &'static str,
    sent: u64,
    pub(super) before: Option<Held>,
}

#[derive(Debug, Default)]
pub(super) struct Verbs {
    pub(super) conn: usize,
    pub(super) left: u32,
    pub(super) think: u64,
    /// The round's first verb is not answered yet: it declares or rebuilds
    /// `by_x`, whose keys are the long ones.
    pub(super) opening: bool,
    pub(super) flight: Option<Flight>,
    /// The model: each index an answered verb left.
    pub(super) held: BTreeMap<&'static str, Held>,
    /// The highest id any cell held: an id is never given twice.
    pub(super) last_id: u32,
    /// The last verb answered `+OK` whose walks may still run.
    walking: Option<(Command, &'static str)>,
}

pub(super) fn argv(verb: Verb, name: &str) -> Vec<Vec<u8>> {
    let (path, type_name, _) = declared(name);
    let words: Vec<&str> = match verb {
        Verb::Create => {
            vec!["INF.IDX", "CREATE", name, "ON", NS, "PATH", path, "TYPE", type_name]
        }
        Verb::Rebuild => vec!["INF.IDX", "REBUILD", name, "ON", NS],
        Verb::Drop => vec!["INF.IDX", "DROP", name, "ON", NS],
        Verb::List => vec!["INF.IDX", "LIST"],
    };
    words.into_iter().map(|word| word.as_bytes().to_vec()).collect()
}

/// `name`'s declaration as a `CREATE`'s apply hands it to a cell.
fn spec(ns: NsId, name: &str, id: u32) -> IndexSpec {
    let (path, _, key_type) = declared(name);
    let program = inf_doc::path::compile(path.as_bytes()).expect("an index path");
    IndexSpec {
        id: IndexId(id),
        generation: 1 << 32,
        ns,
        name: name.as_bytes().to_vec(),
        program: program.as_bytes().to_vec(),
        key_type,
        state: IndexState::Declared,
    }
}

/// The index as `cell`'s copy reads.
pub(super) fn held_on(watch: &Watch, cell: usize, name: &'static str) -> Option<Held> {
    watch.copy(cell, name).map(|copy| Held { id: copy.id, generation: copy.generation })
}

impl Verbs {
    /// What the client has in flight: its verb, or the walks of its last.
    pub(super) fn in_flight(&mut self, watch: &Watch) -> Option<Command> {
        if let Some(flight) = self.flight {
            return match flight.verb {
                Verb::Create => Some(Command::Create),
                Verb::Rebuild => Some(Command::Rebuild),
                Verb::Drop => Some(Command::Drop),
                Verb::List => None,
            };
        }
        let (command, name) = self.walking?;
        let walks = watch.copies().any(|(_, held, copy)| held == name && !copy.serves());
        if !walks {
            self.walking = None;
        }
        walks.then_some(command)
    }

    /// The next verb once the think time is spent: a missing index is created
    /// half the time, else one that stands is rebuilt, dropped or listed; one
    /// draw in sixteen names an index its verb must refuse.
    pub(super) fn send(&mut self, life: &mut Life, watch: &Watch) {
        if self.flight.is_some() || self.left == 0 {
            return;
        }
        if self.think > 0 {
            self.think -= 1;
            return;
        }
        let missing: Vec<&str> =
            NAMES.into_iter().filter(|name| !self.held.contains_key(name)).collect();
        let odd = !self.opening && life.draw(16) == 0;
        let name = NAMES[life.draw(3) as usize];
        let (verb, name) = if self.opening {
            let stands = self.held.contains_key("by_x");
            (if stands { Verb::Rebuild } else { Verb::Create }, "by_x")
        } else if !missing.is_empty() && !odd && life.draw(2) == 0 {
            (Verb::Create, missing[life.draw(missing.len() as u64) as usize])
        } else if odd || self.held.contains_key(name) {
            let verbs =
                [Verb::Rebuild, Verb::Rebuild, Verb::Drop, Verb::Drop, Verb::List, Verb::Create];
            (verbs[life.draw(5 + u64::from(odd)) as usize], name)
        } else {
            return;
        };
        let cell = life.conns[self.conn].cell();
        let before = held_on(watch, cell, name);
        self.flight = Some(Flight { verb, name, sent: life.steps, before });
        self.left -= 1;
        life.send(self.conn, &argv(verb, name));
    }

    /// The verb's reply, judged: `+OK` by what its cell then holds, a refusal
    /// by its strike or by the model, and nothing moved.
    pub(super) fn read(&mut self, life: &mut Life, watch: &mut Watch) {
        let Some(flight) = self.flight else { return };
        let Some(reply) = life.recv(self.conn) else { return };
        self.flight = None;
        self.opening = false;
        self.think = life.draw(120);
        let cell = life.conns[self.conn].cell();
        let now = held_on(watch, cell, flight.name);
        let held = self.held.contains_key(flight.name);
        let legal = match (flight.verb, reply.as_slice()) {
            (Verb::List, _) => return self.judge_list(life, &reply),
            (Verb::Create, b"+OK\r\n") => !held && now.is_some_and(|now| now.id.0 > self.last_id),
            (Verb::Rebuild, b"+OK\r\n") => {
                let past = |held: Held| now.is_some_and(|now| now.generation > held.generation);
                held && flight.before.is_some_and(past)
            }
            (Verb::Drop, b"+OK\r\n") => held && now.is_none(),
            (Verb::Create, b"-ERR index name exists\r\n") => held,
            (Verb::Rebuild | Verb::Drop, b"-ERR unknown index\r\n") => !held,
            (Verb::Create | Verb::Rebuild, b"-OOM index reservation refused\r\n") => {
                self.refused(life, watch, flight)
            }
            _ => false,
        };
        if !legal {
            let (got, verb, name) =
                (String::from_utf8_lossy(&reply).into_owned(), flight.verb, flight.name);
            let text = format!(
                "{verb:?} {name} answered {got:?}: the model has {:?}, the cell {:?} then {now:?}",
                self.held.get(name),
                flight.before
            );
            life.violations.push_named("amb-line", text);
        }
        if reply == b"+OK\r\n" {
            self.answered(flight, now);
        }
    }

    /// An acknowledged verb's index, held as its cell reads it.
    fn answered(&mut self, flight: Flight, now: Option<Held>) {
        match now {
            Some(now) => {
                self.held.insert(flight.name, now);
                self.last_id = self.last_id.max(now.id.0);
                let command = match flight.verb {
                    Verb::Create => Command::Create,
                    Verb::Rebuild | Verb::Drop | Verb::List => Command::Rebuild,
                };
                self.walking = Some((command, flight.name));
            }
            None => {
                self.held.remove(flight.name);
            }
        }
    }

    /// A verb refused by a strike moved nothing: no cell holds what a
    /// `CREATE` named, and each holds what a `REBUILD` named at the generation
    /// it had, or a later one where a cell rebuilt it itself.
    fn refused(&self, life: &mut Life, watch: &mut Watch, flight: Flight) -> bool {
        let struck = watch.strikes.spend(&[inf_store::fault::IDX_VALIDATE_REFUSE], flight.sent);
        let held = self.held.get(flight.name).copied();
        // The plants: one cell applied the `CREATE` that another refused, or the
        // `REBUILD` of an index that serves.
        if cfg!(inf_canary_ambient_refused_applies) && flight.verb == Verb::Create {
            let spec = spec(watch.ns, flight.name, self.last_id + 1);
            let last = usize::from(life.cells) - 1;
            life.node.plane_mut(last).idx_declare_here(spec).expect("a refused name is free");
        }
        if let Some(held) = held.filter(|_| cfg!(inf_canary_ambient_refused_rebuilds)) {
            let last = usize::from(life.cells) - 1;
            let _planted = life.node.plane_mut(last).idx_rebuild(held.id);
        }
        for cell in 0..usize::from(life.cells) {
            let ks = life.node.plane(cell).keyspace();
            let spec = ks.idx_registry().get(watch.ns, flight.name.as_bytes());
            let now = spec.map(|spec| Held { id: spec.id, generation: spec.generation });
            if !stands(held, now, watch.rebuilds_itself(flight.name)) {
                let text =
                    format!("cell {cell} holds {now:?}, not {held:?}, after a refused {flight:?}");
                life.violations.push_named("amb-catalog", text);
            }
        }
        struck
    }

    /// `LIST`, while no other client declares: every cell's names and ids are
    /// the model's.
    fn judge_list(&self, life: &mut Life, reply: &[u8]) {
        let cells = usize::from(life.cells);
        let ids: BTreeMap<&str, u32> = self.held.iter().map(|(&n, held)| (n, held.id.0)).collect();
        let rows = listed(reply).unwrap_or_default();
        let same = |row: &Vec<Row>| {
            let of_ns = row.iter().map(|row| (row.name.as_str(), row.id));
            of_ns.collect::<BTreeMap<_, _>>() == ids
        };
        if rows.len() != cells || !rows.iter().all(same) {
            let text = format!("LIST answered {rows:?}, the model holds {:?}", self.held);
            life.violations.push_named("amb-catalog", text);
        }
    }
}

/// One index of a cell's element of `LIST`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Row {
    pub(super) name: String,
    pub(super) id: u32,
    pub(super) generation: u64,
}

/// A reply's element, as far as `LIST` nests them.
#[derive(Debug)]
enum Element {
    Int(i64),
    Bulk(Vec<u8>),
    Array(Vec<Element>),
}

fn element(at: &mut &[u8]) -> Option<Element> {
    match at.first()? {
        b':' => header(at, b':').map(Element::Int),
        b'$' => bulk(at).map(Element::Bulk),
        _ => {
            let n: usize = header(at, b'*')?;
            (0..n).map(|_| element(at)).collect::<Option<_>>().map(Element::Array)
        }
    }
}

/// `LIST`'s reply: each cell's indexes, in cell order; `None` for another
/// shape.
pub(super) fn listed(reply: &[u8]) -> Option<Vec<Vec<Row>>> {
    let mut at = reply;
    let Element::Array(cells) = element(&mut at)? else { return None };
    let row = |row: &Element| {
        let Element::Array(fields) = row else { return None };
        let field = |name: &[u8]| {
            let mut pairs = fields.chunks_exact(2);
            pairs.find(|pair| matches!(&pair[0], Element::Bulk(b) if b == name)).map(|p| &p[1])
        };
        let int = |name: &[u8]| match field(name)? {
            Element::Int(n) => u64::try_from(*n).ok(),
            Element::Bulk(_) | Element::Array(_) => None,
        };
        let Element::Bulk(name) = field(b"name")? else { return None };
        let name = String::from_utf8(name.clone()).ok()?;
        Some(Row { name, id: int(b"id")?.try_into().ok()?, generation: int(b"generation")? })
    };
    let of_cell = |cell: &Element| {
        let Element::Array(parts) = cell else { return None };
        let Element::Array(rows) = parts.get(1)? else { return None };
        rows.iter().map(row).collect()
    };
    cells.iter().map(of_cell).collect()
}
