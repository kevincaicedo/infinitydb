//! Path-program fuzz (M3-S08/S09, L9 — same-PR rule for both new
//! decoders): the input drives the **program-byte** decoder and the
//! **path-text** parser in one target.
//!
//! Program arm: arbitrary bytes never panic; accepted programs are
//! canonically stable (decode → re-encode is byte-identity — programs
//! ship inside `DocDelta` records forever, ADR-0217 D2) and evaluate
//! against a fixed document without panicking, with deterministic
//! matches, whose values and charges are the reference walker's.
//!
//! Meter arm (ADR-0217 D6): every accepted program also runs over documents
//! whose nested selections pass more entries than a command may. Under a
//! lowered meter it answers, or is refused, where the walker is.
//!
//! Text arm: arbitrary bytes never panic the parser; accepted text
//! prints canonically, reparses to the identical AST, and compiles to
//! the identical program (the full S08 round-trip under fuzz).
//!
//! Filter arm (ADR-0246 D2, D3): arbitrary bytes never panic the filter
//! production; an accepted filter path prints and reads back to itself, and
//! its walk with a test filter is the reference walker's: selecting every
//! child, it matches and charges as the path with each filter read as `*`,
//! plus each test's fuel; selecting none, it matches nothing; selecting by
//! the child's kind, it is deterministic.

#![no_main]

use libfuzzer_sys::fuzz_target;
use std::sync::OnceLock;

use inf_doc::TapeDoc;
use inf_doc::cursor::MatchValue;
use inf_doc::limits::DEPTH_MAX;
use inf_doc::model::{self, Value};
use inf_doc::path::{
    self, ClassedPath, CompiledPath, EntryMeter, EvalError, EvalLimits, FilterIndex, FilterPath,
    FilterSegment, FilterStop, FilterVerdict, NodeFilter, PathAst, PathProgram, Segment,
};

#[path = "../oracles/path_walker.rs"]
mod path_walker;

use path_walker::Walker;

struct Fixture {
    name: &'static str,
    value: Value,
    bytes: Vec<u8>,
}

impl Fixture {
    fn new(name: &'static str, value: Value) -> Fixture {
        let bytes = model::encode(&value).expect("fixture encodes");
        Fixture { name, value, bytes }
    }
}

/// A fixed evaluation substrate with every container shape a selector
/// can touch (objects, nested arrays, scalars, empties).
fn substrate() -> &'static Fixture {
    static FIXTURE: OnceLock<Fixture> = OnceLock::new();
    FIXTURE.get_or_init(|| {
        let doc = Value::Obj(vec![
            (
                "a".into(),
                Value::Obj(vec![
                    ("a".into(), Value::I64(1)),
                    (
                        "b".into(),
                        Value::Arr(vec![
                            Value::I64(0),
                            Value::Str("s".into()),
                            Value::Obj(vec![("a".into(), Value::Null)]),
                        ]),
                    ),
                ]),
            ),
            (
                "b".into(),
                Value::Arr(vec![
                    Value::Arr(vec![Value::I64(7), Value::I64(8), Value::I64(9)]),
                    Value::Arr(vec![]),
                    Value::Bool(true),
                ]),
            ),
            ("k".into(), Value::F64(2.5)),
            ("empty".into(), Value::Obj(vec![])),
        ]);
        Fixture::new("substrate", doc)
    })
}

/// Entries a walk of the meter arm may pass.
const WALK_ENTRIES_MAX: u64 = 1 << 16;

/// Entries of a wide leaf: sixteen whole passes of one spend the meter.
const LEAF_ENTRIES: usize = 4096;

/// An object chain of the format's depth, and a nest of eight arrays around a
/// wide object and around a wide array.
fn amplifying_docs() -> &'static [Fixture; 3] {
    static FIXTURES: OnceLock<[Fixture; 3]> = OnceLock::new();
    FIXTURES.get_or_init(|| {
        let chain = (1..DEPTH_MAX)
            .fold(Value::Obj(Vec::new()), |node, _| Value::Obj(vec![("a".into(), node)]));
        let nest = |leaf| (0..8).fold(leaf, |node, _| Value::Arr(vec![node]));
        let keys = (0..LEAF_ENTRIES).map(|at| (format!("k{at}"), Value::Null)).collect();
        [
            Fixture::new("chain", chain),
            Fixture::new("nested object", nest(Value::Obj(keys))),
            Fixture::new("nested array", nest(Value::Arr(vec![Value::Null; LEAF_ENTRIES]))),
        ]
    })
}

fn exercise(program: &PathProgram) {
    exercise_unmetered(program);
    exercise_metered(program);
}

/// The values and the charges of both walks are the reference walker's.
fn exercise_unmetered(program: &PathProgram) {
    let substrate = substrate();
    let walker = Walker::run(program, &substrate.value);
    let want: Vec<&Value> = walker.matches.iter().map(|(_, value)| *value).collect();
    let doc = TapeDoc::from_validated_bytes(&substrate.bytes);
    let root = doc.root();
    let limits = EvalLimits::default();
    let spent = |meter: &EntryMeter| EntryMeter::replay().left() - meter.left();
    let mut meter = EntryMeter::replay();
    let located = path::eval_located(program, root, &limits, &mut meter)
        .expect("fixture is far below the cap");
    assert_eq!(spent(&meter), walker.spent, "the located walk's charges");
    let matches = located.matches;
    assert!(
        matches.iter().eq(walker.matches.iter().map(|(at, _)| at.as_slice())),
        "the located walk's matches"
    );
    let values: Vec<Value> =
        located.values.iter().map(|&value| model::from_cursor(value)).collect();
    assert!(values.iter().eq(want.iter().copied()), "the located walk's values");
    // Determinism (L7) + the canonical view never panics.
    let again = path::eval_located(program, root, &limits, &mut EntryMeter::replay())
        .expect("deterministic");
    assert_eq!(matches, again.matches, "evaluation must be deterministic");
    let canonical = matches.canonical();
    assert!(canonical.ids.len() <= matches.len());
    let mut meter = EntryMeter::replay();
    let read =
        path::eval(program, root, &limits, &mut meter).expect("fixture is far below the cap");
    assert_eq!(spent(&meter), walker.spent, "a read's charges");
    let values: Vec<Value> = read.values().iter().map(|&value| model::from_cursor(value)).collect();
    assert!(values.iter().eq(want.iter().copied()), "a read's values");
    // A path of one value has a direct read, which index maintenance takes.
    if let Some(single) = ClassedPath::new(program.clone()).single() {
        let mut meter = EntryMeter::replay();
        let read = single.read(root, &mut meter).expect("fixture is far below the cap");
        assert_eq!(spent(&meter), walker.spent, "a one-value read's charges");
        assert!(read.map(model::from_cursor).iter().eq(want), "a one-value read's value");
    }
}

/// Under a lowered meter a read ends where the reference walker does, and
/// never past the limit. The located walk shares its selections and charges,
/// which the unmetered arm compares.
fn exercise_metered(program: &PathProgram) {
    let limits = EvalLimits::default();
    let classed = ClassedPath::new(program.clone());
    for fixture in amplifying_docs() {
        let walker = Walker::run_within(program, &fixture.value, WALK_ENTRIES_MAX);
        let want =
            if walker.refused { Err(EvalError::TooManyEntries) } else { Ok(walker.matches.len()) };
        let doc = TapeDoc::from_validated_bytes(&fixture.bytes);
        let mut meter = EntryMeter::with_limit(WALK_ENTRIES_MAX);
        let read = path::eval(program, doc.root(), &limits, &mut meter);
        let read = (read.map(|read| read.len()), meter.left());
        let want = (want, WALK_ENTRIES_MAX - walker.spent);
        assert_eq!(read, want, "{}: a read's end and the entries left", fixture.name);
        if let Some(single) = classed.single() {
            let mut meter = EntryMeter::with_limit(WALK_ENTRIES_MAX);
            let read = single.read(doc.root(), &mut meter);
            let read = (read.map(|value| usize::from(value.is_some())), meter.left());
            assert_eq!(read, want, "{}: a one-value read's end and entries left", fixture.name);
        }
    }
}

/// Which children a test filter selects; every test charges `fuel`.
#[derive(Copy, Clone)]
enum Rule {
    All,
    Nothing,
    Scalars,
}

struct TestFilter {
    rule: Rule,
    fuel: u64,
    tests: u64,
}

impl NodeFilter for TestFilter {
    fn test(
        &mut self,
        _: FilterIndex,
        candidate: MatchValue<'_>,
        _: &mut EntryMeter,
    ) -> Result<FilterVerdict, FilterStop> {
        self.tests += 1;
        let selected = match self.rule {
            Rule::All => true,
            Rule::Nothing => false,
            Rule::Scalars => !matches!(candidate, MatchValue::Obj(_) | MatchValue::Arr(_)),
        };
        Ok(FilterVerdict { selected, fuel_used: self.fuel })
    }
}

/// The filter path's walk over the substrate under `rule`: its values, the
/// entries it charged and the tests it ran.
fn filtered_walk(path: &FilterPath, rule: Rule, fuel: u64) -> (Vec<Value>, u64, u64) {
    let doc = TapeDoc::from_validated_bytes(&substrate().bytes);
    let mut filter = TestFilter { rule, fuel, tests: 0 };
    let mut meter = EntryMeter::replay();
    let read =
        path::eval_filtered(path, doc.root(), &EvalLimits::default(), &mut meter, &mut filter)
            .expect("the substrate is far below every cap");
    let values = read.values().iter().map(|&value| model::from_cursor(value)).collect();
    (values, EntryMeter::replay().left() - meter.left(), filter.tests)
}

/// The same path with each filter read as `*`, `..[?(…)]` as `..*`.
fn star_twin(path: &FilterPath) -> PathProgram {
    let ast = path.decode();
    let segments = ast
        .segments
        .into_iter()
        .map(|segment| match segment {
            FilterSegment::Plain(plain) => plain,
            FilterSegment::Filter(_) => Segment::ChildAny,
            FilterSegment::DescendFilter(_) => Segment::Descend(Box::new(Segment::ChildAny)),
        })
        .collect();
    path::encode_ast(&PathAst { legacy: ast.legacy, segments })
        .expect("`*` is no longer than a filter's op")
}

fn exercise_filtered(path: &FilterPath) {
    let ast = path.decode();
    let printed = path::print_filtered(&ast);
    let Ok(CompiledPath::Filtered(again)) =
        path::compile_filtered(printed.as_bytes(), path::PATH_BYTES_CEILING)
    else {
        panic!("a printed filter path reads back: {printed}");
    };
    assert_eq!(again.decode(), ast, "print(parse(text)) reads back: {printed}");
    let star = star_twin(path);
    exercise(&star);
    let walker = Walker::run(&star, &substrate().value);
    let want: Vec<Value> = walker.matches.iter().map(|(_, value)| (*value).clone()).collect();
    let (values, spent, _) = filtered_walk(path, Rule::All, 0);
    assert_eq!(values, want, "selecting every child, the values of the `*` twin");
    assert_eq!(spent, walker.spent, "selecting every child at no fuel, the `*` twin's charges");
    let (fueled, fueled_spent, tests) = filtered_walk(path, Rule::All, 3);
    assert_eq!(fueled, want, "fuel moves no selection");
    // A debug build walks twice, the second on a scratch meter, so each child
    // is tested twice and charged once.
    let runs = if cfg!(debug_assertions) { 2 } else { 1 };
    assert_eq!(tests % runs, 0, "each run tests alike");
    assert_eq!(fueled_spent, spent + 3 * (tests / runs), "each test's fuel, on the meter");
    let (none, _, _) = filtered_walk(path, Rule::Nothing, 1);
    assert!(none.is_empty(), "every match passes a filter that selects nothing");
    assert_eq!(filtered_walk(path, Rule::Scalars, 2), filtered_walk(path, Rule::Scalars, 2));
}

fuzz_target!(|data: &[u8]| {
    // Program-byte arm (the replay trust boundary).
    if let Ok(program) = PathProgram::from_bytes(data) {
        let ast = program.decode();
        let re = path::encode_ast(&ast).expect("accepted bytes re-encode under the ceiling");
        assert_eq!(
            re.as_bytes(),
            data,
            "canonical stability: accepted program bytes re-encode identically"
        );
        exercise(&program);
    }
    // Text arm (the S08 parser + printer + compiler loop).
    if let Ok(ast) = path::parse_ast(data) {
        let printed = path::ast::print(&ast);
        let reparsed = path::parse_ast(printed.as_bytes()).expect("canonical print reparses");
        assert_eq!(reparsed, ast, "print(parse(text)) must reparse identically");
        // `compile ≡ parse+encode` at the text ceiling, including the one
        // way both may refuse: a program past `PROGRAM_BYTES_CEILING`
        // (F-L10-04 — the encoder refuses typed instead of emitting it).
        match (path::compile_with_max_bytes(data, path::PATH_BYTES_CEILING), path::encode_ast(&ast))
        {
            (Ok(program), Ok(encoded)) => {
                assert_eq!(encoded.as_bytes(), program.as_bytes(), "compile ≡ parse+encode");
                exercise(&program);
            }
            (Err(a), Err(b)) => {
                assert_eq!(a.kind, path::PathErrorKind::PathTooLong, "{a:?}");
                assert_eq!(b.kind, path::PathErrorKind::PathTooLong, "{b:?}");
            }
            (a, b) => panic!("compile ≢ parse+encode: {:?} vs {:?}", a.err(), b.err()),
        }
    }
    // Filter arm (the production `compile_filtered` alone reads), and the
    // cache's entry against the plain compile: every `JSON.*` path goes
    // through the first, so a filterless text compiles to one program on both.
    let plain = path::compile_with_max_bytes(data, path::PATH_BYTES_CEILING);
    match path::compile_filtered(data, path::PATH_BYTES_CEILING) {
        Ok(CompiledPath::Plain(program)) => {
            let plain = plain.expect("a text the cache's entry reads as plain compiles plain");
            assert_eq!(program.as_bytes(), plain.as_bytes(), "one program on both entries");
        }
        Ok(CompiledPath::Filtered(filtered)) => exercise_filtered(&filtered),
        Err(_) => assert!(plain.is_err(), "a text the plain compile takes, the cache's takes"),
    }
});
