//! The filter production (ADR-0246 D1, D2) at the crate tier: each hostile
//! grammar row's verdict or typed kind at its offset, the printer's round
//! trip, `parent()` against the retired parse-pop-encode route, the
//! persisted `0x08` refusal, and the walk's charge of a test's fuel. The
//! predicate VM judges filters behind the seam; here a test filter stands
//! in, so these rows pin the walk and the grammar, not a verdict. Last, the
//! retired rejection: no line of the path module, `docs/` or `website/src/`
//! keeps its kind or text, or a sentence that filters are refused or not
//! built.

#![allow(
    clippy::disallowed_methods,
    reason = "test target: each call starts its own entry meter, not cell code"
)]

use inf_doc::apply::{ApplyOp, apply, apply_filtered};
use inf_doc::cursor::MatchValue;
use inf_doc::limits::FILTER_NESTING_MAX;
use inf_doc::path::{
    CompiledPath, EntryMeter, EvalLimits, FilterIndex, FilterNode, FilterStop, FilterVerdict,
    FilteredError, NodeFilter, PathAst, PathErrorKind as K, PathProgram, Segment, compile,
    compile_filtered, encode_ast, eval, eval_filtered, parse_ast, print_filtered,
};
use inf_doc::{JsonParser, TapeDoc};
use proptest::prelude::*;

const MAX: usize = 4096;

fn filtered(text: &str) -> CompiledPath {
    compile_filtered(text.as_bytes(), MAX).unwrap_or_else(|e| panic!("{text}: {e:?}"))
}

fn refused(text: &str) -> (usize, K) {
    let error = compile_filtered(text.as_bytes(), MAX).expect_err(text);
    (error.offset, error.kind)
}

/// `levels` of `!(` around one leaf: a tree `levels + 1` deep.
fn nested(levels: usize) -> String {
    format!("$[?({}@.a{})]", "!(".repeat(levels), ")".repeat(levels))
}

#[test]
fn the_grammar_rows_answer_their_verdict_or_kind_at_its_offset() {
    let accepted = [
        "$[?(@.a > 1)]",
        "$.a[?(@.b)]",
        "$[?(@)]",
        "$..[?(@.a == 'x')]",
        "$[?(@.a && @.b || !@.c)]",
        "$[?((@.a || @.b) && @.c)]",
        "$[?(10 < @.p)]",
        "$[?(@['k y'][0][*] != \"v\")]",
        "$[?(@.*.x >= -2.5e3)]",
        "$[?(@.f == true)][?(@.g == false)]",
        "$[ ?( @.a ) ]",
        ".a[?(@.b>1)]",
        "$[?(@.s == '\\ud83d\\ude00')]",
        "$[?(@.n == -0.0)]",
    ];
    for text in accepted {
        assert!(matches!(filtered(text), CompiledPath::Filtered(_)), "{text}");
    }
    assert!(matches!(filtered(&nested(FILTER_NESTING_MAX - 1)), CompiledPath::Filtered(_)));
    let four = "$[?(@)][?(@)][?(@)][?(@)]";
    assert!(matches!(filtered(four), CompiledPath::Filtered(_)));
    let rows: &[(&str, usize, K)] = &[
        ("$[?()]", 4, K::UnexpectedChar),
        ("$[?(@.a", 3, K::Unterminated),
        ("$[?(@)][?(@)][?(@)][?(@)][?(@)]", 25, K::FilterTooMany),
        ("$[?(@.a),1]", 8, K::BadUnionMember),
        ("$[1,?(@.a)]", 4, K::BadUnionMember),
        ("$..?(@.a)", 3, K::UnexpectedChar),
        ("$?(@.a)", 1, K::UnexpectedChar),
        ("$.a?(@.b)", 3, K::UnexpectedChar),
        ("$[?(@.a[?(@.b)])]", 8, K::FilterPathShape),
        ("$[?(@..a)]", 5, K::FilterPathShape),
        ("$[?(@[0:2])]", 7, K::FilterPathShape),
        ("$[?(@[0,1])]", 7, K::FilterPathShape),
        ("$[?(@.a == null)]", 11, K::FilterOperand),
        ("$[?(@.a == $.x)]", 11, K::FilterOperand),
        ("$[?(@.a == @.b)]", 11, K::FilterOperand),
        ("$[?(1 == 1)]", 9, K::FilterOperand),
        ("$[?(@.a =~ 'x')]", 8, K::FilterOperand),
        ("$[?(length(@) > 1)]", 4, K::FilterOperand),
        ("$[?(1)]", 4, K::FilterOperand),
        ("$[?(@.a == 1e309)]", 11, K::BadNumber),
        ("$[?(@.a == 9223372036854775808)]", 11, K::BadNumber),
        ("$[?(@.a == -0)]", 11, K::BadNumber),
        ("$[?(@.a == 01)]", 11, K::BadNumber),
        ("$[?(@.a == 1.)]", 11, K::BadNumber),
        ("$[?(@.s == '\\uD800')]", 12, K::BadEscape),
        ("$[?(!!@.a)]", 5, K::UnexpectedChar),
    ];
    for &(text, offset, kind) in rows {
        assert_eq!(refused(text), (offset, kind), "{text}");
    }
    let deep = nested(FILTER_NESTING_MAX);
    assert_eq!(refused(&deep).1, K::FilterTooDeep, "a tree 33 deep");
    // A tree past the bound with few parentheses: 31 `!(` and an `&&`.
    let wide = format!("$[?({}@.a && @.b{})]", "!(".repeat(31), ")".repeat(31));
    assert_eq!(refused(&wide).1, K::FilterTooDeep, "an `&&` at the 32nd level");
}

#[test]
fn numbers_read_as_the_vm_reads_them() {
    let literal = |text: &str| {
        let CompiledPath::Filtered(path) = filtered(text) else { panic!("{text}") };
        let FilterNode::Compare { literal, .. } = path.filters()[0].nodes()[0].clone() else {
            panic!("{text}: one comparison")
        };
        literal
    };
    use inf_doc::path::FilterLiteral as L;
    assert_eq!(literal("$[?(@.n == -0.0)]"), L::F64(0.0));
    assert!(literal("$[?(@.n == -0.0)]") != L::F64(-1.0));
    assert_eq!(literal("$[?(@.n == 9007199254740993)]"), L::I64(9_007_199_254_740_993));
    assert_eq!(literal("$[?(@.n == -9223372036854775808)]"), L::I64(i64::MIN));
    assert_eq!(literal("$[?(@.n == 1.5e2)]"), L::F64(150.0));
    assert_eq!(literal("$[?(@.n == 'a\\'b')]"), L::Str("a'b".into()));
    let FilterNode::Compare { op, .. } = ({
        let CompiledPath::Filtered(path) = filtered("$[?(10 < @.p)]") else { panic!() };
        path.filters()[0].nodes()[0].clone()
    }) else {
        panic!("a comparison")
    };
    assert_eq!(op, inf_doc::path::FilterCmp::Gt, "`10 < @.p` reads `@.p > 10`");
}

#[test]
fn a_printed_filter_path_reads_back_to_itself() {
    for text in [
        "$[?(@.a > 1)].b",
        "$..[?(@.a == 'x' && !(@.b || @.c[0] <= -1.25))]",
        "$.x[?(@)][?(@['q r'][*] != false)]",
        ".a[?(@.b>1)]",
        "$[?((@.a || @.b) && (@.c || @.d))]",
    ] {
        let CompiledPath::Filtered(path) = filtered(text) else { panic!("{text}") };
        let ast = path.decode();
        let printed = print_filtered(&ast);
        let CompiledPath::Filtered(again) = filtered(&printed) else { panic!("{printed}") };
        assert_eq!(again.decode(), ast, "{text} printed {printed}");
    }
}

#[test]
fn compile_and_parse_ast_take_no_filter() {
    for text in ["$[?(@.a)]", "$..[?(@)]", "$.a[?(@.b > 1)].c"] {
        assert_eq!(compile(text.as_bytes()).expect_err(text).kind, K::FilterNotAllowed);
        assert_eq!(parse_ast(text.as_bytes()).expect_err(text).kind, K::FilterNotAllowed);
    }
    // A filterless text compiles to the same program on both entries.
    let CompiledPath::Plain(program) = filtered("$.a[0]..b") else { panic!("plain") };
    assert_eq!(program, compile(b"$.a[0]..b").expect("plain"));
}

/// ADR-0246 F3: a persisted program never holds the filter op; the canary
/// `inf_canary_filter_op_persisted` admits it, and this row goes red.
#[test]
fn a_persisted_filter_op_is_refused() {
    let one_filter = [1u8, 0, 0x01, 0x08, 0x00];
    let after_child = [1u8, 0, 0x01, 0x02, 0x01, b'a', 0x08, 0x00];
    let descend = [1u8, 0, 0x01, 0x07, 0x08, 0x00];
    for bytes in [&one_filter[..], &after_child[..], &descend[..]] {
        let error = PathProgram::from_bytes(bytes).expect_err("0x08 is not bytecode v1");
        assert_eq!(error.kind, K::BadOpcode, "{bytes:?}");
    }
}

/// The retired route: re-parse the text, pop its last segment, encode.
fn retired_parent(text: &str) -> Option<(PathProgram, Vec<u8>)> {
    let ast = parse_ast(text.as_bytes()).ok()?;
    let Some(Segment::Child(name)) = ast.segments.last() else { return None };
    let prefix = ast.segments[..ast.segments.len() - 1].to_vec();
    let parent = encode_ast(&PathAst { legacy: ast.legacy, segments: prefix }).ok()?;
    Some((parent, name.clone()))
}

fn arb_plain_path() -> impl Strategy<Value = String> {
    let segment = prop_oneof![
        Just(".a".to_string()),
        Just(".b".to_string()),
        Just("['x y']".to_string()),
        Just("[0]".to_string()),
        Just("[-1]".to_string()),
        Just("[*]".to_string()),
        Just("..a".to_string()),
        Just("..[0]".to_string()),
        Just("[1:2]".to_string()),
        Just("['p','q']".to_string()),
    ];
    (any::<bool>(), proptest::collection::vec(segment, 0..6)).prop_map(|(legacy, segs)| {
        let body = segs.concat();
        if legacy { if body.is_empty() { ".".into() } else { body } } else { format!("${body}") }
    })
}

proptest! {
    /// ADR-0246 F3: `parent()` is the retired parse-pop-encode route over every
    /// plain program, `$..a` (no parent) among them.
    #[test]
    fn parent_is_the_retired_route(text in arb_plain_path()) {
        let compiled = filtered(&text);
        let got = compiled.parent().map(|(parent, name)| match parent {
            CompiledPath::Plain(program) => (program, name.to_vec()),
            CompiledPath::Filtered(_) => panic!("a plain path's parent is plain"),
        });
        prop_assert_eq!(got, retired_parent(&text), "{}", text);
    }
}

#[test]
fn a_filter_paths_parent_keeps_its_filters() {
    let CompiledPath::Filtered(path) = filtered("$.a[?(@.b > 1)].n") else { panic!() };
    let whole = CompiledPath::Filtered(path.clone());
    let (parent, name) = whole.parent().expect("a name ends it");
    assert_eq!(name, b"n");
    let CompiledPath::Filtered(parent) = parent else { panic!("the arm is kept") };
    assert_eq!(parent.filters().len(), 1);
    assert_eq!(print_filtered(&parent.decode()), "$.a[?(@.b > 1)]");
    assert!(CompiledPath::Filtered(path).parent().is_some());
    assert!(filtered("$[?(@ > 9)]").parent().is_none(), "a filter ends it: no parent");
    assert!(filtered("$..a").parent().is_none(), "a descend binds its name");
}

/// Selects an `I64` above its threshold; every test reports `fuel` spent,
/// and a candidate equal to `stop_at`'s value stops. Pure, as the seam's
/// implementors are (the debug re-run tests every child twice).
struct Above {
    threshold: i64,
    fuel: u64,
    tests: u64,
    stop_at: Option<(i64, FilterStop)>,
}

impl NodeFilter for Above {
    fn test(
        &mut self,
        k: FilterIndex,
        candidate: MatchValue<'_>,
        _meter: &mut EntryMeter,
    ) -> Result<FilterVerdict, FilterStop> {
        assert_eq!(k.get(), 0, "one filter");
        self.tests += 1;
        if let Some((at, stop)) = self.stop_at
            && matches!(candidate, MatchValue::I64(v) if v == at)
        {
            return Err(stop);
        }
        let selected = matches!(candidate, MatchValue::I64(v) if v > self.threshold);
        Ok(FilterVerdict { selected, fuel_used: self.fuel })
    }
}

fn tape(json: &str) -> Vec<u8> {
    JsonParser::new().parse(json.as_bytes()).expect("valid json")
}

/// I7 at the walk: each child is charged its entry as `*` charges it, then
/// its test's fuel; a meter one short of the whole stops typed, and a
/// test's stop leaves no match set.
#[test]
fn the_walk_charges_each_tests_fuel_to_the_meter() {
    let bytes = tape("[1, 5, 2, 9]");
    let doc = TapeDoc::from_validated_bytes(&bytes);
    let CompiledPath::Filtered(path) = filtered("$[?(@ > 2)]") else { panic!() };
    let star = compile(b"$[*]").expect("plain");
    let limits = EvalLimits::default();
    let mut meter = EntryMeter::new();
    let before = meter.left();
    let all = eval(&star, doc.root(), &limits, &mut meter).expect("walks");
    assert_eq!(all.len(), 4);
    let star_charge = before - meter.left();
    let mut filter = Above { threshold: 2, fuel: 7, tests: 0, stop_at: None };
    let mut meter = EntryMeter::new();
    let got = eval_filtered(&path, doc.root(), &limits, &mut meter, &mut filter).expect("walks");
    let selected: Vec<i64> = got
        .values()
        .iter()
        .map(|v| match v {
            MatchValue::I64(n) => *n,
            _ => panic!("numbers"),
        })
        .collect();
    assert_eq!(selected, [5, 9]);
    let whole = before - meter.left();
    assert_eq!(whole, star_charge + 4 * 7, "each test's fuel, on the meter");
    for left in [whole, whole - 1] {
        let mut filter = Above { threshold: 2, fuel: 7, tests: 0, stop_at: None };
        let mut meter = EntryMeter::with_limit(left);
        let got = eval_filtered(&path, doc.root(), &limits, &mut meter, &mut filter);
        match left == whole {
            true => assert_eq!(got.map(|e| e.len()).ok(), Some(2)),
            false => assert_eq!(
                got.err(),
                Some(FilteredError::Eval(inf_doc::path::EvalError::TooManyEntries))
            ),
        }
    }
    for stop in [FilterStop::Fuel, FilterStop::Entries] {
        let mut filter = Above { threshold: 2, fuel: 7, tests: 0, stop_at: Some((2, stop)) };
        let mut meter = EntryMeter::new();
        let got = eval_filtered(&path, doc.root(), &limits, &mut meter, &mut filter);
        let want = match stop {
            FilterStop::Fuel => FilteredError::Fuel,
            FilterStop::Entries => FilteredError::Eval(inf_doc::path::EvalError::TooManyEntries),
        };
        assert_eq!(got.err(), Some(want));
    }
}

/// A filter path's write plans over its selections, as `apply` over the
/// same selections named plainly does.
#[test]
fn apply_filtered_edits_the_selected_children() {
    let bytes = tape(r#"{"a":[{"b":1},{"b":3},{"b":7}]}"#);
    let doc = TapeDoc::from_validated_bytes(&bytes);
    let CompiledPath::Filtered(path) = filtered("$.a[*][?(@ > 2)]") else { panic!() };
    let op = ApplyOp::Del;
    let doc_limits = inf_doc::limits::DocLimits::new(128, 1 << 20);
    let limits = EvalLimits::default();
    let mut filter = Above { threshold: 2, fuel: 1, tests: 0, stop_at: None };
    let mut meter = EntryMeter::new();
    let outcome =
        apply_filtered(&doc, &path, &op, &limits, doc_limits, &mut meter, &mut filter).expect("ok");
    let twin = compile(b"$.a[1:].b").expect("plain");
    let mut meter = EntryMeter::new();
    let plain = apply(&doc, &twin, &op, &limits, doc_limits, &mut meter).expect("ok");
    assert_eq!(outcome.applied, 2);
    let (got, want) = (outcome.document.expect("edited"), plain.document.expect("edited"));
    assert_eq!(got.as_bytes(), want.as_bytes());
}

/// Every file under `dir`, recursively, in name order.
fn files_under(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
        .map(|entry| entry.expect("a directory entry").path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            files_under(&path, out);
        } else {
            out.push(path);
        }
    }
}

/// ADR-0246 D7 and F4: the M3 rejection leaves the tree in the change that
/// builds filters. Its kind and text are gone from the path module, and no
/// published line, read with the line after it (a sentence may wrap), says
/// that filter expressions are refused, unsupported, planned or still to
/// come.
#[test]
fn the_retired_rejection_is_nowhere_in_the_tree() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    for dir in ["src/path", "../../docs", "../../website/src"] {
        files_under(&root.join(dir), &mut files);
    }
    let code = ["FilterUnsupported", "filter expressions are not supported", "planned for M4.5"];
    let said = [
        "not supported",
        "not in this grammar",
        "refused today",
        "is refused with",
        "not built",
        "come next",
        "comes next",
        "moved to m4",
        "planned",
        "still to be",
        "adr-0024",
    ];
    let mut read = 0;
    let mut found = Vec::new();
    for file in &files {
        let Ok(text) = std::fs::read_to_string(file) else { continue };
        read += 1;
        let lines: Vec<&str> = text.lines().collect();
        for (at, line) in lines.iter().enumerate() {
            let window = format!("{line} {}", lines.get(at + 1).unwrap_or(&"")).to_lowercase();
            let names_rejection = code.iter().any(|needle| line.contains(needle));
            let says_refused = line.to_lowercase().contains("filter expression")
                && said.iter().any(|word| window.contains(word));
            if names_rejection || says_refused {
                found.push(format!("{}:{}: {line}", file.display(), at + 1));
            }
        }
    }
    assert!(read >= 40, "{read} files read under the path module, docs/ and website/src/");
    assert!(found.is_empty(), "the retired rejection is still said:\n{}", found.join("\n"));
}
