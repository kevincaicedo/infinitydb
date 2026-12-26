//! The index book against two oracles that share no code with it: a
//! reference of ADR-0216 D2's and D4's acceptance table and D20's outcomes,
//! and what durable history allows, which a crash does not erase. Each
//! step is encoded into a payload and each boot decodes it, so a record the
//! decoder would refuse is seen too. A failure opens with the property it
//! breaks, and a walk that reaches no case of a property fails `VACUOUS`.
#![cfg(feature = "doc")]

use std::collections::{BTreeMap, BTreeSet};

use inf_store::ddl::{IndexRefusal, IndexVerdict, Verdict};
use inf_store::limits::{INDEX_GENERATIONS_EXHAUSTED, INDEX_IDS_EXHAUSTED};
use inf_store::{
    FsyncClass, INDEXES_PER_NODE_MAX, IndexBook, IndexCatalog, IndexDeclaration, IndexDelta,
    IndexError, IndexId, IndexKeyType, IndexPair, IndexRebuild, IndexSpec, IndexState, NsCatalog,
    NsId, NsMode, NsSpec, Readiness, ReadinessDelta, TierSpec,
};

/// A numbered database, and the two named namespaces a run starts with.
const DB: u32 = 0;
const NAMED: [u32; 2] = [16, 17];
/// A named namespace no run ever creates.
const NEVER: u32 = 18;
/// A live tiered namespace: a payload with an index on it does not decode.
const TIERED: u32 = 19;

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
struct Rec {
    id: u32,
    generation: u64,
    ns: u32,
    name: u8,
    state: IndexState,
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum Op {
    Create { id: u32, generation: u64, ns: u32, name: u8 },
    Retire { id: u32, generation: u64 },
    Rebuild { id: u32, old: u64, new: u64 },
    Ready { id: u32, generation: u64 },
    DropNamespace { ns: u32 },
    Crash,
}

/// When the process dies around an op's one `META` swap.
#[derive(Copy, Clone, PartialEq, Eq)]
enum Cut {
    None,
    BeforeSwap,
}

/// What an op answered: the writer's verdict or its readiness outcome.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum Said {
    Verdict(IndexVerdict),
    Outcome(Readiness),
    Nothing,
}

/// The reference: the acceptance table and the outcomes, written again.
#[derive(Clone, PartialEq, Eq, Debug)]
struct Reference {
    recs: Vec<Rec>,
    next_id: u32,
    next_generation: u64,
}

impl Reference {
    fn say(&mut self, op: Op, live: &BTreeSet<u32>) -> Said {
        match op {
            Op::Create { .. } | Op::Retire { .. } | Op::Rebuild { .. } => {
                Said::Verdict(match self.declare(op, live) {
                    Ok(()) => Verdict::Accepted,
                    Err(refusal) => Verdict::Refused(refusal),
                })
            }
            Op::Ready { id, generation } => {
                let found = self.recs.iter_mut().find(|r| (r.id, r.generation) == (id, generation));
                Said::Outcome(match found {
                    None => Readiness::Dropped,
                    Some(rec) if rec.state == IndexState::Ready => Readiness::Confirmed,
                    Some(rec) => {
                        rec.state = IndexState::Ready;
                        Readiness::Applied
                    }
                })
            }
            Op::DropNamespace { ns } => {
                self.recs.retain(|r| r.ns != ns);
                Said::Nothing
            }
            Op::Crash => Said::Nothing,
        }
    }

    fn declare(&mut self, op: Op, live: &BTreeSet<u32>) -> Result<(), IndexRefusal> {
        let held = |recs: &[Rec], id: u32, generation: u64| {
            recs.iter().position(|r| (r.id, r.generation) == (id, generation))
        };
        match op {
            Op::Create { id, generation, ns, name } => {
                let spent = id == u32::MAX || generation == u64::MAX;
                if spent || (id, generation) != (self.next_id, self.next_generation) {
                    return Err(IndexRefusal::NotNext);
                }
                if ns >= 16 && !live.contains(&ns) {
                    return Err(IndexRefusal::NamespaceGone);
                }
                if ns == TIERED {
                    return Err(IndexRefusal::NamespaceTiered);
                }
                if self.recs.iter().any(|r| (r.ns, r.name) == (ns, name)) {
                    return Err(IndexRefusal::NameExists);
                }
                if self.recs.len() >= INDEXES_PER_NODE_MAX {
                    return Err(IndexRefusal::TooMany);
                }
                self.recs.push(Rec { id, generation, ns, name, state: IndexState::Declared });
                (self.next_id, self.next_generation) = (id + 1, generation + 1);
            }
            Op::Retire { id, generation } => {
                let at = held(&self.recs, id, generation).ok_or(IndexRefusal::UnknownPair)?;
                self.recs.remove(at);
            }
            Op::Rebuild { id, old, new } => {
                let at = held(&self.recs, id, old).ok_or(IndexRefusal::UnknownPair)?;
                if new == u64::MAX || new != self.next_generation {
                    return Err(IndexRefusal::NotNext);
                }
                self.recs[at].generation = new;
                self.recs[at].state = IndexState::Backfilling;
                self.next_generation = new + 1;
            }
            Op::Ready { .. } | Op::DropNamespace { .. } | Op::Crash => {
                unreachable!("not a declaration delta")
            }
        }
        Ok(())
    }
}

/// Durable history: what a crash does not erase.
#[derive(Clone, Default)]
struct Ghost {
    ids: BTreeSet<u32>,
    generations: BTreeSet<u64>,
    /// The counters of the last boot: everything below them is spent.
    booted: (u32, u64),
    retired: BTreeSet<u64>,
    ready: BTreeSet<u64>,
}

impl Ghost {
    fn spent_id(&self, id: u32) -> bool {
        id < self.booted.0 || self.ids.contains(&id)
    }

    fn spent_generation(&self, generation: u64) -> bool {
        generation < self.booted.1 || self.generations.contains(&generation)
    }

    /// What an accepted op adds once it is durable.
    fn absorb(&mut self, op: Op, before: &[Rec]) {
        match op {
            Op::Create { id, generation, .. } => {
                self.ids.insert(id);
                self.generations.insert(generation);
            }
            Op::Retire { generation, .. } => {
                self.retired.insert(generation);
            }
            Op::Rebuild { old, new, .. } => {
                self.retired.insert(old);
                self.generations.insert(new);
            }
            Op::Ready { id, generation } => {
                if before.iter().any(|r| (r.id, r.generation) == (id, generation)) {
                    self.ready.insert(generation);
                }
            }
            Op::DropNamespace { ns } => {
                self.retired.extend(before.iter().filter(|r| r.ns == ns).map(|r| r.generation));
            }
            Op::Crash => {}
        }
    }
}

/// The reach of one run, by case.
type Reach = BTreeMap<&'static str, u64>;

struct Rig {
    book: IndexBook,
    reference: Reference,
    ghost: Ghost,
    live: BTreeSet<u32>,
    meta: Vec<u8>,
    program: Vec<u8>,
    reach: Reach,
}

fn program() -> Vec<u8> {
    inf_doc::path::compile(b"$.price").expect("a valid path").as_bytes().to_vec()
}

fn spec(rec: Rec) -> IndexSpec {
    let Rec { id, generation, ns, name, state } = rec;
    IndexSpec {
        id: IndexId(id),
        generation,
        ns: NsId(ns),
        name: vec![b'a' + name % 26, b'a' + name / 26],
        program: program(),
        key_type: IndexKeyType::I64,
        state,
    }
}

fn recs(section: &IndexCatalog) -> Vec<Rec> {
    let name = |n: &[u8]| (n[0] - b'a') + 26 * (n[1] - b'a');
    let rec = |s: &IndexSpec| Rec {
        id: s.id.0,
        generation: s.generation,
        ns: s.ns.0,
        name: name(&s.name),
        state: s.state,
    };
    section.entries.iter().map(rec).collect()
}

fn namespace(id: u32) -> NsSpec {
    let tiered = id == TIERED;
    NsSpec {
        id: NsId(id),
        name: format!("ns{id}").into_bytes(),
        mode: if tiered { NsMode::Durable } else { NsMode::Memory },
        fsync: tiered.then_some(FsyncClass::Everysec),
        policy: None,
        maxmemory: None,
        tier: tiered.then(|| TierSpec::for_budget(3 << 20)),
        path_entries_max: None,
    }
}

fn pair(id: u32, generation: u64) -> IndexPair {
    IndexPair { id: IndexId(id), generation }
}

impl Rig {
    fn fresh() -> Rig {
        Rig::of(IndexCatalog::default())
    }

    /// A boot of a catalog that holds `index`.
    fn of(index: IndexCatalog) -> Rig {
        let live = BTreeSet::from([NAMED[0], NAMED[1], TIERED]);
        let entries = live.iter().map(|id| namespace(*id)).collect();
        let catalog = NsCatalog { next_id: 20, entries, index, dropped: Vec::new() };
        let mut ghost = Ghost::default();
        for rec in recs(&catalog.index) {
            match rec.state {
                IndexState::Ready => ghost.ready.insert(rec.generation),
                IndexState::Dropping => ghost.retired.insert(rec.generation),
                IndexState::Declared | IndexState::Backfilling => false,
            };
        }
        let mut rig = Rig {
            book: IndexBook::seed(&IndexCatalog::default()),
            reference: Reference { recs: Vec::new(), next_id: 0, next_generation: 0 },
            ghost,
            live,
            meta: catalog.encode(),
            program: program(),
            reach: Reach::new(),
        };
        rig.boot();
        rig
    }

    fn hit(&mut self, case: &'static str) {
        *self.reach.entry(case).or_default() += 1;
    }

    fn specs(&self) -> Vec<NsSpec> {
        self.live.iter().map(|id| namespace(*id)).collect()
    }

    fn boot(&mut self) {
        let catalog = NsCatalog::decode(&self.meta).expect("the payload decodes at a boot");
        let durable = recs(&catalog.index);
        if durable.iter().any(|r| r.state == IndexState::Dropping) {
            self.hit("legacy boot");
        }
        self.live = catalog.entries.iter().map(|e| e.id.0).collect();
        self.book = IndexBook::seed(&catalog.index);
        self.ghost.booted = (catalog.index.next_id, catalog.index.next_generation);
        let mut live: Vec<Rec> =
            durable.into_iter().filter(|r| r.state != IndexState::Dropping).collect();
        live.sort_by_key(|r| r.id);
        let IndexCatalog { next_id, next_generation, .. } = catalog.index;
        self.reference = Reference { recs: live, next_id, next_generation };
        self.judge("a boot");
    }

    fn swap(&mut self) {
        let entries = self.specs();
        let index = self.book.section().clone();
        self.meta = NsCatalog { next_id: 20, entries, index, dropped: Vec::new() }.encode();
    }

    fn delta(&self, op: Op) -> IndexDelta {
        match op {
            Op::Create { id, generation, ns, name } => {
                let name = spec(Rec { id, generation, ns, name, state: IndexState::Declared }).name;
                let (ns, program) = (NsId(ns), self.program.clone());
                let declaration = IndexDeclaration::try_new(
                    pair(id, generation),
                    ns,
                    name,
                    program,
                    IndexKeyType::I64,
                );
                IndexDelta::Create(declaration.expect("a valid name and program"))
            }
            Op::Retire { id, generation } => IndexDelta::Retire(pair(id, generation)),
            Op::Rebuild { id, old, new } => {
                IndexDelta::Rebuild(IndexRebuild { id: IndexId(id), old, new })
            }
            Op::Ready { .. } | Op::DropNamespace { .. } | Op::Crash => {
                unreachable!("not a declaration delta")
            }
        }
    }

    /// One op, swapped and judged.
    fn run(&mut self, op: Op) -> Said {
        self.cut(op, Cut::None)
    }

    /// One op, with the process killed at `cut`.
    fn cut(&mut self, op: Op, cut: Cut) -> Said {
        let before = recs(self.book.section());
        let section_before = self.book.section().clone();
        let mut reference = self.reference.clone();
        let expected = reference.say(op, &self.live);
        let said = match op {
            Op::Create { .. } | Op::Retire { .. } | Op::Rebuild { .. } => {
                let delta = self.delta(op);
                let specs = self.specs();
                Said::Verdict(self.book.apply(delta, &specs))
            }
            Op::Ready { id, generation } => {
                Said::Outcome(self.book.ready(ReadinessDelta(pair(id, generation))))
            }
            Op::DropNamespace { ns } => {
                if before.iter().any(|r| r.ns == ns) {
                    self.hit("a drop with records");
                }
                self.live.remove(&ns);
                self.book.drop_namespace(NsId(ns));
                Said::Nothing
            }
            Op::Crash => {
                self.boot();
                return Said::Nothing;
            }
        };
        self.judge_said(op, said, expected, &before, &section_before);
        let accepted = matches!(
            said,
            Said::Verdict(Verdict::Accepted) | Said::Outcome(Readiness::Applied) | Said::Nothing
        );
        self.reference = reference;
        if cut == Cut::BeforeSwap {
            self.hit(if accepted { "a cut over a moved book" } else { "a cut over a still book" });
            self.agree(op, said, expected);
            self.boot();
            return said;
        }
        if accepted {
            self.ghost.absorb(op, &before);
        }
        // Ahead of the payload, whose encoder stops a debug build at a
        // section its decoder would refuse: a broken book is named here.
        self.judge(&format!("{op:?}"));
        if accepted {
            self.swap();
        }
        self.agree(op, said, expected);
        said
    }

    /// The rules of one answer, read from the book as it was.
    fn judge_said(
        &mut self,
        op: Op,
        said: Said,
        expected: Said,
        before: &[Rec],
        section_before: &IndexCatalog,
    ) {
        let after = recs(self.book.section());
        let accepted = said == Said::Verdict(Verdict::Accepted);
        let held = |id: u32| before.iter().find(|r| r.id == id).map(|r| r.generation);
        if accepted {
            let (id, generation) = match op {
                Op::Create { id, generation, .. } => (Some(id), Some(generation)),
                Op::Rebuild { new, .. } => (None, Some(new)),
                Op::Retire { .. } | Op::Ready { .. } | Op::DropNamespace { .. } | Op::Crash => {
                    (None, None)
                }
            };
            let spent = id.is_some_and(|id| self.ghost.spent_id(id))
                || generation.is_some_and(|g| self.ghost.spent_generation(g));
            assert!(!spent, "writer.pair_never_reused: {op:?} over {section_before:?}");
            let next = id.is_none_or(|id| id == section_before.next_id)
                && generation.is_none_or(|g| g == section_before.next_generation);
            assert!(next, "writer.next_only: {op:?} over {section_before:?}");
            match op {
                Op::Retire { id, generation } => {
                    assert_eq!(held(id), Some(generation), "writer.retire_exact: {op:?}");
                }
                Op::Rebuild { id, old, .. } => {
                    assert_eq!(held(id), Some(old), "writer.rebuild_exact: {op:?}");
                }
                Op::Create { .. } | Op::Ready { .. } | Op::DropNamespace { .. } | Op::Crash => {}
            }
        }
        if let Said::Verdict(Verdict::Refused(refusal)) = said {
            let still = self.book.section() == section_before;
            assert!(still, "writer.refusal_inert: {op:?} {refusal:?} moved the book to {after:?}");
            let must = expected == Said::Verdict(Verdict::Accepted);
            assert!(!must, "writer.verdict_table: {op:?} refused {refusal:?} over {before:?}");
        }
        if let Said::Outcome(outcome) = said {
            let declared = |recs: &[Rec]| {
                recs.iter().map(|r| Rec { state: IndexState::Ready, ..*r }).collect()
            };
            let (was, is): (Vec<Rec>, Vec<Rec>) = (declared(before), declared(&after));
            assert_eq!(was, is, "writer.readiness_inert: {op:?} changed a declaration");
            let agreed = said == expected;
            assert!(agreed, "writer.readiness_outcome: {op:?} {outcome:?}, not {expected:?}");
        }
        self.hit(match said {
            Said::Verdict(Verdict::Accepted) => match op {
                Op::Create { .. } => "create accepted",
                Op::Retire { .. } => "retire accepted",
                _ => "rebuild accepted",
            },
            Said::Verdict(Verdict::Refused(IndexRefusal::NotNext)) => "NotNext",
            Said::Verdict(Verdict::Refused(IndexRefusal::NamespaceGone)) => "NamespaceGone",
            Said::Verdict(Verdict::Refused(IndexRefusal::NamespaceTiered)) => "NamespaceTiered",
            Said::Verdict(Verdict::Refused(IndexRefusal::NameExists)) => "NameExists",
            Said::Verdict(Verdict::Refused(IndexRefusal::TooMany)) => "TooMany",
            Said::Verdict(Verdict::Refused(IndexRefusal::UnknownPair)) => "UnknownPair",
            Said::Outcome(Readiness::Applied) => "applied",
            Said::Outcome(Readiness::Confirmed) => "confirmed",
            Said::Outcome(Readiness::Dropped) => "dropped",
            Said::Nothing => "answered nothing",
        });
    }

    /// The reference's answer, book and counters, after the properties.
    fn agree(&self, op: Op, said: Said, expected: Said) {
        assert_eq!(said, expected, "reference: {op:?}");
        let IndexCatalog { next_id, next_generation, .. } = *self.book.section();
        assert_eq!(recs(self.book.section()), self.reference.recs, "reference: {op:?}");
        let floors = (self.reference.next_id, self.reference.next_generation);
        assert_eq!((next_id, next_generation), floors, "reference: the counters at {op:?}");
    }

    /// The book's invariants against history.
    fn judge(&self, at: &str) {
        let IndexCatalog { next_id, next_generation, .. } = *self.book.section();
        let recs = recs(self.book.section());
        for r in &recs {
            let dropping = r.state == IndexState::Dropping;
            assert!(!dropping, "writer.dropping_not_seeded: {at} holds {r:?}");
            let live = r.ns < 16 || self.live.contains(&r.ns);
            assert!(live, "writer.ns_live: {at} holds {r:?} on a dropped namespace");
            let retired = self.ghost.retired.contains(&r.generation);
            assert!(!retired, "writer.no_resurrect: {at} holds {r:?}");
            let declared = self.ghost.spent_generation(r.generation);
            assert!(declared, "writer.no_phantom: {at} holds {r:?}");
            let ready = self.ghost.ready.contains(&r.generation);
            let is_ready = r.state == IndexState::Ready;
            assert!(ready || !is_ready, "writer.ready_by_delta: {at} holds {r:?}");
            assert!(is_ready || !ready, "writer.no_regress: {at} holds {r:?}");
            let covered = r.id < next_id && r.generation < next_generation;
            assert!(covered, "writer.floors_cover: {at} holds {r:?} under {next_id}");
        }
        for (i, r) in recs.iter().enumerate() {
            for other in &recs[i + 1..] {
                assert!(r.id < other.id, "writer.one_record_an_id: {at} {r:?} {other:?}");
                let twin = (r.ns, r.name) == (other.ns, other.name);
                assert!(!twin, "writer.name_unique: {at} {r:?} {other:?}");
            }
        }
        assert!(recs.len() <= INDEXES_PER_NODE_MAX, "writer.cap_holds: {at}, {}", recs.len());
        for slot in 0..=INDEXES_PER_NODE_MAX {
            let ready = recs.get(slot).filter(|r| r.state == IndexState::Ready);
            let derived = ready.map_or(0, |r| r.generation);
            assert_eq!(self.book.hint(slot), derived, "writer.hint_derived: {at}, slot {slot}");
        }
    }

    /// The next valid `Create`.
    fn create(&mut self, ns: u32, name: u8) -> Said {
        let IndexCatalog { next_id, next_generation, .. } = *self.book.section();
        self.run(Op::Create { id: next_id, generation: next_generation, ns, name })
    }
}

const ACCEPTED: Said = Said::Verdict(Verdict::Accepted);

fn refused(refusal: IndexRefusal) -> Said {
    Said::Verdict(Verdict::Refused(refusal))
}

/// A `Create` sent twice, one past a counter, and a retired pair's sent
/// again after a boot: each names a value its counter has passed, or not
/// reached.
#[test]
fn a_delta_names_the_counters_next_or_is_refused() {
    let mut rig = Rig::fresh();
    let first = Op::Create { id: 1, generation: 1, ns: DB, name: 0 };
    assert_eq!(rig.run(first), ACCEPTED);
    let not_next = refused(IndexRefusal::NotNext);
    assert_eq!(rig.run(Op::Create { id: 3, generation: 2, ns: DB, name: 1 }), not_next);
    assert_eq!(rig.run(Op::Create { id: 2, generation: 3, ns: DB, name: 1 }), not_next);
    assert_eq!(rig.run(Op::Rebuild { id: 1, old: 1, new: 3 }), not_next);
    assert_eq!(rig.run(Op::Rebuild { id: 1, old: 1, new: 1 }), not_next);
    assert_eq!(rig.run(first), not_next);
    assert_eq!(rig.run(Op::Retire { id: 1, generation: 1 }), ACCEPTED);
    rig.run(Op::Crash);
    assert_eq!(rig.run(first), not_next);
}

/// The counters are the payload's at a boot, not the records': a retired
/// id's pair is spent though no record names it.
#[test]
fn a_boot_keeps_the_payloads_counters() {
    let mut rig = Rig::fresh();
    assert_eq!(rig.create(DB, 0), ACCEPTED);
    assert_eq!(rig.create(DB, 1), ACCEPTED);
    assert_eq!(rig.run(Op::Retire { id: 2, generation: 2 }), ACCEPTED);
    rig.run(Op::Crash);
    let replay = Op::Create { id: 2, generation: 2, ns: DB, name: 1 };
    assert_eq!(rig.run(replay), refused(IndexRefusal::NotNext));
    assert_eq!(rig.create(DB, 1), ACCEPTED);
}

/// A crash between the book's move and the swap gives the pair back: the
/// next program names it, for another index.
#[test]
fn a_create_cut_before_its_swap_never_happened() {
    let mut rig = Rig::fresh();
    assert_eq!(rig.create(DB, 0), ACCEPTED);
    let cut = Op::Create { id: 2, generation: 2, ns: NAMED[0], name: 1 };
    assert_eq!(rig.cut(cut, Cut::BeforeSwap), ACCEPTED);
    assert_eq!(rig.run(Op::Create { id: 2, generation: 2, ns: DB, name: 2 }), ACCEPTED);
    let cut = Op::Rebuild { id: 2, old: 2, new: 3 };
    assert_eq!(rig.cut(cut, Cut::BeforeSwap), ACCEPTED);
    assert_eq!(rig.cut(Op::Retire { id: 1, generation: 1 }, Cut::BeforeSwap), ACCEPTED);
    assert_eq!(rig.cut(Op::DropNamespace { ns: NAMED[0] }, Cut::BeforeSwap), Said::Nothing);
    let cut = Op::Ready { id: 2, generation: 2 };
    assert_eq!(rig.cut(cut, Cut::BeforeSwap), Said::Outcome(Readiness::Applied));
    assert_eq!(rig.book.section().entries.len(), 2, "every cut left the old book");
    assert_eq!(rig.run(Op::Ready { id: 2, generation: 2 }), Said::Outcome(Readiness::Applied));
}

/// A stale `Retire`: the id at `g`, the delta at `g - 1`.
#[test]
fn a_retire_acts_on_the_exact_pair() {
    let mut rig = Rig::fresh();
    assert_eq!(rig.create(DB, 0), ACCEPTED);
    assert_eq!(rig.run(Op::Rebuild { id: 1, old: 1, new: 2 }), ACCEPTED);
    let unknown = refused(IndexRefusal::UnknownPair);
    assert_eq!(rig.run(Op::Retire { id: 1, generation: 1 }), unknown);
    assert_eq!(rig.run(Op::Retire { id: 1, generation: 3 }), unknown);
    assert_eq!(rig.run(Op::Retire { id: 2, generation: 2 }), unknown);
    assert_eq!(rig.run(Op::Retire { id: 1, generation: 2 }), ACCEPTED);
}

/// A stale `Rebuild`: `old` at `g - 1`.
#[test]
fn a_rebuild_names_the_current_generation() {
    let mut rig = Rig::fresh();
    assert_eq!(rig.create(DB, 0), ACCEPTED);
    assert_eq!(rig.run(Op::Rebuild { id: 1, old: 1, new: 2 }), ACCEPTED);
    let unknown = refused(IndexRefusal::UnknownPair);
    assert_eq!(rig.run(Op::Rebuild { id: 1, old: 1, new: 3 }), unknown);
    assert_eq!(rig.run(Op::Rebuild { id: 2, old: 2, new: 3 }), unknown);
    assert_eq!(rig.run(Op::Rebuild { id: 1, old: 2, new: 3 }), ACCEPTED);
}

/// `Declared`, then `Backfilling`, then `Ready`: a parked build's included.
#[test]
fn a_rebuild_is_accepted_from_every_state() {
    let mut rig = Rig::fresh();
    assert_eq!(rig.create(DB, 0), ACCEPTED);
    assert_eq!(rig.run(Op::Rebuild { id: 1, old: 1, new: 2 }), ACCEPTED, "from Declared");
    assert_eq!(rig.run(Op::Rebuild { id: 1, old: 2, new: 3 }), ACCEPTED, "from Backfilling");
    assert_eq!(rig.run(Op::Ready { id: 1, generation: 3 }), Said::Outcome(Readiness::Applied));
    assert_eq!(rig.run(Op::Rebuild { id: 1, old: 3, new: 4 }), ACCEPTED, "from Ready");
    assert_eq!(rig.book.section().entries[0].state, IndexState::Backfilling);
}

/// A name is one index's in its namespace until that index is retired.
#[test]
fn a_name_is_unique_in_its_namespace_and_free_at_retirement() {
    let mut rig = Rig::fresh();
    assert_eq!(rig.create(DB, 0), ACCEPTED);
    assert_eq!(rig.create(NAMED[0], 0), ACCEPTED, "another namespace's");
    assert_eq!(rig.create(DB, 0), refused(IndexRefusal::NameExists));
    assert_eq!(rig.run(Op::Retire { id: 1, generation: 1 }), ACCEPTED);
    assert_eq!(rig.create(DB, 0), ACCEPTED);
}

#[test]
fn a_create_names_a_live_namespace() {
    let mut rig = Rig::fresh();
    assert_eq!(rig.create(NEVER, 0), refused(IndexRefusal::NamespaceGone));
    assert_eq!(rig.create(NAMED[0], 0), ACCEPTED);
    rig.run(Op::DropNamespace { ns: NAMED[0] });
    assert_eq!(rig.create(NAMED[0], 0), refused(IndexRefusal::NamespaceGone));
    assert_eq!(rig.create(15, 0), ACCEPTED, "a numbered database is always live");
}

/// A `Create` on a tiered namespace is refused: the decoder refuses a
/// payload that holds one, so the next boot would refuse the catalog.
#[test]
fn a_create_on_a_tiered_namespace_is_refused() {
    let mut rig = Rig::fresh();
    let delta = rig.delta(Op::Create { id: 1, generation: 1, ns: TIERED, name: 0 });
    let verdict = rig.book.apply(delta, &rig.specs());
    rig.swap();
    rig.boot();
    assert_eq!(verdict, Verdict::Refused(IndexRefusal::NamespaceTiered));
    assert_eq!(rig.create(TIERED, 0), refused(IndexRefusal::NamespaceTiered));
    assert_eq!(rig.create(NAMED[0], 0), ACCEPTED, "a refusal spends nothing");
}

/// A namespace `DROP` takes its index records in the same payload, and a
/// readiness delta of one is dropped, before a boot and after it.
#[test]
fn a_dropped_namespaces_records_leave_with_it() {
    let mut rig = Rig::fresh();
    for (ns, name) in [(NAMED[0], 0), (DB, 0), (NAMED[0], 1), (NAMED[1], 0)] {
        assert_eq!(rig.create(ns, name), ACCEPTED);
    }
    rig.run(Op::DropNamespace { ns: NAMED[0] });
    assert_eq!(rig.book.section().entries.len(), 2);
    assert_eq!(rig.run(Op::Ready { id: 1, generation: 1 }), Said::Outcome(Readiness::Dropped));
    rig.run(Op::Crash);
    assert_eq!(rig.run(Op::Ready { id: 3, generation: 3 }), Said::Outcome(Readiness::Dropped));
    assert_eq!(rig.book.section().entries.len(), 2);
}

/// 63 records, the 64th admitted, the 65th refused, and a retirement's room.
#[test]
fn the_book_holds_sixty_four_records() {
    let mut rig = Rig::fresh();
    for name in 0..63 {
        assert_eq!(rig.create(DB, name), ACCEPTED);
    }
    assert_eq!(rig.create(DB, 63), ACCEPTED, "the 64th");
    assert_eq!(rig.create(DB, 64), refused(IndexRefusal::TooMany), "the 65th");
    assert_eq!(rig.run(Op::Retire { id: 7, generation: 7 }), ACCEPTED);
    assert_eq!(rig.create(DB, 64), ACCEPTED);
}

/// A delta ahead of its `Create` is dropped; after it, applied; sent again,
/// confirmed.
#[test]
fn a_readiness_delta_ahead_of_its_create_is_dropped() {
    let mut rig = Rig::fresh();
    let ready = Op::Ready { id: 1, generation: 1 };
    assert_eq!(rig.run(ready), Said::Outcome(Readiness::Dropped));
    assert_eq!(rig.create(DB, 0), ACCEPTED);
    assert_eq!(rig.run(ready), Said::Outcome(Readiness::Applied));
    assert_eq!(rig.run(ready), Said::Outcome(Readiness::Confirmed));
}

/// The id at `g`: deltas at `g - 1` and `g + 1` drop, and a rebuild makes
/// the one at `g` stale, in both orders.
#[test]
fn a_readiness_delta_acts_on_the_exact_generation() {
    let mut rig = Rig::fresh();
    assert_eq!(rig.create(DB, 0), ACCEPTED);
    assert_eq!(rig.run(Op::Rebuild { id: 1, old: 1, new: 2 }), ACCEPTED);
    let dropped = Said::Outcome(Readiness::Dropped);
    assert_eq!(rig.run(Op::Ready { id: 1, generation: 1 }), dropped);
    assert_eq!(rig.run(Op::Ready { id: 1, generation: 3 }), dropped);
    assert_eq!(rig.book.section().entries[0].state, IndexState::Backfilling);
    assert_eq!(rig.run(Op::Ready { id: 1, generation: 2 }), Said::Outcome(Readiness::Applied));
    assert_eq!(rig.run(Op::Rebuild { id: 1, old: 2, new: 3 }), ACCEPTED);
    assert_eq!(rig.run(Op::Ready { id: 1, generation: 2 }), dropped);
    rig.run(Op::Crash);
    assert_eq!(rig.book.section().entries[0].state, IndexState::Backfilling);
}

#[test]
fn readiness_is_applied_from_declared_and_from_backfilling() {
    let mut rig = Rig::fresh();
    assert_eq!(rig.create(DB, 0), ACCEPTED);
    let applied = Said::Outcome(Readiness::Applied);
    assert_eq!(rig.run(Op::Ready { id: 1, generation: 1 }), applied, "from Declared");
    assert_eq!(rig.run(Op::Rebuild { id: 1, old: 1, new: 2 }), ACCEPTED);
    assert_eq!(rig.run(Op::Ready { id: 1, generation: 2 }), applied, "from Backfilling");
}

/// A refusal moves neither a record nor a counter: the next valid delta is
/// the one it was.
#[test]
fn a_refusal_moves_nothing() {
    let mut rig = Rig::fresh();
    assert_eq!(rig.create(DB, 0), ACCEPTED);
    for op in [
        Op::Create { id: 9, generation: 2, ns: DB, name: 1 },
        Op::Create { id: 2, generation: 2, ns: NEVER, name: 1 },
        Op::Create { id: 2, generation: 2, ns: DB, name: 0 },
        Op::Retire { id: 1, generation: 2 },
        Op::Rebuild { id: 1, old: 2, new: 2 },
        Op::Rebuild { id: 1, old: 1, new: 9 },
    ] {
        assert!(matches!(rig.run(op), Said::Verdict(Verdict::Refused(_))), "{op:?}");
    }
    assert_eq!(rig.run(Op::Create { id: 2, generation: 2, ns: DB, name: 1 }), ACCEPTED);
}

/// The catalog of a node written before `Dropping` stopped being a state:
/// one record still `Dropping`, one `Ready`, out of id order.
fn legacy() -> IndexCatalog {
    let of =
        |id: u32, name: u8, state| spec(Rec { id, generation: u64::from(id), ns: DB, name, state });
    IndexCatalog {
        next_id: 3,
        next_generation: 3,
        entries: vec![of(2, 1, IndexState::Ready), of(1, 0, IndexState::Dropping)],
    }
}

/// A legacy `Dropping` record is read as retired: never seeded, gone from
/// the first payload, its name free; the ready one ranks first at the boot.
#[test]
fn a_legacy_dropping_record_is_never_seeded() {
    let mut rig = Rig::of(legacy());
    assert_eq!(rig.book.hint(0), 2, "the ready record's rank at the boot");
    let dropped = Said::Outcome(Readiness::Dropped);
    assert_eq!(rig.run(Op::Ready { id: 1, generation: 1 }), dropped);
    assert_eq!(rig.run(Op::Retire { id: 1, generation: 1 }), refused(IndexRefusal::UnknownPair));
    assert_eq!(rig.create(DB, 0), ACCEPTED, "its name is free");
    let meta = NsCatalog::decode(&rig.meta).expect("the payload decodes");
    assert!(meta.index.entries.iter().all(|e| e.state != IndexState::Dropping));
}

/// Two indexes, the second `Ready`, the first retired: the hint follows the
/// record to slot 0.
#[test]
fn the_hint_follows_a_records_rank() {
    let mut rig = Rig::fresh();
    assert_eq!(rig.create(DB, 0), ACCEPTED);
    assert_eq!(rig.create(DB, 1), ACCEPTED);
    assert_eq!(rig.run(Op::Ready { id: 2, generation: 2 }), Said::Outcome(Readiness::Applied));
    assert_eq!((rig.book.hint(0), rig.book.hint(1)), (0, 2));
    assert_eq!(rig.run(Op::Retire { id: 1, generation: 1 }), ACCEPTED);
    assert_eq!((rig.book.hint(0), rig.book.hint(1)), (2, 0));
    assert_eq!(rig.book.hint(usize::MAX), 0);
}

/// A boot section in any order seeds the book in id order: a slot is a
/// rank by id, so an unsorted seed would put each hint in another's slot.
#[test]
fn a_seed_is_in_id_order_whatever_the_payloads() {
    let ready =
        |id: u32| Rec { id, generation: u64::from(id), ns: DB, name: 0, state: IndexState::Ready };
    let declared = Rec { id: 2, generation: 2, ns: DB, name: 1, state: IndexState::Declared };
    let entries = vec![spec(Rec { name: 2, ..ready(3) }), spec(declared), spec(ready(1))];
    let book = IndexBook::seed(&IndexCatalog { next_id: 4, next_generation: 4, entries });
    let ids: Vec<u32> = recs(book.section()).iter().map(|r| r.id).collect();
    assert_eq!(ids, [1, 2, 3], "writer.hint_derived: the seed's order");
    assert_eq!([book.hint(0), book.hint(1), book.hint(2)], [1, 0, 3], "writer.hint_derived");
}

/// The last id and the last generation are issued once, and the payload
/// that names them decodes; past them every `Create` and `Rebuild` refuses.
#[test]
fn a_spent_counter_accepts_no_declaration() {
    let last = |next_id: u32, next_generation: u64| {
        Rig::of(IndexCatalog { next_id, next_generation, entries: Vec::new() })
    };
    let not_next = refused(IndexRefusal::NotNext);
    let mut rig = last(INDEX_IDS_EXHAUSTED - 1, 7);
    assert_eq!(rig.create(DB, 0), ACCEPTED, "the last id");
    assert_eq!(rig.book.section().next_id, INDEX_IDS_EXHAUSTED);
    rig.run(Op::Crash);
    assert_eq!(rig.create(DB, 1), not_next, "no id follows it");
    let rebuild = Op::Rebuild { id: INDEX_IDS_EXHAUSTED - 1, old: 7, new: 8 };
    assert_eq!(rig.run(rebuild), ACCEPTED, "a rebuild takes no id");
    let mut rig = last(7, INDEX_GENERATIONS_EXHAUSTED - 1);
    assert_eq!(rig.create(DB, 0), ACCEPTED, "the last generation");
    rig.run(Op::Crash);
    assert_eq!(rig.create(DB, 1), not_next, "no generation follows it");
    let (old, new) = (INDEX_GENERATIONS_EXHAUSTED - 1, INDEX_GENERATIONS_EXHAUSTED);
    assert_eq!(rig.run(Op::Rebuild { id: 7, old, new }), not_next);
    assert_eq!(rig.run(Op::Retire { id: 7, generation: old }), ACCEPTED);
}

/// A declaration the decoder would refuse is not one: `Create` cannot name
/// it.
#[test]
fn a_declaration_is_one_the_decoder_reads() {
    let of = |name: &[u8], program: Vec<u8>| {
        let key = IndexKeyType::I64;
        IndexDeclaration::try_new(pair(1, 1), NsId(DB), name.to_vec(), program, key).err()
    };
    assert_eq!(of(b"aa", program()), None);
    assert_eq!(of(b"", program()), Some(IndexError::InvalidName));
    assert_eq!(of(&[b'a'; 129], program()), Some(IndexError::InvalidName));
    assert!(matches!(of(b"aa", Vec::new()), Some(IndexError::InvalidProgram(_))));
    let fenced = inf_doc::path::compile(b"$..a").expect("a path").as_bytes().to_vec();
    assert!(matches!(of(b"aa", fenced), Some(IndexError::InvalidProgram(_))));
}

/// SplitMix64.
struct Draw(u64);

impl Draw {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        (z ^ (z >> 31)) % n
    }

    /// Near `at`: itself most often, else up to two away, never 0.
    fn near(&mut self, at: u64) -> u64 {
        match self.below(6) {
            0 => at.saturating_sub(2).max(1),
            1 => at.saturating_sub(1).max(1),
            2 => at + 1,
            _ => at.max(1),
        }
    }
}

/// Any message the types allow, drawn near the book's counters and records.
fn draw(draw: &mut Draw, rig: &Rig) -> Op {
    let IndexCatalog { next_id, next_generation, .. } = *rig.book.section();
    let held = recs(rig.book.section());
    let (id, generation) = match held.len() as u64 {
        0 => (1, 1),
        n => {
            let rec = held[draw.below(n) as usize];
            (rec.id, rec.generation)
        }
    };
    let next = draw.near(next_generation);
    match draw.below(16) {
        0..=5 => Op::Create {
            id: draw.near(u64::from(next_id)) as u32,
            generation: next,
            ns: [DB, DB, NAMED[0], NAMED[1], NEVER, TIERED][draw.below(6) as usize],
            name: draw.below(80) as u8,
        },
        6..=7 => Op::Retire { id, generation: draw.near(generation) },
        8..=9 => Op::Rebuild { id, old: draw.near(generation), new: next },
        10..=13 => Op::Ready { id, generation: draw.near(generation) },
        14 if draw.below(12) == 0 => {
            Op::DropNamespace { ns: NAMED[draw.below(NAMED.len() as u64) as usize] }
        }
        14 => Op::Ready { id: next_id, generation: next_generation },
        _ => Op::Crash,
    }
}

/// The book, the reference and history agree over any message sequence,
/// with a crash anywhere: from a fresh node, a legacy one and one a record
/// short of the cap.
#[test]
fn the_book_agrees_with_its_reference_over_any_messages() {
    let mut reach = Reach::new();
    for seed in 0..192u64 {
        let mut rig = match seed % 3 {
            0 => Rig::fresh(),
            1 => Rig::of(legacy()),
            _ => {
                let mut rig = Rig::fresh();
                for name in 0..63 {
                    assert_eq!(rig.create(DB, name), ACCEPTED);
                }
                rig
            }
        };
        let mut random = Draw(seed);
        for _ in 0..120 {
            let op = draw(&mut random, &rig);
            let cut = if random.below(10) == 0 { Cut::BeforeSwap } else { Cut::None };
            rig.cut(op, cut);
        }
        for (case, n) in rig.reach {
            *reach.entry(case).or_default() += n;
        }
    }
    for case in [
        "create accepted",
        "retire accepted",
        "rebuild accepted",
        "NotNext",
        "NamespaceGone",
        "NamespaceTiered",
        "NameExists",
        "TooMany",
        "UnknownPair",
        "applied",
        "confirmed",
        "dropped",
        "a drop with records",
        "legacy boot",
        "a cut over a moved book",
        "a cut over a still book",
    ] {
        assert!(reach.get(case).is_some_and(|n| *n > 0), "VACUOUS: no walk reached {case}");
    }
}
