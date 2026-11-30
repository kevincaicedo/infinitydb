//! The path walk's charges (ADR-0217 D6): every entry a selection passes is
//! spent from the command's meter, and the one past the ceiling is refused.
//!
//! The oracle is a reference walker over the program's own AST and the
//! document's model: it recurses where the engine keeps frames, and it
//! shares with the engine only the AST and the limits. The fixed rows are
//! sized by hand from the charge rule. Each test goes red under
//! `inf_canary_path_meter_off`, which spends nothing.
#![allow(
    clippy::disallowed_methods,
    reason = "test target: each call starts its own entry meter, not cell code"
)]

use std::cell::Cell;

use inf_alloc::arena::{Arena, ArenaConfig};
use inf_doc::limits::PATH_WALK_ENTRIES_MAX;
use inf_doc::model::{self, Value};
use inf_doc::path::{
    EntryMeter, EvalError, EvalLimits, Matches, Member, PATH_BYTES_CEILING, PathAst, PathProgram,
    Segment, SliceSpec, compile_with_max_bytes, encode_ast, eval, eval_located,
};
use inf_doc::{ArenaDoc, JsonParser, MatchValue, TapeDoc};
use proptest::prelude::*;
use proptest::test_runner::TestRunner;

// ---- the reference walker ---------------------------------------------------

/// A row of the walk's charge rule, for the engagement check.
#[derive(Copy, Clone, Debug)]
enum Row {
    DescendSelf,
    DescendChild,
    AnyChild,
    UnionMember,
    KeyFound,
    KeyAbsent,
    KeyCompare,
    IndexFound,
    IndexAbsent,
    IndexFromEnd,
    SliceForward,
    SliceFromEnd,
    SliceBackward,
}

const ROWS: [Row; 13] = [
    Row::DescendSelf,
    Row::DescendChild,
    Row::AnyChild,
    Row::UnionMember,
    Row::KeyFound,
    Row::KeyAbsent,
    Row::KeyCompare,
    Row::IndexFound,
    Row::IndexAbsent,
    Row::IndexFromEnd,
    Row::SliceForward,
    Row::SliceFromEnd,
    Row::SliceBackward,
];

/// What a walk charges, in the order it charges it, and what it matches.
#[derive(Default)]
struct Walker<'v> {
    total: u64,
    /// Each charge, where the test reads them.
    trace: Option<Vec<u64>>,
    rows: [u64; ROWS.len()],
    at: Vec<u32>,
    matches: Vec<(Vec<u32>, &'v Value)>,
}

/// Bytes one charge of a compare covers, spelled here from the rule.
const BLOCK: usize = 64;

impl<'v> Walker<'v> {
    fn run(program: &PathProgram, root: &'v Value) -> Walker<'v> {
        let mut walker = Walker::default();
        walker.walk(&program.decode().segments, root);
        walker
    }

    fn charge(&mut self, entries: usize, row: Row) {
        self.total += entries as u64;
        if entries > 0 {
            self.rows[row as usize] += 1;
        }
        if let Some(trace) = &mut self.trace {
            trace.push(entries as u64);
        }
    }

    fn walk(&mut self, path: &[Segment], node: &'v Value) {
        let Some((segment, rest)) = path.split_first() else {
            self.matches.push((self.at.clone(), node));
            return;
        };
        match segment {
            Segment::Descend(inner) => self.descend(inner, rest, node),
            selector => self.select(selector, rest, node),
        }
    }

    /// The node itself, then each child the same way.
    fn descend(&mut self, inner: &Segment, rest: &[Segment], node: &'v Value) {
        self.charge(1, Row::DescendSelf);
        self.select(inner, rest, node);
        for (ord, child) in children(node) {
            self.charge(1, Row::DescendChild);
            self.at.push(ord);
            self.descend(inner, rest, child);
            self.at.pop();
        }
    }

    fn select(&mut self, selector: &Segment, rest: &[Segment], node: &'v Value) {
        match (selector, node) {
            (Segment::Child(name), Value::Obj(entries)) => self.key(name, rest, entries),
            (Segment::ChildAny, _) => {
                for (ord, child) in children(node) {
                    self.charge(1, Row::AnyChild);
                    self.enter(ord as usize, child, rest);
                }
            }
            (Segment::Index(index), Value::Arr(items)) => self.index(*index, rest, items),
            (Segment::Slice(spec), Value::Arr(items)) => self.slice(spec, rest, items),
            (Segment::Union(members), _) => {
                for member in members {
                    self.charge(1, Row::UnionMember);
                    let member = match member {
                        Member::Name(name) => Segment::Child(name.clone()),
                        Member::Index(index) => Segment::Index(*index),
                        Member::Slice(spec) => Segment::Slice(*spec),
                    };
                    self.select(&member, rest, node);
                }
            }
            (Segment::Descend(_), _) => panic!("the grammar nests no descend"),
            (Segment::Child(_) | Segment::Index(_) | Segment::Slice(_), _) => {}
        }
    }

    fn enter(&mut self, ord: usize, child: &'v Value, rest: &[Segment]) {
        self.at.push(u32::try_from(ord).expect("a test document"));
        self.walk(rest, child);
        self.at.pop();
    }

    /// One an entry passed, and one more a block past the first for a key of
    /// the needle's length.
    fn key(&mut self, name: &[u8], rest: &[Segment], entries: &'v [(String, Value)]) {
        let blocks = if name.len() > BLOCK { name.len().div_ceil(BLOCK) } else { 1 };
        let found = entries.iter().position(|(key, _)| key.as_bytes() == name);
        let passed = found.map_or(entries.len(), |ord| ord + 1);
        for (key, _) in &entries[..passed] {
            match key.len() == name.len() {
                true if blocks > 1 => self.charge(blocks, Row::KeyCompare),
                _ if found.is_some() => self.charge(1, Row::KeyFound),
                _ => self.charge(1, Row::KeyAbsent),
            }
        }
        if let Some(ord) = found {
            self.enter(ord, &entries[ord].1, rest);
        }
    }

    fn index(&mut self, index: i64, rest: &[Segment], items: &'v [Value]) {
        let len = i128::try_from(items.len()).expect("a length");
        let mut ordinal = i128::from(index);
        if index < 0 {
            self.charge(items.len(), Row::IndexFromEnd);
            ordinal += len;
            if ordinal < 0 {
                return;
            }
        }
        if ordinal >= len {
            self.charge(items.len(), Row::IndexAbsent);
            return;
        }
        let ord = usize::try_from(ordinal).expect("in the array");
        self.charge(ord + 1, Row::IndexFound);
        self.enter(ord, &items[ord], rest);
    }

    fn slice(&mut self, spec: &SliceSpec, rest: &[Segment], items: &'v [Value]) {
        let len = i128::try_from(items.len()).expect("a length");
        let step = i128::from(spec.step.unwrap_or(1));
        let bound = |bound: Option<i64>| {
            let bound = i128::from(bound?);
            Some(if bound < 0 { bound + len } else { bound })
        };
        let negative = |bound: Option<i64>| bound.is_some_and(|bound| bound < 0);
        if step < 0 {
            self.charge(items.len(), Row::SliceBackward);
            let mut at = bound(spec.start).unwrap_or(len - 1).clamp(-1, len - 1);
            let stop = bound(spec.end).unwrap_or(-1).clamp(-1, len - 1);
            while at > stop {
                let ord = usize::try_from(at).expect("in the array");
                self.charge(ord + 1, Row::SliceBackward);
                self.enter(ord, &items[ord], rest);
                at += step;
            }
            return;
        }
        if negative(spec.start) || negative(spec.end) {
            self.charge(items.len(), Row::SliceFromEnd);
        }
        let start = bound(spec.start).unwrap_or(0).max(0);
        let stop = bound(spec.end).unwrap_or(len).clamp(0, len);
        for (ord, item) in items.iter().enumerate() {
            let at = i128::try_from(ord).expect("an ordinal");
            if at >= stop {
                return;
            }
            self.charge(1, Row::SliceForward);
            if at >= start && (at - start) % step == 0 {
                self.enter(ord, item, rest);
            }
        }
    }
}

fn children(node: &Value) -> Vec<(u32, &Value)> {
    let values: Vec<&Value> = match node {
        Value::Obj(entries) => entries.iter().map(|(_, value)| value).collect(),
        Value::Arr(items) => items.iter().collect(),
        Value::Null | Value::Bool(_) | Value::I64(_) | Value::F64(_) | Value::Str(_) => Vec::new(),
    };
    (0u32..).zip(values).collect()
}

// ---- harness ----------------------------------------------------------------

fn tape(json: &str) -> Vec<u8> {
    JsonParser::new().parse(json.as_bytes()).expect("fixture parses")
}

fn path(text: &str) -> PathProgram {
    compile_with_max_bytes(text.as_bytes(), PATH_BYTES_CEILING).expect("path compiles")
}

/// The walks of `program` under one start, on one form.
struct Walked {
    result: Result<Matches, EvalError>,
    spent: u64,
    values: Vec<Value>,
}

/// The two walks of one program: a read's, and the located one whose steps
/// the differential compares. They end, spend and match alike (ADR-0217 D5).
fn walk(program: &PathProgram, root: MatchValue<'_>, meter: &impl Fn() -> EntryMeter) -> Walked {
    let (mut read_meter, mut located_meter) = (meter(), meter());
    let before = read_meter.left();
    let limits = EvalLimits::default();
    let read = eval(program, root, &limits, &mut read_meter);
    let located = eval_located(program, root, &limits, &mut located_meter);
    assert_eq!(read_meter.left(), located_meter.left(), "a read spends what a located walk does");
    assert_eq!(read.as_ref().err(), located.as_ref().err(), "a read ends as a located walk does");
    let decoded = |values: &[MatchValue<'_>]| -> Vec<Value> {
        values.iter().map(|&value| model::from_cursor(value.into())).collect()
    };
    let values = read.map(|evaluation| decoded(evaluation.values())).unwrap_or_default();
    let spent = before - read_meter.left();
    let result = located.map(|located| {
        assert_eq!(values, decoded(&located.values), "a read's values are the located walk's");
        located.matches
    });
    Walked { result, spent, values }
}

/// The walk of `program` over both forms of `doc`, each under its own start.
fn walk_both(
    program: &PathProgram,
    doc: &[u8],
    meter: impl Fn() -> EntryMeter,
) -> [(&'static str, Walked); 2] {
    let tape = TapeDoc::from_bytes(doc).expect("a valid document");
    let on_tape = walk(program, tape.root(), &meter);
    let mut arena = Arena::new(ArenaConfig::default());
    let built = ArenaDoc::from_tape(&tape, &mut arena).expect("morphs");
    let on_arena = walk(program, built.root_value(&arena), &meter);
    built.free(&mut arena);
    [("tape", on_tape), ("arena", on_arena)]
}

/// A row of the rule: `text` over `json` matches `matched` values and spends
/// `charged` entries on both forms.
fn assert_charges(text: &str, json: &str, matched: usize, charged: u64) {
    for (form, walked) in walk_both(&path(text), &tape(json), EntryMeter::new) {
        let matches = walked.result.unwrap_or_else(|error| panic!("{text} on the {form}: {error}"));
        assert_eq!(matches.len(), matched, "{text} on the {form}: matches");
        assert_eq!(walked.spent, charged, "{text} on the {form}: entries charged");
    }
}

/// `text` over `json` is refused at the ceiling on both forms.
fn assert_refused(text: &str, json: &str) {
    for (form, walked) in walk_both(&path(text), &tape(json), EntryMeter::new) {
        let refused = Err(EvalError::TooManyEntries);
        assert_eq!(
            walked.result.map(|m| m.len()),
            refused,
            "{text} on the {form}: past the ceiling"
        );
    }
}

fn zeros(count: usize) -> String {
    format!("[{}]", vec!["0"; count].join(","))
}

/// `depth` nested `{"a":…}` around `{}`.
fn chain(depth: usize) -> String {
    format!("{}{{}}{}", r#"{"a":"#.repeat(depth), "}".repeat(depth))
}

fn ceiling() -> usize {
    usize::try_from(PATH_WALK_ENTRIES_MAX).expect("a count")
}

// ---- the walker against the engine --------------------------------------------

/// Keys of one length above a compare block, so a search compares them.
fn long_key(last: char) -> String {
    format!("{}{last}", "l".repeat(2 * BLOCK))
}

fn arb_key() -> impl Strategy<Value = String> {
    prop_oneof![
        6 => proptest::sample::select(&["a", "b", "k", "z9"][..]).prop_map(String::from),
        1 => proptest::sample::select(&['x', 'y', 'z'][..]).prop_map(long_key),
        1 => Just("l".repeat(BLOCK)),
    ]
}

fn arb_value() -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::Bool),
        (-1000i64..1000).prop_map(Value::I64),
        prop_oneof![Just("s".to_string()), arb_key()].prop_map(Value::Str),
    ];
    leaf.prop_recursive(4, 64, 5, |inner| {
        prop_oneof![
            proptest::collection::vec(inner.clone(), 0..6).prop_map(Value::Arr),
            proptest::collection::vec((arb_key(), inner), 0..6).prop_map(|entries| {
                let mut seen = std::collections::BTreeSet::new();
                Value::Obj(entries.into_iter().filter(|(k, _)| seen.insert(k.clone())).collect())
            }),
        ]
    })
}

/// Document-shaped bounds, and the integers a narrowing cast would alias.
fn arb_bound() -> BoxedStrategy<i64> {
    let extremes = [i64::MIN, -(1 << 32) - 1, i64::from(u32::MAX), 1 << 32, i64::MAX];
    prop_oneof![8 => -6i64..6, 1 => proptest::sample::select(extremes.to_vec())].boxed()
}

fn arb_program() -> impl Strategy<Value = PathProgram> {
    let name = prop_oneof![4 => arb_key(), 1 => Just("q".to_string()), 1 => Just(long_key('q'))]
        .prop_map(String::into_bytes);
    let bound = || proptest::option::of(arb_bound());
    let step = prop_oneof![
        4 => Just(None),
        8 => prop_oneof![-3i64..0, 1i64..4].prop_map(Some),
        1 => proptest::sample::select(vec![Some(i64::MIN), Some(i64::MAX)]),
    ];
    let slice =
        (bound(), bound(), step).prop_map(|(start, end, step)| SliceSpec { start, end, step });
    let member = prop_oneof![
        name.clone().prop_map(Member::Name),
        arb_bound().prop_map(Member::Index),
        slice.clone().prop_map(Member::Slice),
    ];
    let selector = prop_oneof![
        3 => name.prop_map(Segment::Child),
        2 => Just(Segment::ChildAny),
        2 => arb_bound().prop_map(Segment::Index),
        2 => slice.prop_map(Segment::Slice),
        1 => proptest::collection::vec(member, 2..4).prop_map(Segment::Union),
    ];
    let segment = prop_oneof![
        3 => selector.clone(),
        1 => selector.prop_map(|selector| Segment::Descend(Box::new(selector))),
    ];
    proptest::collection::vec(segment, 0..5).prop_map(|segments| {
        encode_ast(&PathAst { legacy: false, segments }).expect("a generated path encodes")
    })
}

/// For a generated program and document, both forms match what the walker
/// matches, in its order, each with its value, and spend what it charges.
#[test]
fn a_walk_spends_what_the_reference_walker_charges() {
    let rows = Cell::new([0u64; ROWS.len()]);
    let mut runner = TestRunner::new(ProptestConfig::with_cases(4096));
    let checked = runner.run(&(arb_program(), arb_value()), |(program, value)| {
        let walker = Walker::run(&program, &value);
        let mut seen = rows.get();
        for (seen, row) in seen.iter_mut().zip(walker.rows) {
            *seen += row;
        }
        rows.set(seen);
        let doc = model::encode(&value).expect("doc encodes");
        for (form, walked) in walk_both(&program, &doc, EntryMeter::replay) {
            let matches = walked.result.expect("a small document matches under the cap");
            let steps: Vec<Vec<u32>> = matches.iter().map(<[u32]>::to_vec).collect();
            let want: Vec<Vec<u32>> = walker.matches.iter().map(|(at, _)| at.clone()).collect();
            prop_assert_eq!(steps, want, "the {}'s matches", form);
            let values: Vec<&Value> = walked.values.iter().collect();
            let want: Vec<&Value> = walker.matches.iter().map(|(_, value)| *value).collect();
            prop_assert_eq!(values, want, "the {}'s values", form);
            prop_assert_eq!(walked.spent, walker.total, "the {}'s entries charged", form);
        }
        Ok(())
    });
    checked.unwrap_or_else(|failure| panic!("{failure}\n{runner}"));
    for row in ROWS {
        assert!(rows.get()[row as usize] > 0, "VACUOUS: no generated walk charged {row:?}");
    }
}

/// The 64-byte blocks of a compare that may read `bytes`, at least one.
fn blocks(bytes: usize) -> u64 {
    (bytes as u64).div_ceil(64).max(1)
}

/// What each read of a view over `node` answers and charges, by the model's
/// own arithmetic, and whether `node` has such a read.
fn assert_view_charges(form: &str, view: MatchValue<'_>, node: &Value, needle: &str, at: usize) {
    let spent = |read: &dyn Fn(&mut EntryMeter) -> Result<u64, EvalError>| {
        let mut meter = EntryMeter::new();
        let before = meter.left();
        let answer = read(&mut meter).expect("a small document is under the ceiling");
        (answer, before - meter.left())
    };
    let key = needle.as_bytes();
    match (view, node) {
        (MatchValue::Obj(view), Value::Obj(entries)) => {
            let count = entries.len() as u64;
            assert_eq!(spent(&|m| view.len(m)), (count, count), "the {form}'s object length");
            let stepped = |m: &mut EntryMeter| {
                let mut passed = 0;
                let mut it = view.entries();
                while it.next(m)?.is_some() {
                    passed += 1;
                }
                Ok(passed)
            };
            assert_eq!(spent(&stepped), (count, count), "the {form}'s entries");
            let found = entries.iter().position(|(name, _)| name == needle);
            let passed = &entries[..found.map_or(entries.len(), |at| at + 1)];
            let charge = |name: &str| if name.len() == key.len() { blocks(key.len()) } else { 1 };
            let want = passed.iter().map(|(name, _)| charge(name)).sum::<u64>();
            let got = spent(&|m| Ok(u64::from(view.get(key, m)?.is_some())));
            assert_eq!(got, (u64::from(found.is_some()), want), "the {form}'s key search");
        }
        (MatchValue::Arr(view), Value::Arr(items)) => {
            let count = items.len() as u64;
            assert_eq!(spent(&|m| view.len(m)), (count, count), "the {form}'s array length");
            let stepped = |m: &mut EntryMeter| {
                let mut passed = 0;
                let mut it = view.elements();
                while it.next(m)?.is_some() {
                    passed += 1;
                }
                Ok(passed)
            };
            assert_eq!(spent(&stepped), (count, count), "the {form}'s elements");
            let got = spent(&|m| Ok(u64::from(view.index(at as u64, m)?.is_some())));
            let want = (u64::from(at < items.len()), count.min(at as u64 + 1));
            assert_eq!(got, want, "the {form}'s index");
        }
        (MatchValue::Str(view), Value::Str(text)) => {
            for other in [needle, text.as_str()] {
                let bytes = other.as_bytes();
                let read = if text.len() == other.len() { other.len() } else { 0 };
                let got = spent(&|m| view.eq(bytes, m).map(u64::from));
                assert_eq!(got, (u64::from(text == other), blocks(read)), "the {form}'s equality");
                let got = spent(&|m| view.cmp(bytes, m).map(|order| u64::from(order.is_lt())));
                let want = u64::from(text.as_str() < other);
                let shorter = text.len().min(other.len());
                assert_eq!(got, (want, blocks(shorter)), "the {form}'s order");
                let read = if text.len() >= other.len() { other.len() } else { 0 };
                let got = spent(&|m| view.starts_with(bytes, m).map(u64::from));
                let want = u64::from(text.starts_with(other));
                assert_eq!(got, (want, blocks(read)), "the {form}'s prefix");
            }
            let copied = |m: &mut EntryMeter| {
                let mut out = Vec::new();
                view.copy_into(&mut out, m)?;
                Ok(u64::from(out == text.as_bytes()))
            };
            let want = (text.len() as u64).div_ceil(64);
            assert_eq!(spent(&copied), (1, want), "the {form}'s copy");
        }
        (MatchValue::Null, Value::Null)
        | (MatchValue::Bool(_), Value::Bool(_))
        | (MatchValue::I64(_), Value::I64(_))
        | (MatchValue::F64(_), Value::F64(_)) => {}
        (view, node) => panic!("the {form}'s {view:?} is not {node:?}"),
    }
}

/// Every view of every node of a generated document charges what it passes.
#[test]
fn a_view_read_spends_what_the_model_comes_to() {
    let seen = Cell::new([0u64; 3]);
    let mut runner = TestRunner::new(ProptestConfig::with_cases(1024));
    let needles = prop_oneof![4 => arb_key(), 1 => Just(long_key('q'))];
    let checked = runner.run(&(arb_value(), needles, 0usize..6), |(value, needle, at)| {
        let program = path("$..*");
        let walker = Walker::run(&program, &value);
        let doc = model::encode(&value).expect("doc encodes");
        let tape = TapeDoc::from_bytes(&doc).expect("a valid document");
        let mut arena = Arena::new(ArenaConfig::default());
        let built = ArenaDoc::from_tape(&tape, &mut arena).expect("morphs");
        for (form, root) in [("tape", tape.root()), ("arena", built.root_value(&arena))] {
            let limits = EvalLimits::default();
            let matched = eval(&program, root, &limits, &mut EntryMeter::new()).expect("small");
            assert_view_charges(form, root, &value, &needle, at);
            prop_assert_eq!(matched.len(), walker.matches.len());
            for (view, (_, node)) in matched.values().iter().zip(&walker.matches) {
                assert_view_charges(form, *view, node, &needle, at);
                let [objects, arrays, strings] = seen.get();
                seen.set([
                    objects + u64::from(matches!(view, MatchValue::Obj(o) if !o.is_empty())),
                    arrays + u64::from(matches!(view, MatchValue::Arr(a) if !a.is_empty())),
                    strings + u64::from(matches!(view, MatchValue::Str(s) if !s.is_empty())),
                ]);
            }
        }
        built.free(&mut arena);
        Ok(())
    });
    checked.unwrap_or_else(|failure| panic!("{failure}\n{runner}"));
    assert!(seen.get().iter().all(|&views| views > 0), "VACUOUS: {:?} views read", seen.get());
}

/// Nested `..` over a 40-deep chain: the walker's count is the rule's by
/// hand, and the engine spends it. Replay's meter counts six selectors, past
/// the ceiling, and answers them; a command's refuses them.
#[test]
fn nested_descends_over_a_deep_chain_spend_the_walkers_count() {
    let doc = tape(&chain(40));
    let tape = TapeDoc::from_bytes(&doc).expect("a valid document");
    let value = model::from_tape(&tape);
    for (selectors, charged) in [(5, 2_382_385), (6, 14_555_533)] {
        let program = path(&format!("${}..zz", "..a".repeat(selectors - 1)));
        assert_eq!(Walker::run(&program, &value).total, charged, "{selectors} selectors: walker");
        let root = tape.root();
        let replayed = walk(&program, root, &EntryMeter::replay);
        assert!(replayed.result.is_ok_and(|matches| matches.is_empty()), "replay answers");
        assert_eq!(replayed.spent, charged, "{selectors} selectors: entries charged");
        let met = walk(&program, root, &EntryMeter::new);
        let want = if charged > PATH_WALK_ENTRIES_MAX {
            (Err(EvalError::TooManyEntries), PATH_WALK_ENTRIES_MAX)
        } else {
            (Ok(0), charged)
        };
        assert_eq!((met.result.map(|matches| matches.len()), met.spent), want, "{selectors}");
    }
}

/// A walk refused at any of its charges spends the charges before it and no
/// more, on both forms and in every profile, and one given its whole charge
/// answers. In a debug build the evaluation's own re-run holds through each.
#[test]
fn a_refused_walk_spends_exactly_the_charges_before_its_refusal() {
    let json = format!(
        r#"{{"{long}":[[1,2,3,4,5],{{"a":[7,8]}}],"b":{{"a":[[0],[1],[2]],"{other}":9}}}}"#,
        long = long_key('x'),
        other = long_key('y'),
    );
    let doc = tape(&json);
    let value = model::from_tape(&TapeDoc::from_bytes(&doc).expect("a valid document"));
    let program = path(&format!("$..['a','{}'][-2:,::-1,-1]", long_key('y')));
    let mut walker = Walker { trace: Some(Vec::new()), ..Walker::default() };
    walker.walk(&program.decode().segments, &value);
    let trace = walker.trace.take().expect("traced");
    assert!(walker.total > 100, "VACUOUS: {} charges", walker.total);
    assert!(trace.iter().any(|&charge| charge > 1), "VACUOUS: every charge is one");
    for limit in 0..=walker.total {
        let mut spent = 0;
        for charge in &trace {
            if spent + charge > limit {
                break;
            }
            spent += charge;
        }
        for (form, walked) in walk_both(&program, &doc, || EntryMeter::with_limit(limit)) {
            let answered = limit == walker.total;
            assert_eq!(walked.result.is_ok(), answered, "{limit} on the {form}: answered");
            assert_eq!(walked.spent, spent, "{limit} on the {form}: entries spent");
        }
    }
}

// ---- the rule's fixed rows ----------------------------------------------------

/// The last element of B passes B entries and answers; the last of B + 1
/// passes one more and is refused.
#[test]
fn an_index_at_the_ceiling_answers_and_one_past_it_is_refused() {
    let b = ceiling();
    assert_charges(&format!("$[{}]", b - 1), &zeros(b), 1, PATH_WALK_ENTRIES_MAX);
    assert_refused(&format!("$[{b}]"), &zeros(b + 1));
}

/// Sixteen arrivals at a slice past its array's end: 16 members, 16 indexes
/// and 16 passes of the array, at the ceiling and one element past it.
#[test]
fn a_slice_past_the_end_is_charged_the_array_at_each_arrival() {
    let arrivals = format!("[{}]", vec!["0"; 16].join(","));
    let n = (ceiling() - 32) / 16;
    assert_eq!(n, (1 << 18) - 2);
    let row = |n: usize| (format!("${arrivals}[{n}:]"), format!("[{}]", zeros(n)));
    let (text, json) = row(n);
    assert_charges(&text, &json, 0, PATH_WALK_ENTRIES_MAX);
    let (text, json) = row(n + 1);
    assert_refused(&text, &json);
}

/// A key search compares the keys of its needle's length alone: 64 blocks a
/// key of 4,096 bytes, none of a key one byte shorter.
#[test]
fn a_key_search_is_charged_its_compares_by_the_block() {
    let object = |bytes: usize| {
        let members: Vec<String> =
            (0..64).map(|i| format!(r#""{}{i:02}":0"#, "k".repeat(bytes - 2))).collect();
        format!("{{{}}}", members.join(","))
    };
    let absent = format!("$['{}']", "z".repeat(4096));
    assert_charges(&absent, &object(4096), 0, 64 * 64);
    assert_charges(&absent, &object(4095), 0, 64);
    // At a block's edge: 64 bytes are the entry's own, 65 are one more.
    let absent = |bytes| format!("$['{}']", "z".repeat(bytes));
    assert_charges(&absent(64), &object(64), 0, 64);
    assert_charges(&absent(65), &object(65), 0, 128);
}

/// A bound or an index from the end takes the length first; a forward slice
/// is one pass to its stop, whatever its step; a backward one indexes each.
#[test]
fn an_array_selection_is_charged_the_entries_it_passes() {
    let ten = zeros(10);
    for (text, matched, charged) in [
        ("$[3]", 1, 4),
        ("$[10]", 0, 10),
        ("$[9223372036854775807]", 0, 10),
        ("$[-1]", 1, 20),
        ("$[-10]", 1, 11),
        ("$[-11]", 0, 10),
        ("$[2:5]", 3, 5),
        ("$[2:9:3]", 3, 9),
        ("$[::4]", 3, 10),
        ("$[5:2]", 0, 2),
        ("$[12:]", 0, 10),
        ("$[-3:]", 3, 20),
        ("$[:-8]", 2, 12),
        ("$[::-1]", 10, 10 + 55),
        ("$[3::-2]", 2, 10 + 4 + 2),
        ("$[*]", 10, 10),
        ("$..*", 10, 1 + 10 + 10 + 10),
        ("$[0,0,9]", 3, 3 + 1 + 1 + 10),
        ("$.a", 0, 0),
        ("$", 1, 0),
    ] {
        assert_charges(text, &ten, matched, charged);
    }
}

/// A start is clamped to the ceiling; a limit of zero refuses a path that
/// selects, and not the root.
#[test]
fn a_limit_lowers_the_ceiling_and_never_raises_it() {
    let max = PATH_WALK_ENTRIES_MAX;
    assert_eq!(max, 1 << 22);
    assert_eq!(EntryMeter::new().left(), max);
    for (limit, left) in
        [(0, 0), (1, 1), (max - 1, max - 1), (max, max), (max + 1, max), (u64::MAX, max)]
    {
        assert_eq!(EntryMeter::with_limit(limit).left(), left, "limit {limit}");
    }
    let doc = tape("[0]");
    for (text, answered) in [("$", true), ("$[0]", false), ("$..a", false)] {
        for (form, walked) in walk_both(&path(text), &doc, || EntryMeter::with_limit(0)) {
            assert_eq!(walked.result.is_ok(), answered, "{text} on the {form}: a limit of zero");
        }
    }
}
