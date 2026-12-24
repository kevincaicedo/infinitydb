//! The swept points: what each one reads or writes, and its answer, read off
//! the JSON text by another parser.

use inf_alloc::arena::{Arena, ArenaConfig};
use inf_doc::apply::{ApplyOp, MatchResult, apply};
use inf_doc::path::{self, EntryMeter, EvalLimits, PathProgram};
use inf_doc::{ArenaDoc, DocLimits, JsonParser, MatchValue, TapeDoc};

use crate::doc_corpus::{self, CANONICAL_SEED};

pub const SIZES: [u64; 4] = [1 << 10, 64 << 10, 1 << 20, 8 << 20];
pub const WIDTHS: [u64; 3] = [100, 1_000, 5_000];
pub const COUNTS: [u64; 4] = [100, 1_000, 10_000, 20_000];
pub const POSITIONS: [u64; 4] = [0, 2_500, 5_000, 9_999];

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum Series {
    /// `ARRAPPEND` of one integer to `$.items`, the document its items.
    AppendPacked,
    /// The same with eight items, the rest of the document one string.
    AppendPadded,
    /// `$.<key>` of a flat object, the key at a position.
    Member,
    /// A key the object does not hold.
    MemberAbsent,
    /// `ARRLEN`, `$.items[-1]` and `ARRPOP` of an array of objects.
    Length,
    Last,
    Pop,
    /// `$[n].qty` of the 10,000-element corpus array: the tape it rests as,
    /// and the arena tree it rested as before (ADR-0046 D1).
    ElementTape,
    ElementTree,
}

/// One point: `width` is the document's text bytes, keys or elements, `at`
/// the position read in it.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct Spec {
    pub series: Series,
    pub width: u64,
    pub at: u64,
}

pub fn specs() -> Vec<Spec> {
    let mut specs = Vec::new();
    for series in [Series::AppendPacked, Series::AppendPadded] {
        specs.extend(SIZES.map(|width| Spec { series, width, at: width }));
    }
    for width in WIDTHS {
        let positions = [0, width / 2, width - 1];
        specs.extend(positions.map(|at| Spec { series: Series::Member, width, at }));
    }
    specs.extend(WIDTHS.map(|width| Spec { series: Series::MemberAbsent, width, at: width }));
    for series in [Series::Length, Series::Last, Series::Pop] {
        specs.extend(COUNTS.map(|width| Spec { series, width, at: width - 1 }));
    }
    for series in [Series::ElementTape, Series::ElementTree] {
        specs.extend(POSITIONS.map(|at| Spec { series, width: 10_000, at }));
    }
    specs
}

/// The elements under `$.items` of a document of `width`, for the series that
/// have them.
pub fn items(series: Series, width: u64) -> u64 {
    match series {
        // An item is at most 62 bytes of text and a comma.
        Series::AppendPacked => width / 72,
        Series::AppendPadded => 8,
        Series::Length | Series::Last | Series::Pop => width,
        Series::Member | Series::MemberAbsent | Series::ElementTape | Series::ElementTree => {
            unreachable!("no items")
        }
    }
}

/// What one operation answered, and the bytes of the image it wrote.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct Answer {
    pub digest: u64,
    pub written_bytes: u64,
}

pub struct Point {
    pub text_bytes: u64,
    pub tape_bytes: u64,
    pub expected: u64,
    series: Series,
    doc: Vec<u8>,
    program: PathProgram,
    operand: Vec<u8>,
    tree: Option<(Arena, ArenaDoc)>,
}

impl Point {
    pub fn build(spec: Spec) -> Point {
        let width = usize::try_from(spec.width).expect("a fixture's width");
        let at = usize::try_from(spec.at).expect("a fixture's position");
        let held = || usize::try_from(items(spec.series, spec.width)).expect("a fixture's items");
        let (json, path) = match spec.series {
            Series::AppendPacked | Series::AppendPadded => {
                (sized(width, held()), "$.items".to_string())
            }
            Series::Length | Series::Pop => (counted(held()), "$.items".to_string()),
            Series::Last => (counted(held()), "$.items[-1].id".to_string()),
            Series::Member => {
                let json = doc_corpus::wide_object(CANONICAL_SEED, width);
                let path = format!("$.{}", doc_corpus::wide_object_key(&json, at));
                (json, path)
            }
            Series::MemberAbsent => {
                (doc_corpus::wide_object(CANONICAL_SEED, width), "$.absent_0000".to_string())
            }
            Series::ElementTape | Series::ElementTree => {
                (doc_corpus::shape(CANONICAL_SEED, "wide-array").json, format!("$[{at}].qty"))
            }
        };
        let doc = JsonParser::new().parse(json.as_bytes()).expect("a fixture parses");
        let tree = (spec.series == Series::ElementTree).then(|| {
            let mut arena = Arena::new(ArenaConfig::default());
            let tape = TapeDoc::from_bytes(&doc).expect("a fixture validates");
            let tree = ArenaDoc::from_tape(&tape, &mut arena).expect("a fixture morphs");
            (arena, tree)
        });
        let one = inf_doc::model::encode_fragment(&inf_doc::model::Value::I64(1)).expect("encodes");
        Point {
            text_bytes: json.len() as u64,
            tape_bytes: doc.len() as u64,
            expected: expected(spec, &json, &path),
            series: spec.series,
            program: path::compile(path.as_bytes()).expect("a fixture's path compiles"),
            operand: inf_doc::array_operand(&[&one]).expect("one integer fits"),
            doc,
            tree,
        }
    }

    pub fn run(&self, meter: &mut EntryMeter) -> Answer {
        let tape = TapeDoc::from_validated_bytes(&self.doc);
        match self.series {
            Series::AppendPacked | Series::AppendPadded => {
                self.write(&tape, &ApplyOp::ArrAppend { elements: &self.operand }, meter)
            }
            Series::Pop => self.write(&tape, &ApplyOp::ArrPop { index: -1 }, meter),
            Series::Member
            | Series::MemberAbsent
            | Series::Length
            | Series::Last
            | Series::ElementTape => self.read(tape.root(), meter),
            Series::ElementTree => {
                let (arena, tree) = self.tree.as_ref().expect("built for this series");
                self.read(tree.root_value(arena), meter)
            }
        }
    }

    fn read(&self, root: MatchValue<'_>, meter: &mut EntryMeter) -> Answer {
        let found = path::eval(&self.program, root, &EvalLimits::default(), meter)
            .expect("a fixture is under the ceiling");
        let digest = match found.values() {
            [] => ABSENT,
            [MatchValue::Arr(array)] => count_digest(array.len(meter).expect("under the ceiling")),
            [value] => digest(*value),
            [_, _, ..] => panic!("a fixture's path matches once"),
        };
        Answer { digest, written_bytes: 0 }
    }

    fn write(&self, tape: &TapeDoc<'_>, op: &ApplyOp<'_>, meter: &mut EntryMeter) -> Answer {
        let limits = EvalLimits::default();
        let outcome = apply(tape, &self.program, op, &limits, DocLimits::FORMAT, meter)
            .expect("a fixture's write is in range");
        let digest = match outcome.results[..] {
            [MatchResult::Len(count)] => count_digest(count),
            [MatchResult::Popped(at)] => {
                let MatchValue::Obj(popped) = tape.value_at(at) else {
                    panic!("items are objects")
                };
                digest(popped.get(b"id", meter).expect("under the ceiling").expect("an item's id"))
            }
            _ => panic!("one match, one result"),
        };
        let written = outcome.document.expect("the write changes the document");
        Answer { digest, written_bytes: std::hint::black_box(&written).as_bytes().len() as u64 }
    }
}

fn sized(text_bytes: usize, items: usize) -> String {
    doc_corpus::sized_items(CANONICAL_SEED, text_bytes, items)
}

fn counted(items: usize) -> String {
    sized(items * 64 + 256, items)
}

/// No digest is 0, so an operation that did not run never adds up to one
/// that did.
const ABSENT: u64 = 1;

fn count_digest(count: u64) -> u64 {
    count + 2
}

fn digest(value: MatchValue<'_>) -> u64 {
    match value {
        MatchValue::Null => 2,
        MatchValue::Bool(value) => 3 + u64::from(value),
        MatchValue::I64(value) => 5 + value.unsigned_abs(),
        MatchValue::F64(value) => value.to_bits(),
        MatchValue::Str(value) => 5 + value.len() as u64,
        MatchValue::Obj(_) | MatchValue::Arr(_) => panic!("a fixture's answer is a scalar"),
    }
}

/// The answer by `serde_json`, which shares nothing with the path engine.
fn expected(spec: Spec, json: &str, path: &str) -> u64 {
    let doc: serde_json::Value = serde_json::from_str(json).expect("a fixture is JSON");
    let at = usize::try_from(spec.at).expect("a fixture's position");
    let items = |doc: &serde_json::Value| doc["items"].as_array().expect("items").clone();
    match spec.series {
        Series::AppendPacked | Series::AppendPadded => count_digest(items(&doc).len() as u64 + 1),
        Series::Length => count_digest(items(&doc).len() as u64),
        Series::Last | Series::Pop => json_digest(&items(&doc).last().expect("an item")["id"]),
        Series::Member => json_digest(&doc[path.strip_prefix("$.").expect("a member path")]),
        Series::MemberAbsent => ABSENT,
        Series::ElementTape | Series::ElementTree => json_digest(&doc[at]["qty"]),
    }
}

fn json_digest(value: &serde_json::Value) -> u64 {
    use serde_json::Value;
    match value {
        Value::Null => 2,
        Value::Bool(value) => 3 + u64::from(*value),
        Value::Number(number) => match number.as_i64() {
            Some(value) => 5 + value.unsigned_abs(),
            None => number.as_f64().expect("a float").to_bits(),
        },
        Value::String(value) => 5 + value.len() as u64,
        Value::Array(_) | Value::Object(_) => panic!("a fixture's answer is a scalar"),
    }
}
