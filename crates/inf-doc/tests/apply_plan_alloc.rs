//! What `apply` allocates while it plans a write's sites (ADR-0217 D9): no
//! replacement byte past the write's body cap exists before the refusal, and
//! no site inside an earlier planned edit builds bytes of its own. Read on
//! the thread-local counter, as `scalar_patch_alloc` says why: bytes
//! requested, frees not subtracted, so a bound here also bounds the peak.
//!
//! Each shape's unbounded plan is 100 to 200 MiB: large against its bound,
//! small against a test box.

#![allow(
    clippy::disallowed_methods,
    reason = "test target: each call starts its own entry meter, not cell code"
)]

use inf_alloc::CountingAllocator;
use inf_doc::apply::{ApplyError, ApplyOp, ApplyOutcome, MatchResult, apply, array_operand};
use inf_doc::path::{EntryMeter, EvalError, EvalLimits, compile};
use inf_doc::{DocLimits, HEADER_LEN, JsonParser, TapeDoc};

#[global_allocator]
static ALLOC: CountingAllocator = CountingAllocator::new();

const MIB: u64 = 1 << 20;

/// `count` copies of `element` as a JSON array's text.
fn array(count: usize, element: &str) -> String {
    format!("[{}]", vec![element; count].join(","))
}

/// The header-less canonical fragment of `json`.
fn fragment(json: &str) -> Vec<u8> {
    JsonParser::new().parse(json.as_bytes()).expect("fixture parses")[HEADER_LEN..].to_vec()
}

/// `apply` of `op` at `path` over `json`, and the bytes this thread
/// requested inside it.
fn measured(json: &str, path: &str, op: &ApplyOp<'_>) -> (Result<ApplyOutcome, ApplyError>, u64) {
    let bytes = JsonParser::new().parse(json.as_bytes()).expect("fixture parses");
    let doc = TapeDoc::from_validated_bytes(&bytes);
    let program = compile(path.as_bytes()).expect("path compiles");
    let before = ALLOC.thread_bytes();
    let outcome = apply(
        &doc,
        &program,
        op,
        &EvalLimits::default(),
        DocLimits::FORMAT,
        &mut EntryMeter::new(),
    );
    (outcome, ALLOC.thread_bytes() - before)
}

/// A 1 MiB value at each of 128 sites is 128 MiB of output against a 16 MiB
/// cap: refused on the sum, with no copy of the operand built.
#[test]
fn a_replace_past_the_body_cap_is_refused_before_its_bytes_exist() {
    let value = fragment(&format!("\"{}\"", "x".repeat(1 << 20)));
    let op = ApplyOp::SetReplace { fragment: &value };
    let (outcome, requested) = measured(&array(128, "0"), "$[*]", &op);
    assert_eq!(outcome.expect_err("past the cap"), ApplyError::TooLarge);
    assert!(requested < 8 * MIB, "{requested} bytes requested before the refusal");
}

/// A string appended to at each of 128 sites: each new string is planned as
/// bytes of its own, refused on the sum before the one past it is built.
#[test]
fn a_string_append_past_the_body_cap_is_refused_before_its_bytes_exist() {
    let payload = vec![b'x'; 1 << 20];
    let (outcome, requested) =
        measured(&array(128, r#""s""#), "$[*]", &ApplyOp::StrAppend(&payload));
    assert_eq!(outcome.expect_err("past the cap"), ApplyError::TooLarge);
    assert!(requested < 17 * MIB, "{requested} bytes requested before the refusal");
}

/// The control: the same value at one site is admitted, its plan one copy of
/// it at most beside the output.
#[test]
fn a_replace_within_the_body_cap_is_admitted() {
    let value = fragment(&format!("\"{}\"", "x".repeat(1 << 20)));
    let op = ApplyOp::SetReplace { fragment: &value };
    let (outcome, requested) = measured(&array(128, "0"), "$[0]", &op);
    assert_eq!(outcome.expect("within the cap").results, vec![MatchResult::Set]);
    assert!(requested < 8 * MIB, "{requested} bytes requested");
}

/// A 100,000-element operand at each of 2,000 empty arrays is 200 MB of
/// output, and at each of 65,536 is 6.5 GB: refused on the sum, so what the
/// plan requests is its sites' own places.
#[test]
fn an_append_past_the_body_cap_is_refused_before_its_bytes_exist() {
    let zeros = fragment("0");
    let elements = array_operand(&vec![zeros.as_slice(); 100_000]).expect("operand");
    let op = ApplyOp::ArrAppend { elements: &elements };
    for (sites, requested_max) in [(2_000, 8 * MIB), (65_536, 32 * MIB)] {
        let (outcome, requested) = measured(&array(sites, "[]"), "$[*]", &op);
        assert_eq!(outcome.expect_err("past the cap"), ApplyError::TooLarge);
        assert!(requested < requested_max, "{requested} bytes requested before the refusal");
    }
}

/// `{"x":1}` merged at each of the sixteen `a`s of a chain above a 12 MiB
/// string: the outermost site's merge is the output, and the fifteen inside
/// it build nothing.
#[test]
fn a_merge_builds_no_site_inside_an_earlier_edit() {
    let patch = fragment(r#"{"x":1}"#);
    let (outcome, requested) = measured(&chain(16), "$..a", &ApplyOp::Merge { patch: &patch });
    let outcome = outcome.expect("one kept merge fits the cap");
    assert_eq!(outcome.results, vec![MatchResult::Set; 16]);
    assert!(requested < 3 * 12 * MIB, "{requested} bytes requested");
}

/// The bytes a command requests for `apply` to merge `patch` at each of
/// `sites` empty objects.
fn merged_at_empty_objects(sites: usize, patch: &str) -> (ApplyOutcome, u64) {
    let patch = fragment(patch);
    let op = ApplyOp::Merge { patch: &patch };
    let (outcome, requested) = measured(&array(sites, "{}"), "$[*]", &op);
    (outcome.expect("the merge fits the cap"), requested)
}

/// A site's merge is held at its own length, so a plan's sum to at most the
/// output: 4,000 of 4,010 bytes, whose sites reserve twice that, and 65,536
/// of 7 bytes under a patch whose one long key deletes nothing.
#[test]
fn a_merge_is_held_at_its_own_length() {
    let (long, text) = ("k".repeat(3960), "v".repeat(4000));
    let (outcome, requested) =
        merged_at_empty_objects(4_000, &format!(r#"{{"{long}":null,"x":"{text}"}}"#));
    assert_eq!(outcome.applied, 4_000);
    assert!(requested < 36 * MIB, "{requested} bytes requested");

    let long = "k".repeat(1 << 20);
    let (outcome, requested) =
        merged_at_empty_objects(65_536, &format!(r#"{{"{long}":null,"x":1}}"#));
    assert_eq!(outcome.applied, 65_536);
    assert!(requested < 48 * MIB, "{requested} bytes requested");
}

/// Sites each a little longer than the last: the buffer they are written in
/// grows by doubling.
#[test]
fn a_merge_of_ever_longer_sites_reserves_one_buffer() {
    let sites: Vec<String> =
        (0..4_000).map(|len| format!(r#"{{"s":"{}"}}"#, "s".repeat(len))).collect();
    let patch = fragment(r#"{"x":1}"#);
    let op = ApplyOp::Merge { patch: &patch };
    let json = format!("[{}]", sites.join(","));
    let (outcome, requested) = measured(&json, "$[*]", &op);
    assert_eq!(outcome.expect("within the cap").applied, 4_000);
    // Two copies of the 8 MB: each site's own, and the output.
    assert!(requested < 18 * MIB, "{requested} bytes requested");
}

/// 12 MiB merged with 8 MiB is past the cap: refused before a byte past it
/// is written, in a buffer reserved to the cap.
#[test]
fn a_merge_past_the_body_cap_is_refused_before_its_bytes_exist() {
    let json = format!(r#"{{"a":"{}"}}"#, "x".repeat(12 << 20));
    let patch = fragment(&format!(r#"{{"b":"{}"}}"#, "y".repeat(8 << 20)));
    let (outcome, requested) = measured(&json, "$", &ApplyOp::Merge { patch: &patch });
    assert_eq!(outcome.expect_err("past the cap"), ApplyError::TooLarge);
    assert!(requested < 17 * MIB, "{requested} bytes requested before the refusal");
}

/// A merge no longer than its site, which the plan has not the bytes left to
/// hold: 8 MiB of the 16 are planned at the first site and the second merges
/// to 11 MiB. Refused without the copy a site before the last is held in.
#[test]
fn a_merge_within_its_own_length_and_past_the_plans_is_refused_before_its_copy() {
    let (kept, patched) = ("x".repeat(8 << 20), "y".repeat(8 << 20));
    let json = format!(r#"[{{}},{{"x":"{kept}","d":1,"b":"{}"}},{{}}]"#, "b".repeat(3 << 20));
    let patch = fragment(&format!(r#"{{"x":"{patched}","d":null}}"#));
    let (outcome, requested) = measured(&json, "$[*]", &ApplyOp::Merge { patch: &patch });
    assert_eq!(outcome.expect_err("past the cap"), ApplyError::TooLarge);
    assert!(requested < 32 * MIB, "{requested} bytes requested before the refusal");
}

/// A chain of `depth` `a`s above a string of 12 MiB.
fn chain(depth: usize) -> String {
    let string = format!("\"{}\"", "x".repeat(12 << 20));
    format!("{}{string}{}", r#"{"a":"#.repeat(depth), "}".repeat(depth))
}

/// `{}` changes no object, so no site is inside an edit and each is merged:
/// 196,608 blocks a site spend the meter at the twenty-second. One buffer
/// serves them all.
#[test]
fn a_merge_that_changes_nothing_is_charged_at_every_site() {
    let patch = fragment("{}");
    let (outcome, requested) = measured(&chain(128), "$..a", &ApplyOp::Merge { patch: &patch });
    let spent = ApplyError::Eval(EvalError::TooManyEntries);
    assert_eq!(outcome.map(|outcome| outcome.applied), Err(spent), "past the ceiling");
    assert!(requested < 2 * 12 * MIB, "{requested} bytes requested before the refusal");
    let (outcome, _) = measured(&chain(16), "$..a", &ApplyOp::Merge { patch: &patch });
    // The innermost site is the string, which `{}` replaces.
    let mut results = vec![MatchResult::Skipped; 16];
    results[15] = MatchResult::Set;
    assert_eq!(outcome.expect("sixteen sites are within the ceiling").results, results);
}
