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

#![no_main]

use libfuzzer_sys::fuzz_target;
use std::sync::OnceLock;

use inf_doc::TapeDoc;
use inf_doc::limits::DEPTH_MAX;
use inf_doc::model::{self, Value};
use inf_doc::path::{self, EntryMeter, EvalError, EvalLimits, PathProgram};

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
    assert!(values.iter().eq(want), "a read's values");
}

/// Under a lowered meter a read ends where the reference walker does, and
/// never past the limit. The located walk shares its selections and charges,
/// which the unmetered arm compares.
fn exercise_metered(program: &PathProgram) {
    let limits = EvalLimits::default();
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
    }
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
});
