//! What `apply` charges for a write's plan (ADR-0217 D6, D9): the entries a
//! site's reads pass, its copies by the block and nothing for the request's
//! own operand. Each row is sized by hand from the charge rule, beside its
//! walk's; each goes red under `inf_canary_path_meter_off`, which spends
//! nothing.
#![allow(
    clippy::disallowed_methods,
    reason = "test target: each call starts its own entry meter, not cell code"
)]

use inf_doc::apply::{ApplyError, ApplyOp, Number, apply, array_operand};
use inf_doc::limits::PATH_WALK_ENTRIES_MAX;
use inf_doc::path::{EntryMeter, EvalError, EvalLimits, compile_with_max_bytes};
use inf_doc::{DocLimits, HEADER_LEN, JsonParser, TapeDoc};

fn tape(json: &str) -> Vec<u8> {
    JsonParser::new().parse(json.as_bytes()).expect("fixture parses").to_vec()
}

fn fragment(json: &str) -> Vec<u8> {
    tape(json)[HEADER_LEN..].to_vec()
}

/// `op` at `path` charges `charged`: it answers with that much left to spend
/// and is refused with one entry less.
fn assert_charges(json: &str, path: &str, op: &ApplyOp<'_>, charged: u64) {
    let bytes = tape(json);
    let doc = TapeDoc::from_validated_bytes(&bytes);
    let program = compile_with_max_bytes(path.as_bytes(), usize::MAX).expect("path compiles");
    let run = |meter: &mut EntryMeter| {
        apply(&doc, &program, op, &EvalLimits::default(), DocLimits::FORMAT, meter).map(|_| ())
    };
    let mut meter = EntryMeter::new();
    run(&mut meter).expect("a whole meter answers");
    assert_eq!(PATH_WALK_ENTRIES_MAX - meter.left(), charged, "{path} {op:?}: entries charged");
    run(&mut EntryMeter::with_limit(charged)).expect("what it charges is enough");
    if let Some(short) = charged.checked_sub(1) {
        let refused = run(&mut EntryMeter::with_limit(short));
        let spent = Err(ApplyError::Eval(EvalError::TooManyEntries));
        assert_eq!(refused, spent, "{path} {op:?}: one entry short");
    }
}

const TEN: &str = "[0,0,0,0,0,0,0,0,0,0]";

/// A splice takes the length and walks to its element; at the end it walks to
/// none. The operand's thousand elements are the request's own.
#[test]
fn a_splice_is_charged_the_length_and_its_element() {
    let elements = array_operand(&vec![fragment("0").as_slice(); 1000]).expect("operand");
    assert_charges(TEN, "$", &ApplyOp::ArrAppend { elements: &elements }, 10);
    assert_charges("[[],[],[0]]", "$[*]", &ApplyOp::ArrAppend { elements: &elements }, 3 + 1);
    for (index, charged) in [(0, 10 + 1), (3, 10 + 4), (-1, 10 + 10), (10, 10)] {
        let op = ApplyOp::ArrInsert { index, elements: &elements };
        assert_charges(TEN, "$", &op, charged);
    }
}

/// A pop takes the length and walks to its element; a trim walks to both ends
/// of its window, which it copies by the block.
#[test]
fn a_pop_and_a_trim_are_charged_the_elements_they_pass() {
    for (index, charged) in [(0, 10 + 1), (3, 10 + 4), (-1, 10 + 10), (99, 10 + 10)] {
        assert_charges(TEN, "$", &ApplyOp::ArrPop { index }, charged);
    }
    assert_charges("[]", "$", &ApplyOp::ArrPop { index: 0 }, 0);
    for (start, stop, charged) in
        [(2, 4, 10 + 3 + 5 + 1), (0, -1, 10), (5, 2, 10), (0, 0, 10 + 1 + 1 + 1)]
    {
        assert_charges(TEN, "$", &ApplyOp::ArrTrim { start, stop }, charged);
    }
    // 102 tape bytes an element: 204 kept, four blocks of them.
    let strings = format!("[{0},{0},{0}]", format!("\"{}\"", "s".repeat(100)));
    let op = ApplyOp::ArrTrim { start: 0, stop: 1 };
    assert_charges(&strings, "$", &op, 3 + 1 + 2 + 4);
    // Inside a planned edit a site is charged its length and its own element,
    // and no copy. The walk: one, and three a descendant of six.
    let nest = r#"{"x":[[1,2],[3]]}"#;
    let trimmed = (2 + 1 + 1 + 1) + 2 + 1;
    assert_charges(nest, "$..*", &ApplyOp::ArrTrim { start: 0, stop: 0 }, 19 + trimmed);
    let popped = (2 + 2) + (2 + 2) + (1 + 1);
    assert_charges(nest, "$..*", &ApplyOp::ArrPop { index: -1 }, 19 + popped);
}

/// A member's search passes the entries up to it, each with its compare.
#[test]
fn a_member_set_is_charged_its_search() {
    let value = fragment("7");
    let object = r#"{"a":0,"b":0,"c":0,"d":0,"e":0}"#;
    for (key, charged) in [("a", 1), ("c", 3), ("e", 5), ("z", 5)] {
        let op = ApplyOp::SetMember { key: key.as_bytes(), fragment: &value };
        assert_charges(object, "$", &op, charged);
    }
    let long = |last: char| format!("{}{last}", "k".repeat(4095));
    let object = format!(r#"{{"{}":0,"{}":0,"s":0}}"#, long('a'), long('b'));
    let key = long('z');
    let op = ApplyOp::SetMember { key: key.as_bytes(), fragment: &value };
    assert_charges(&object, "$", &op, 64 + 64 + 1);
}

/// A string's append copies the old one by the block; a verdict on the site's
/// own variant, and a replacement, read nothing.
#[test]
fn a_string_append_is_charged_its_copy_and_a_scalar_nothing() {
    for (bytes, charged) in [(0, 0), (1, 1), (64, 1), (65, 2), (130, 3)] {
        let json = format!("\"{}\"", "s".repeat(bytes));
        assert_charges(&json, "$", &ApplyOp::StrAppend(b"tail"), charged);
    }
    let long = fragment(&format!("\"{}\"", "x".repeat(4096)));
    assert_charges(TEN, "$", &ApplyOp::SetReplace { fragment: &long }, 0);
    assert_charges(TEN, "$", &ApplyOp::Clear, 0);
    assert_charges("[0]", "$[0]", &ApplyOp::Del, 1);
    assert_charges("true", "$", &ApplyOp::Toggle, 0);
    assert_charges("1", "$", &ApplyOp::NumIncrBy(Number::I64(1)), 0);
}

/// A merge charges its entries, its probes and its bytes; the patch's index
/// is built once, whatever its sites; one inside a planned edit charges none.
#[test]
fn a_merge_is_charged_its_sites_and_its_index_once() {
    let patch = fragment(r#"{"a":1,"b":2}"#);
    let op = ApplyOp::Merge { patch: &patch };
    // Two probes a key of the patch and of the target, an entry each, one
    // block of output.
    assert_charges(r#"{"c":0}"#, "$", &op, 2 * 2 + (1 + 2) + 2 + 1);
    assert_charges(r#"[{"c":0},{"c":0}]"#, "$[*]", &op, 2 + 2 * 2 + 2 * ((1 + 2) + 2 + 1));
    // Over no object: the patch's entries and the output.
    assert_charges("[1]", "$[0]", &op, 1 + 2 + 1);
    // A patch that is no object is the output.
    let text = fragment(&format!("\"{}\"", "x".repeat(200)));
    assert_charges("[1]", "$[0]", &ApplyOp::Merge { patch: &text }, 1 + 4);
    // Two sites, the second inside the first's edit. The walk: one, two a
    // descendant of three, and a key search of one entry in each object.
    let nest = r#"{"a":{"a":{"q":1}}}"#;
    let walk = 1 + 2 * 3 + 3;
    assert_charges(nest, "$..a", &op, walk + 2 * 2 + (1 + 2) + 2 + 1);
}
