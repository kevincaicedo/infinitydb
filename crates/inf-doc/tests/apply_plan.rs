//! The plan of a write's sites (ADR-0217 D9), on its answers: the sum of its
//! replacements refuses no output the output's own check admits, and a site
//! inside an earlier edit answers what it answers alone.
#![allow(
    clippy::disallowed_methods,
    reason = "test target: each call starts its own entry meter, not cell code"
)]

use inf_doc::apply::{
    ApplyError, ApplyOp, ApplyOutcome, MatchResult, Number, apply, array_operand,
};
use inf_doc::limits::DEPTH_MAX;
use inf_doc::path::{EntryMeter, EvalLimits, compile};
use inf_doc::{DocLimits, HEADER_LEN, JsonParser, TapeDoc, decode_apply_op, encode_apply_op};

fn tape(json: &str) -> Vec<u8> {
    JsonParser::new().parse(json.as_bytes()).expect("fixture parses").to_vec()
}

/// The header-less canonical fragment of `json`.
fn fragment(json: &str) -> Vec<u8> {
    tape(json)[HEADER_LEN..].to_vec()
}

/// A string of `len` bytes, as JSON text.
fn text(len: usize) -> String {
    format!("\"{}\"", "s".repeat(len))
}

fn document(outcome: ApplyOutcome) -> Vec<u8> {
    outcome.document.expect("each row edits").as_bytes().to_vec()
}

/// `op` at `path`, answered at its own output's length as its body cap and
/// refused one byte below it. Replay's cap is that length (ADR-0169 D2), so a
/// sum over it would fail a recorded delta at boot: the op decoded from its
/// record is applied as replay applies it. `outside` is the output the
/// replacements are not: a form whose `outside` is none refuses its own output
/// at one byte counted too many.
fn assert_admitted_at_its_own_length(
    json: &str,
    path: &str,
    op: &ApplyOp<'_>,
    replaced: usize,
    outside: usize,
) {
    let at = format!("{path} {op:?} over {json:.40}");
    let pre = tape(json);
    let pre = TapeDoc::from_bytes(&pre).expect("validates");
    let program = compile(path.as_bytes()).expect("path compiles");
    let write = |op: &ApplyOp<'_>, body_max: usize, limits: EvalLimits, mut meter: EntryMeter| {
        let doc_limits = DocLimits::new(DEPTH_MAX, body_max);
        apply(&pre, &program, op, &limits, doc_limits, &mut meter)
    };
    let live = |body_max| write(op, body_max, EvalLimits::default(), EntryMeter::new());
    let outcome = live(usize::MAX).expect("within the format");
    let witness = EvalLimits { max_matches: outcome.results.len() as u32 };
    let whole = document(outcome);
    let body = whole.len() - HEADER_LEN;
    assert_eq!(body, replaced + outside, "{at}: the row's own lengths");
    assert_eq!(live(body).map(document).as_ref(), Ok(&whole), "{at}: at its own length");
    assert_eq!(live(body - 1).map(document), Err(ApplyError::TooLarge), "{at}: one byte below it");

    let mut operand = Vec::new();
    let opcode = encode_apply_op(op, &mut operand);
    let recorded = decode_apply_op(opcode as u8, &operand).expect("a recorded op decodes");
    let replayed = write(&recorded, body, witness, EntryMeter::replay());
    assert_eq!(replayed.map(document), Ok(whole), "{at}: replayed");
}

/// A replacement each of these makes is the whole output.
#[test]
fn each_whole_replacement_is_admitted_at_its_outputs_own_length() {
    let whole = |json: &str, op: &ApplyOp<'_>, replaced: usize| {
        assert_admitted_at_its_own_length(json, "$", op, replaced, 0);
    };
    // Borrowed: the operand, or a constant.
    for len in [0, 31, 32, 255, 256, 70_000] {
        let value = fragment(&text(len));
        whole("0", &ApplyOp::SetReplace { fragment: &value }, value.len());
        whole("0", &ApplyOp::Merge { patch: &value }, value.len());
    }
    whole("[1,2]", &ApplyOp::Clear, 4);
    whole("{\"a\":1}", &ApplyOp::Clear, 4);
    whole("77777", &ApplyOp::Clear, 1);
    whole("true", &ApplyOp::Toggle, 1);
    // A number: a one-byte, a varint and a float encoding.
    for (json, operand, replaced) in [
        ("1", Number::I64(1), 1),
        ("1", Number::I64(300), 3),
        ("1", Number::I64(i64::MAX - 1), 11),
        ("1", Number::F64(0.25), 9),
    ] {
        whole(json, &ApplyOp::NumIncrBy(operand), replaced);
    }
    whole("300", &ApplyOp::NumMultBy(Number::I64(2)), 3);
    whole("300", &ApplyOp::NumMultBy(Number::F64(0.5)), 9);
    // A string appended to, at each header's first and last length.
    for (old, header) in [(0, 1), (27, 1), (28, 2), (251, 2), (252, 4), (70_000, 4)] {
        whole(&text(old), &ApplyOp::StrAppend(b"tail"), header + old + 4);
    }
    // A trim's window, and the empty one.
    let strings = format!("[{0},{0},{0}]", text(100));
    for (start, stop, replaced) in [(0, 1, 4 + 2 * 102), (1, 1, 4 + 102), (2, 0, 4)] {
        whole(&strings, &ApplyOp::ArrTrim { start, stop }, replaced);
    }
    // A merge, its site's entries and its own.
    let patch = fragment(r#"{"b":null,"c":{"d":2}}"#);
    whole(r#"{"a":1,"b":0}"#, &ApplyOp::Merge { patch: &patch }, 4 + 3 + (2 + 4 + 3));
    whole("0", &ApplyOp::Merge { patch: &patch }, 4 + (2 + 4 + 3));
}

/// A replacement inside a container the output keeps: the container's header
/// is four bytes the sum does not hold, whatever the sites.
#[test]
fn each_inner_replacement_is_admitted_at_its_outputs_own_length() {
    let value = fragment(&text(40));
    let member = ApplyOp::SetMember { key: b"k", fragment: &value };
    let (entry, header) = (2 + value.len(), 4);
    let inner = |json: &str, path: &str, op: &ApplyOp<'_>, replaced, outside| {
        assert_admitted_at_its_own_length(json, path, op, replaced, outside);
    };
    inner("{}", "$", &member, entry, header);
    inner("[{},{},{}]", "$[*]", &member, 3 * entry, header + 3 * header);
    inner(r#"{"k":0}"#, "$", &member, value.len(), header + 2);
    let long = "k".repeat(300);
    let member = ApplyOp::SetMember { key: long.as_bytes(), fragment: &value };
    inner("{}", "$", &member, 4 + 300 + value.len(), header);
    let elements = array_operand(&[&value[..], &value[..]]).expect("operand");
    inner("[]", "$", &ApplyOp::ArrAppend { elements: &elements }, 2 * value.len(), header);
    let insert = ApplyOp::ArrInsert { index: 0, elements: &elements };
    inner("[0]", "$", &insert, 2 * value.len(), header + 1);
    inner("[[],[]]", "$[*]", &insert, 4 * value.len(), header + 2 * header);
    // A removal's replacement is empty.
    inner(r#"{"a":1,"b":2}"#, "$.a", &ApplyOp::Del, 0, header + 3);
    inner("[1,2]", "$", &ApplyOp::ArrPop { index: 0 }, 0, header + 1);
}

/// `op` at `path` with `body_max` as its body cap, live and as replay applies
/// its record (its witness, replay's meter): the two answers, live first.
fn both(
    json: &str,
    path: &str,
    op: &ApplyOp<'_>,
    body_max: usize,
) -> [Result<Vec<u8>, ApplyError>; 2] {
    let pre = tape(json);
    let pre = TapeDoc::from_bytes(&pre).expect("validates");
    let program = compile(path.as_bytes()).expect("path compiles");
    let write = |op: &ApplyOp<'_>, limits: EvalLimits, mut meter: EntryMeter| {
        let doc_limits = DocLimits::new(DEPTH_MAX, body_max);
        apply(&pre, &program, op, &limits, doc_limits, &mut meter).map(document)
    };
    let mut operand = Vec::new();
    let opcode = encode_apply_op(op, &mut operand);
    let recorded = decode_apply_op(opcode as u8, &operand).expect("a recorded op decodes");
    let witness = EvalLimits { max_matches: SITES_MAX };
    [
        write(op, EvalLimits::default(), EntryMeter::new()),
        write(&recorded, witness, EntryMeter::replay()),
    ]
}

/// A bound on the sites of each row below.
const SITES_MAX: u32 = 8;

/// The order of a write's refusals (ADR-0169 D1): the site whose replacement
/// takes the planned bytes past the body cap is `TooLarge` there, ahead of a
/// later site's own error. `ahead` holds that site first, `behind` the erring
/// one, each write's cap its document's own length; with the cap away `ahead`
/// answers `error` too, so the row holds the order and not the fixture.
fn assert_too_large_ahead_of(error: ApplyError, ahead: &str, behind: &str, op: &ApplyOp<'_>) {
    let cap = |json: &str| tape(json).len() - HEADER_LEN;
    let write = |json: &str, body_max| both(json, "$[*]", op, body_max);
    let at = format!("{op:?} over {ahead}");
    assert_eq!(write(ahead, cap(ahead)), refused(ApplyError::TooLarge), "{at}");
    assert_eq!(write(behind, cap(behind)), refused(error), "{at}: the erring site first");
    assert_eq!(write(ahead, usize::MAX), refused(error), "{at}: with the cap away");
}

/// One refusal, live and replayed.
fn refused(error: ApplyError) -> [Result<Vec<u8>, ApplyError>; 2] {
    [Err(error), Err(error)]
}

#[test]
fn too_large_answers_ahead_of_a_later_sites_index_out_of_bounds() {
    let value = fragment(&text(40));
    let elements = array_operand(&[&value[..]]).expect("operand");
    let insert = ApplyOp::ArrInsert { index: 1, elements: &elements };
    assert_too_large_ahead_of(ApplyError::OutOfBounds, "[[0],[]]", "[[],[0]]", &insert);
}

#[test]
fn too_large_answers_ahead_of_a_later_sites_overflow() {
    let add = ApplyOp::NumIncrBy(Number::I64(1 << 40));
    let (ahead, behind) = ("[0,0,0,0,9223372036854775807]", "[9223372036854775807,0,0,0,0]");
    assert_too_large_ahead_of(ApplyError::Overflow, ahead, behind, &add);
}

#[test]
fn too_large_answers_ahead_of_a_later_sites_result_that_is_not_a_number() {
    let times = ApplyOp::NumMultBy(Number::F64(1e308));
    assert_too_large_ahead_of(ApplyError::NotANumber, "[0,0,1e308]", "[1e308,0,0]", &times);
}

/// The depth check follows the whole plan, so no site order puts it first: the
/// cap away is its control.
#[test]
fn too_large_answers_ahead_of_the_depth_check() {
    let deep = fragment(&format!("{}{}", "[".repeat(DEPTH_MAX), "]".repeat(DEPTH_MAX)));
    let set = ApplyOp::SetReplace { fragment: &deep };
    assert_eq!(both("[0]", "$[0]", &set, deep.len() - 1), refused(ApplyError::TooLarge));
    assert_eq!(both("[0]", "$[0]", &set, deep.len()), refused(ApplyError::DepthExceeded));
}

/// `$..a` finds the outer value and one inside it: the inner site is planned
/// no edit and is set all the same.
#[test]
fn a_replace_sets_the_sites_inside_an_earlier_edit() {
    let pre = tape(r#"{"a":{"a":[1],"b":{"a":2}},"c":{"a":3}}"#);
    let doc = TapeDoc::from_bytes(&pre).expect("validates");
    let value = fragment("7");
    let outcome = apply(
        &doc,
        &compile(b"$..a").expect("path compiles"),
        &ApplyOp::SetReplace { fragment: &value },
        &EvalLimits::default(),
        DocLimits::FORMAT,
        &mut EntryMeter::new(),
    )
    .expect("the write answers");
    assert_eq!(outcome.results, [MatchResult::Set; 4]);
    assert_eq!(outcome.applied, 4);
    let written = outcome.document.expect("the outer sites are written");
    assert_eq!(written.as_bytes(), tape(r#"{"a":7,"c":{"a":7}}"#));
}
