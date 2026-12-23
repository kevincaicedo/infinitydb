//! The static prune's premise through the plane's verb table (ADR-0223 D6).
//! Each generated case declares an index, writes a document, and runs one
//! JSON write, its bracket given the path mutation a cell's plane builds from
//! that command's arguments (`Shared::json_mutation_path`, the verb's class a
//! column of its one table) and run by the command's own handler. The index
//! then holds exactly what a fresh walk of the written document derives: the
//! truth is a second keyspace holding the post-image, its index declared
//! after the write and walked. That walk evaluates through the same key
//! evaluation, path match and tree insert as the write's maintenance, so it
//! is independent of what this judges, the prune and the verb's class, and
//! not of the maintenance as a whole. The index's path walks the document;
//! the documents carry the leaves each verb reads: numbers, booleans,
//! strings and null.

use std::collections::BTreeSet;

use inf_doc::CanonicalDoc;
use inf_doc::path::compile;
use inf_foundation::rng::{Entropy, SplitMix64};
use inf_foundation::time::Nanos;
use inf_store::{
    AttachState, BackfillBudget, IndexId, IndexKeyType, IndexSpec, IndexState, Keyspace, NsId,
    OrderedCursor, PathMutation, StoreConfig, WriteClass,
};
use inf_wire::{COMMANDS, CommandMeta, ReplyStream};

use crate::exec::{ConnCx, execute};
use crate::plane::wire_rig::Rig;

const NS: NsId = NsId(0);
const NOW: Nanos = Nanos(1_000_000_000);
const KEY: &[u8] = b"doc";
const INDEX: IndexId = IndexId(1);
/// Generated cases a run unless `INF_PREMISE_CASES` sets more (400,000 for
/// the prune's evidence, the nightly 10⁶): case n is seed n, so a longer run
/// is the default's cases and then more.
const CASES: u64 = 50_000;
/// The least count of each engagement a verb owes a run.
const ENGAGED_MIN: u32 = 16;

/// The leaves a case's documents hold, one kind each, as its index's key
/// type reads them: the verb that reads that kind changes what it indexes.
#[derive(Copy, Clone)]
enum Leaves {
    Numbers,
    Booleans,
    Strings,
}

impl Leaves {
    fn key_type(self) -> IndexKeyType {
        match self {
            Leaves::Numbers => IndexKeyType::I64,
            Leaves::Booleans => IndexKeyType::Bool,
            Leaves::Strings => IndexKeyType::Utf8,
        }
    }
}

/// A JSON leaf: mostly of `kind`, sometimes another kind or null, so a write
/// also moves a value into and out of the key type.
fn leaf(rng: &mut SplitMix64, kind: Leaves) -> String {
    let kind = match rng.next_below(8) {
        0 => [Leaves::Numbers, Leaves::Booleans, Leaves::Strings][rng.next_below(3) as usize],
        1 => return "null".to_string(),
        _ => kind,
    };
    match kind {
        Leaves::Numbers => rng.next_below(8).to_string(),
        Leaves::Booleans => ["true", "false"][rng.next_below(2) as usize].to_string(),
        Leaves::Strings => {
            [r#""x""#, r#""yy""#, r#""zzz""#][rng.next_below(3) as usize].to_string()
        }
    }
}

/// A generated JSON value: objects `{"a", "b"}` and arrays of one to seven
/// elements over leaves.
enum Json {
    Leaf(String),
    Array(Vec<Json>),
    Object(Box<Json>, Box<Json>),
}

impl Json {
    /// At most `depth` levels, the first `containers` never a leaf.
    fn generate(rng: &mut SplitMix64, kind: Leaves, depth: u32, containers: u32) -> Json {
        if containers == 0 && (depth == 0 || rng.next_below(3) == 0) {
            return Json::Leaf(leaf(rng, kind));
        }
        let (depth, containers) = (depth.saturating_sub(1), containers.saturating_sub(1));
        if rng.next_below(2) == 0 {
            let count = 1 + rng.next_below(7);
            Json::Array((0..count).map(|_| Json::generate(rng, kind, depth, containers)).collect())
        } else {
            let a = Json::generate(rng, kind, depth, containers);
            let b = Json::generate(rng, kind, depth, containers);
            Json::Object(Box::new(a), Box::new(b))
        }
    }

    fn text(&self) -> String {
        match self {
            Json::Leaf(text) => text.clone(),
            Json::Array(items) => {
                let items: Vec<String> = items.iter().map(Json::text).collect();
                format!("[{}]", items.join(","))
            }
            Json::Object(a, b) => format!(r#"{{"a":{},"b":{}}}"#, a.text(), b.text()),
        }
    }
}

/// A JSON value's text, generated.
fn node(rng: &mut SplitMix64, kind: Leaves, depth: u32, containers: u32) -> String {
    Json::generate(rng, kind, depth, containers).text()
}

/// A step of an index path down `document`, and the array's length where it
/// is an ordinal: a name the object holds, the wildcard, or an ordinal of
/// either sign in the array's range; now and then any step, which may name
/// nothing.
#[derive(Clone, PartialEq)]
struct Step {
    text: String,
    ordinal: Option<(i64, usize)>,
}

fn any_step(rng: &mut SplitMix64) -> Step {
    match rng.next_below(9) {
        0..=3 => Step { text: [".a", ".b"][rng.next_below(2) as usize].into(), ordinal: None },
        4 => Step { text: "[*]".into(), ordinal: None },
        _ => ordinal_step(ordinal(rng), 7),
    }
}

fn ordinal_step(at: i64, length: usize) -> Step {
    Step { text: format!("[{at}]"), ordinal: Some((at, length)) }
}

/// An ordinal of either sign in an array of `length`.
fn in_range(rng: &mut SplitMix64, length: usize) -> i64 {
    let length = length as u64;
    let at = rng.next_below(length) as i64;
    if rng.next_below(2) == 0 { at } else { at - length as i64 }
}

/// An index's path: one to three steps down `document`, most often the
/// deeper ones that reach its leaves.
fn index_steps(rng: &mut SplitMix64, document: &Json) -> Vec<Step> {
    let count = [1, 2, 2, 3, 3, 3][rng.next_below(6) as usize];
    let mut at = Some(document);
    let mut steps = Vec::new();
    for _ in 0..count {
        let (step, next) = match at {
            _ if rng.next_below(8) == 0 => (any_step(rng), None),
            Some(Json::Object(a, b)) => match rng.next_below(2) {
                0 => (Step { text: ".a".into(), ordinal: None }, Some(&**a)),
                _ => (Step { text: ".b".into(), ordinal: None }, Some(&**b)),
            },
            Some(Json::Array(items)) if rng.next_below(6) == 0 => {
                (Step { text: "[*]".into(), ordinal: None }, items.first())
            }
            Some(Json::Array(items)) => {
                let ordinal = in_range(rng, items.len());
                let element = items.get(ordinal.rem_euclid(items.len() as i64) as usize);
                (ordinal_step(ordinal, items.len()), element)
            }
            Some(Json::Leaf(_)) | None => (any_step(rng), None),
        };
        steps.push(step);
        at = next;
    }
    steps
}

/// A write's path: any path; the index's own, to change what it indexes; an
/// ordinal of the index replaced by a sibling's in its array, where the class
/// decides the prune; or a prefix of the index's, its last step perhaps any
/// step and perhaps a step more.
fn write_steps(rng: &mut SplitMix64, index: &[Step]) -> Vec<Step> {
    let ordinals: Vec<usize> = (0..index.len()).filter(|&at| index[at].ordinal.is_some()).collect();
    match rng.next_below(4) {
        0 => (0..1 + rng.next_below(3)).map(|_| any_step(rng)).collect(),
        1 => index.to_vec(),
        2 if !ordinals.is_empty() => {
            let at = ordinals[rng.next_below(ordinals.len() as u64) as usize];
            let length = index[at].ordinal.map_or(7, |(_, length)| length);
            let mut written = index[..=at].to_vec();
            written[at] = ordinal_step(in_range(rng, length), length);
            written
        }
        _ => {
            let kept = 1 + rng.next_below(index.len() as u64) as usize;
            let mut written = index[..kept].to_vec();
            if rng.next_below(2) == 0 {
                written[kept - 1] = any_step(rng);
            }
            if rng.next_below(4) == 0 {
                written.push(any_step(rng));
            }
            written
        }
    }
}

/// A path's text.
fn text(steps: &[Step]) -> String {
    let steps: String = steps.iter().map(|step| step.text.as_str()).collect();
    format!("${steps}")
}

/// A small integer, negative ones included.
fn ordinal(rng: &mut SplitMix64) -> i64 {
    rng.next_below(9) as i64 - 3
}

/// What a JSON write takes after its path.
#[derive(Copy, Clone)]
enum Operand {
    /// A JSON value.
    Value,
    /// A small integer, negative ones included.
    Ordinal,
    /// A JSON string.
    Text,
}

/// The operands each JSON write takes here, by its name: a write with none
/// fails `every_json_write_has_a_class_and_a_path` by its name.
const SHAPES: &[(&str, &[Operand])] = &[
    ("JSON.SET", &[Operand::Value]),
    ("JSON.DEL", &[]),
    ("JSON.FORGET", &[]),
    ("JSON.NUMINCRBY", &[Operand::Ordinal]),
    ("JSON.NUMMULTBY", &[Operand::Ordinal]),
    ("JSON.STRAPPEND", &[Operand::Text]),
    ("JSON.TOGGLE", &[]),
    ("JSON.CLEAR", &[]),
    ("JSON.ARRAPPEND", &[Operand::Value, Operand::Value]),
    ("JSON.ARRINSERT", &[Operand::Ordinal, Operand::Value]),
    ("JSON.ARRPOP", &[Operand::Ordinal]),
    ("JSON.ARRTRIM", &[Operand::Ordinal, Operand::Ordinal]),
    ("JSON.MERGE", &[Operand::Value]),
];

/// The arguments of a write of `meta` at `path`, its name first; `None`
/// for a command with no shape here.
fn arguments(
    meta: &CommandMeta,
    path: &str,
    kind: Leaves,
    rng: &mut SplitMix64,
) -> Option<Vec<String>> {
    let (_, operands) = SHAPES.iter().find(|(name, _)| *name == meta.name)?;
    let mut out = vec![meta.name.to_string(), String::from_utf8_lossy(KEY).into_owned()];
    out.push(path.to_string());
    for operand in *operands {
        out.push(match operand {
            Operand::Value => node(rng, kind, 2, 0),
            Operand::Ordinal => ordinal(rng).to_string(),
            Operand::Text => r#""z""#.to_string(),
        });
    }
    Some(out)
}

/// The registry's JSON writes, in its order.
fn writes() -> Vec<&'static CommandMeta> {
    COMMANDS.iter().filter(|meta| crate::json::is_json_write(meta.id)).collect()
}

/// `argv` as the borrowed words a command takes.
fn words(argv: &[String]) -> Vec<&[u8]> {
    argv.iter().map(|word| word.as_bytes()).collect()
}

/// A keyspace whose index 1 on `path` was declared over an empty store and
/// walked, so every write after it is maintained.
fn indexed(path: &str, key_type: IndexKeyType) -> Keyspace {
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    declare(&mut ks, path, key_type);
    ks
}

fn declare(ks: &mut Keyspace, path: &str, key_type: IndexKeyType) {
    let spec = IndexSpec {
        id: INDEX,
        generation: 1,
        ns: NS,
        name: b"by-path".to_vec(),
        program: compile(path.as_bytes()).expect("a path").as_bytes().to_vec(),
        key_type,
        state: IndexState::Declared,
    };
    ks.idx_create(spec).expect("declare");
    ks.idx_backfill_tick(NOW, BackfillBudget::default());
    let phase = ks.idx_phase(NS, INDEX);
    assert_eq!(phase, Some(AttachState::Converged), "the index walked its store");
}

/// Runs `argv` in its bracket as the plane does, the write set its key and
/// `mutation` what the plane gave the prune.
fn run(
    ks: &mut Keyspace,
    cx: &mut ConnCx,
    argv: &[&[u8]],
    mutation: Option<&PathMutation>,
) -> Vec<u8> {
    ks.idx_bracket_enter(NS).expect("the guard is free");
    let bracket = ks.idx_bracket_begin(NS, &[argv[1]], mutation).expect("admitted");
    let mut out = ReplyStream::new(Vec::new());
    execute(argv, ks, cx, NOW, out.open());
    ks.idx_bracket_commit(NS, bracket);
    ks.idx_bracket_exit(NS);
    out.into_vec()
}

fn entries(ks: &Keyspace) -> BTreeSet<(Vec<u8>, u64)> {
    let mut out = BTreeSet::new();
    let tree = ks.idx_tree(NS, INDEX).expect("attached");
    let mut cursor = OrderedCursor::from_start();
    while let Some((key, entry)) = tree.cursor_next(&mut cursor) {
        out.insert((key.to_vec(), entry.to_raw()));
    }
    out
}

/// What a fresh walk of `ks`'s live document derives for the index.
fn walked(ks: &mut Keyspace, path: &str, key_type: IndexKeyType) -> BTreeSet<(Vec<u8>, u64)> {
    let mut fresh = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    if let Some(frozen) = ks.db_mut(0).json_freeze(KEY, NOW).expect("a document or none") {
        let document = CanonicalDoc::validate(&frozen).expect("a stored document");
        let set = fresh.db_mut(0).json_set(KEY, &document, Default::default(), NOW);
        set.expect("an unindexed store takes it");
    }
    declare(&mut fresh, path, key_type);
    entries(&fresh)
}

/// Whether the class alone decides the prune of `index` under `written`: a
/// removal whose last step is an index, at the same depth as an unequal
/// index step of one sign, every step before equal.
fn class_decides(written: &[Step], index: &[Step]) -> bool {
    let depth = written.len() - 1;
    let (Some((last, _)), Some(other)) = (written[depth].ordinal, index.get(depth)) else {
        return false;
    };
    let Some((other, _)) = other.ordinal else { return false };
    let prefix = written[..depth].iter().zip(&index[..depth]).all(|(w, i)| w.text == i.text);
    prefix && last != other && (last < 0) == (other < 0)
}

/// What a run engaged, per write: cases, the index pruned, its entries
/// changed by the write, and changed where the class alone decides the
/// prune.
#[derive(Default)]
struct Engaged {
    cases: u32,
    pruned: u32,
    changed: u32,
    decided: u32,
    removes: bool,
}

/// One generated case; it panics at the first index that is not its walk.
fn case(seed: u64, rig: &Rig, writes: &[&CommandMeta], engaged: &mut [Engaged]) {
    let mut rng = SplitMix64::new(seed);
    let kind = [Leaves::Numbers, Leaves::Booleans, Leaves::Strings][rng.next_below(3) as usize];
    let key_type = kind.key_type();
    let tree = Json::generate(&mut rng, kind, 4, 2);
    let document = tree.text();
    let index_steps = index_steps(&mut rng, &tree);
    let verb = rng.next_below(writes.len() as u64) as usize;
    let written = write_steps(&mut rng, &index_steps);
    let (index, path) = (text(&index_steps), text(&written));
    let argv = arguments(writes[verb], &path, kind, &mut rng).expect("a shape for every write");
    let argv = words(&argv);
    let mutation = rig.cells[0].plane.shared.json_mutation_path(writes[verb].id, &argv);
    let mut cx = ConnCx::try_default().expect("fixture cache allocation");
    let mut ks = indexed(&index, key_type);
    // A root write gives the prune nothing.
    run(&mut ks, &mut cx, &[b"JSON.SET", KEY, b"$", document.as_bytes()], None);
    let before = entries(&ks);
    let reply = run(&mut ks, &mut cx, &argv, mutation.as_ref());
    let pruned = ks.idx_counters(NS, INDEX).expect("attached").maint_prunes > 0;
    let truth = walked(&mut ks, &index, key_type);
    if entries(&ks) != truth {
        let state = if pruned { "pruned" } else { "evaluated" };
        let command = argv.iter().map(|a| String::from_utf8_lossy(a)).collect::<Vec<_>>();
        let reply = String::from_utf8_lossy(&reply);
        panic!(
            "{state} index ≠ a rebuild after {}: index {index} ({key_type:?}) over {document}, \
             reply {reply:?}, seed {seed}",
            command.join(" ")
        );
    }
    let engaged = &mut engaged[verb];
    engaged.cases += 1;
    engaged.pruned += u32::from(pruned);
    engaged.changed += u32::from(before != truth);
    engaged.decided += u32::from(before != truth && class_decides(&written, &index_steps));
    engaged.removes |= mutation.is_some_and(|m| m.class == WriteClass::Removes);
}

/// The premise over every JSON write, each engaged: its index pruned, its
/// entries changed by a write, and a removal's changed where its class alone
/// decides the prune, which a removal read as a write in place would leave
/// stale.
#[test]
#[allow(clippy::disallowed_methods, reason = "test-only: the case count is an environment knob")]
fn a_pruned_index_equals_a_rebuild_over_the_planes_verbs() {
    // The knob sets more cases, never fewer: the engagement floors below are
    // calibrated at the default, and a shorter run can read VACUOUS.
    let cases = std::env::var("INF_PREMISE_CASES").map_or(CASES, |count| {
        let cases: u64 =
            count.parse().unwrap_or_else(|_| panic!("INF_PREMISE_CASES is a count, not {count:?}"));
        assert!(cases >= CASES, "INF_PREMISE_CASES={cases} is below the default {CASES}");
        cases
    });
    let rig = Rig::new(1);
    let writes = writes();
    assert!(!writes.is_empty(), "VACUOUS: the registry holds no JSON write");
    let mut engaged: Vec<Engaged> = writes.iter().map(|_| Engaged::default()).collect();
    for seed in 0..cases {
        case(seed, &rig, &writes, &mut engaged);
    }
    for (meta, engaged) in writes.iter().zip(&engaged) {
        let Engaged { cases, pruned, changed, decided, removes } = *engaged;
        let name = meta.name;
        assert!(pruned >= ENGAGED_MIN, "VACUOUS: {name} pruned {pruned} of {cases}");
        assert!(changed >= ENGAGED_MIN, "VACUOUS: {name} changed {changed} of {cases}");
        if removes {
            assert!(decided >= ENGAGED_MIN, "VACUOUS: {name}'s class decided {decided}");
        }
    }
    let removals = engaged.iter().filter(|engaged| engaged.removes).count();
    println!("premise: {cases} cases over {} JSON writes", writes.len());
    assert!(removals > 0, "VACUOUS: the table classes no removal");
}

/// A filter path never prunes (ADR-0246, the full-image rule): every JSON
/// write through one gives the bracket no path, so it evaluates the write in
/// full, while its plain twin gives one. A filter read as some prune program
/// could miss a site the write changed, and the index would serve stale rows.
#[test]
fn a_filter_path_gives_the_prune_no_path() {
    let rig = Rig::new(1);
    let shared = &rig.cells[0].plane.shared;
    let mut rng = SplitMix64::new(0);
    let mut writes = 0;
    for meta in &COMMANDS {
        if !crate::json::is_json_write(meta.id) {
            continue;
        }
        for (path, prunes) in [("$.a[?(@.b > 1)].b", false), ("$.a[1].b", true)] {
            let argv = arguments(meta, path, Leaves::Numbers, &mut rng).expect("a shape");
            let mutation = shared.json_mutation_path(meta.id, &words(&argv));
            assert_eq!(mutation.is_some(), prunes, "{} over {path}", meta.name);
        }
        writes += 1;
    }
    assert!(writes > 0, "VACUOUS: no JSON write");
}

/// Every JSON write gives the prune its path, read where the command names
/// it, and its class; no other command gives one. A write the table missed
/// would evaluate in full, and a removal it missed would never be judged.
#[test]
fn every_json_write_has_a_class_and_a_path() {
    let rig = Rig::new(1);
    let shared = &rig.cells[0].plane.shared;
    let mut rng = SplitMix64::new(0);
    let want = compile(b"$.a").expect("a path");
    for meta in &COMMANDS {
        let write = crate::json::is_json_write(meta.id);
        let shape = arguments(meta, "$.a", Leaves::Numbers, &mut rng);
        let probe =
            || vec![meta.name.to_string(), "k".into(), "$.a".into(), "1".into(), "1".into()];
        let argv = shape.clone().unwrap_or_else(probe);
        let mutation = shared.json_mutation_path(meta.id, &words(&argv));
        if !write {
            assert!(mutation.is_none(), "{} is no JSON write and gives a path", meta.name);
            continue;
        }
        assert!(shape.is_some(), "{} has no shape here", meta.name);
        let mutation = mutation.unwrap_or_else(|| panic!("{} gives the prune no path", meta.name));
        assert_eq!(mutation.program.as_bytes(), want.as_bytes(), "{}", meta.name);
    }
}
