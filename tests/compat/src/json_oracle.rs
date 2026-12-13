//! M3-S21 RedisJSON differential corpus and deviation policy.
//!
//! Raw RESP bytes govern. JSON semantic equality is reported only as a
//! diagnostic; it never makes a byte mismatch pass. Every accepted mismatch
//! names one stable case + protocol and carries the justification rendered
//! into `docs/compat-matrix.md`.

use crate::resp::frame_len;

pub const REDIS_STACK_IMAGE: &str = "redis/redis-stack-server:7.4.0-v8";
pub const REDIS_STACK_DIGEST: &str =
    "sha256:798ab84d9f266936b034ab11c4d04a2b8e4b441884c5aa7d17ac951eefdf742a";
pub const REDISJSON_MODULE_VERSION: &str = "20809";

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum Protocol {
    Resp2,
    Resp3,
}

impl Protocol {
    pub const ALL: [Protocol; 2] = [Protocol::Resp2, Protocol::Resp3];

    pub fn name(self) -> &'static str {
        match self {
            Protocol::Resp2 => "RESP2",
            Protocol::Resp3 => "RESP3",
        }
    }
}

pub struct JsonCase {
    pub id: &'static str,
    /// The command as written. An argument too large for the source holds
    /// a short description here, and `generated` names it.
    pub argv: &'static [&'static str],
    /// This reply may contain JSON text in RESP bulk payloads. Used only for
    /// the independent semantic diagnostic on a byte mismatch.
    pub json_reply: bool,
    pub source: &'static str,
    pub generated: Option<GeneratedArg>,
}

/// One argument built when the case runs, for a value too large to write in
/// the source (a document of millions of bytes): `argv[index]` is replaced
/// by `text()`, on the oracle and on InfinityDB alike.
#[derive(Copy, Clone)]
pub struct GeneratedArg {
    pub index: usize,
    pub text: fn() -> String,
}

impl JsonCase {
    /// The arguments the case sends: `argv` with its generated argument, if
    /// any, in place.
    pub fn args(&self) -> Vec<String> {
        let mut args: Vec<String> = self.argv.iter().map(|arg| (*arg).to_string()).collect();
        if let Some(generated) = self.generated {
            assert!(generated.index < args.len(), "{}: generated argument past argv", self.id);
            args[generated.index] = (generated.text)();
        }
        args
    }
}

const fn c(
    id: &'static str,
    argv: &'static [&'static str],
    json_reply: bool,
    source: &'static str,
) -> JsonCase {
    JsonCase { id, argv, json_reply, source, generated: None }
}

/// 127 nested arrays around `0`: the deepest value both parsers accept.
const ARRAYS_127: &str = concat!(
    "[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[",
    "[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[0]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]",
    "]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]",
);

/// 128 nested arrays around `0`: InfinityDB's bound, one past RedisJSON's.
const ARRAYS_128: &str = concat!(
    "[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[",
    "[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[0]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]",
    "]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]",
);

/// 127 nested objects `{"a":…}` around `0`: a merge patch both parsers accept.
const OBJECTS_127: &str = concat!(
    r#"{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a""#,
    r#":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a"#,
    r#"":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{""#,
    r#"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"#,
    r#""a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":"#,
    r#"{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a""#,
    r#":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a"#,
    r#"":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":{"a":0}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}"#,
    "}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}}",
    "}}}}}}}",
);

/// Ordered, stateful script re-derived from the local S11-S15 command
/// matrices. The final `fuzz-*` cases are minimized parser/delta edge shapes,
/// not copied upstream tests.
pub static JSON_CASES: &[JsonCase] = &[
    c("s15-debug-missing", &["JSON.DEBUG", "MEMORY", "nope"], false, "S15"),
    c(
        "s15-set-root",
        &[
            "JSON.SET",
            "k",
            "$",
            r#"{"a":[1,2],"s":"x","n":5,"b":true,"o":{"k":1},"e":[],"f":1.5,"nl":null}"#,
        ],
        false,
        "S11",
    ),
    c("s11-generic-type-json", &["TYPE", "k"], false, "S11"),
    c("s15-set-modern-xx", &["JSON.SET", "k", "$.a", "[1,2]", "XX"], false, "S11"),
    c("s15-set-modern-miss", &["JSON.SET", "k", "$.zz", "1", "XX"], false, "S11"),
    c("s15-get-modern", &["JSON.GET", "k", "$.a"], true, "S11"),
    c("s15-get-legacy", &["JSON.GET", "k", ".a"], true, "S11"),
    c("s15-get-missing", &["JSON.GET", "nope"], true, "S11"),
    c("s15-mget", &["JSON.MGET", "k", "nope", "$.s"], true, "S11"),
    c("s15-type-modern", &["JSON.TYPE", "k", "$.n"], false, "S11"),
    c("s15-type-legacy-miss", &["JSON.TYPE", "k", ".missing"], false, "S11"),
    c("s15-numincr-modern", &["JSON.NUMINCRBY", "k", "$.n", "1"], true, "S12"),
    c("s15-nummult-modern", &["JSON.NUMMULTBY", "k", "$.n", "2"], true, "S12"),
    c("s15-numincr-legacy", &["JSON.NUMINCRBY", "k", ".n", "0"], true, "S12"),
    c("s15-strappend-modern", &["JSON.STRAPPEND", "k", "$.s", r#""y""#], false, "S12"),
    c("s15-strappend-skip", &["JSON.STRAPPEND", "k", "$.*", r#""!""#], false, "S12"),
    c("s15-strlen-modern", &["JSON.STRLEN", "k", "$.s"], false, "S12"),
    c("s15-strlen-skip", &["JSON.STRLEN", "k", "$.n"], false, "S12"),
    c("s15-strlen-legacy", &["JSON.STRLEN", "k", ".s"], false, "S12"),
    c("s15-toggle-modern", &["JSON.TOGGLE", "k", "$.b"], false, "S12"),
    c("s15-toggle-legacy", &["JSON.TOGGLE", "k", ".b"], true, "S12"),
    c("s15-clear", &["JSON.CLEAR", "k", "$.o"], false, "S12"),
    c("s15-arrappend-modern", &["JSON.ARRAPPEND", "k", "$.a", "3"], false, "S13"),
    c("s15-arrappend-skip", &["JSON.ARRAPPEND", "k", "$.*", "9"], false, "S13"),
    c("s15-arrinsert-modern", &["JSON.ARRINSERT", "k", "$.a", "0", "0"], false, "S13"),
    c("s15-arrinsert-legacy", &["JSON.ARRINSERT", "k", ".a", "0", "-1"], false, "S13"),
    c("s15-arrindex-modern", &["JSON.ARRINDEX", "k", "$.a", "2"], false, "S13"),
    c("s15-arrindex-skip", &["JSON.ARRINDEX", "k", "$.s", "2"], false, "S13"),
    c("s15-arrindex-legacy", &["JSON.ARRINDEX", "k", ".a", "2", "0", "0"], false, "S13"),
    c("s15-arrlen-modern", &["JSON.ARRLEN", "k", "$.a"], false, "S13"),
    c("s15-arrlen-skip", &["JSON.ARRLEN", "k", "$.n"], false, "S13"),
    c("s15-arrlen-legacy", &["JSON.ARRLEN", "k", ".a"], false, "S13"),
    c("s15-arrpop-modern", &["JSON.ARRPOP", "k", "$.a"], true, "S13"),
    c("s15-arrpop-skip", &["JSON.ARRPOP", "k", "$.n"], false, "S13"),
    c("s15-arrpop-legacy", &["JSON.ARRPOP", "k", ".a", "0"], true, "S13"),
    c("s15-arrtrim-modern", &["JSON.ARRTRIM", "k", "$.a", "0", "1"], false, "S13"),
    c("s15-arrtrim-legacy", &["JSON.ARRTRIM", "k", ".a", "0", "0"], false, "S13"),
    c("s15-objkeys-modern", &["JSON.OBJKEYS", "k", "$.o"], false, "S14"),
    c("s15-objkeys-root", &["JSON.OBJKEYS", "k"], false, "S14"),
    c("s15-objlen-modern", &["JSON.OBJLEN", "k", "$.o"], false, "S14"),
    c("s15-objlen-legacy", &["JSON.OBJLEN", "k", ".o"], false, "S14"),
    c("s15-merge", &["JSON.MERGE", "k", "$.o", r#"{"z":1}"#], false, "S14"),
    c("s15-objlen-after-merge", &["JSON.OBJLEN", "k", ".o"], false, "S14"),
    c(
        "edge-merge-null-set",
        &["JSON.SET", "merge:null", "$", r#"{"a":[1,2],"o":{"x":1}}"#],
        false,
        "S14",
    ),
    c("edge-merge-null-member", &["JSON.MERGE", "merge:null", "$.o.x", "null"], false, "S14"),
    c("edge-merge-null-array", &["JSON.MERGE", "merge:null", "$.a[0]", "null"], false, "S14"),
    c("edge-merge-null-get", &["JSON.GET", "merge:null"], true, "S14"),
    c("edge-merge-null-root", &["JSON.MERGE", "merge:null", "$", "null"], false, "S14"),
    c("edge-merge-null-root-get", &["JSON.GET", "merge:null"], true, "S14"),
    c(
        "edge-merge-overlap-set",
        &["JSON.SET", "merge:overlap", "$", r#"{"o":{"b":{"k":1}}}"#],
        false,
        "S14",
    ),
    c(
        "edge-merge-overlap",
        &["JSON.MERGE", "merge:overlap", "$..*", r#"{"b":{"k":1}}"#],
        false,
        "S14",
    ),
    c("edge-merge-overlap-get", &["JSON.GET", "merge:overlap"], true, "S14"),
    c("edge-trim-overlap-set", &["JSON.SET", "trim:overlap", "$", "[[null,[null]]]"], false, "S13"),
    c("edge-trim-overlap", &["JSON.ARRTRIM", "trim:overlap", "$..*", "1", "1"], false, "S13"),
    c("edge-trim-overlap-get", &["JSON.GET", "trim:overlap"], true, "S13"),
    c("s15-del-path", &["JSON.DEL", "k", "$.nl"], false, "S11"),
    c("s15-forget-path", &["JSON.FORGET", "k", "$.f"], false, "S11"),
    c("s15-del-root", &["JSON.DEL", "k"], false, "S11"),
    c("s15-get-after-del", &["JSON.GET", "k"], true, "S11"),
    c("edge-set-pretty", &["JSON.SET", "pretty", "$", r#"{"a":[1,2],"b":"x"}"#], false, "S11"),
    c(
        "edge-get-pretty",
        &["JSON.GET", "pretty", "INDENT", "  ", "NEWLINE", "\n", "SPACE", " ", "."],
        true,
        "S11",
    ),
    c("edge-set-atomic", &["JSON.SET", "atomic", "$", r#"{"a":[1,2,3],"b":[1]}"#], false, "S13"),
    c("edge-arrinsert-abort", &["JSON.ARRINSERT", "atomic", "$.*", "3", "0"], false, "S13"),
    c("edge-get-after-abort", &["JSON.GET", "atomic"], true, "S13"),
    c(
        "edge-set-overlap",
        &["JSON.SET", "overlap", "$", r#"{"a":{"a":1},"x":{"a":2}}"#],
        false,
        "S12",
    ),
    c("edge-del-overlap", &["JSON.DEL", "overlap", "$..a"], false, "S12"),
    c("edge-get-overlap", &["JSON.GET", "overlap"], true, "S12"),
    c("edge-set-string", &["SET", "plain", "v"], false, "S11"),
    c("edge-wrongtype-get", &["JSON.GET", "plain"], false, "S11"),
    c("edge-wrongtype-arrlen", &["JSON.ARRLEN", "plain"], false, "S13"),
    c("edge-debug-memory", &["JSON.DEBUG", "MEMORY", "pretty"], false, "S15"),
    c("fuzz-dup-set", &["JSON.SET", "fuzz:dup", "$", r#"{"k":1,"k":2}"#], false, "fuzz-min"),
    c("fuzz-dup-get", &["JSON.GET", "fuzz:dup"], true, "fuzz-min"),
    c("fuzz-escape-set", &["JSON.SET", "fuzz:escape", "$", r#""2 1\u0061""#], false, "fuzz-min"),
    c("fuzz-escape-get", &["JSON.GET", "fuzz:escape"], true, "fuzz-min"),
    c("fuzz-empty-array-set", &["JSON.SET", "fuzz:empty", "$", r#"["",""]"#], false, "fuzz-min"),
    c("fuzz-empty-array-get", &["JSON.GET", "fuzz:empty"], true, "fuzz-min"),
    c(
        "fuzz-nested-set",
        &["JSON.SET", "fuzz:nested", "$", r#"{"N":{"-":{"N":{}}}}"#],
        false,
        "fuzz-min",
    ),
    c("fuzz-nested-get", &["JSON.GET", "fuzz:nested"], true, "fuzz-min"),
    c("fuzz-exp-set", &["JSON.SET", "fuzz:exp", "$", "[3e72,3e73]"], false, "fuzz-min"),
    c("fuzz-exp-get", &["JSON.GET", "fuzz:exp"], true, "fuzz-min"),
    c("edge-negative-zero-set", &["JSON.SET", "edge:-0", "$", "-0"], false, "S05"),
    c("edge-negative-zero-get", &["JSON.GET", "edge:-0"], true, "S05"),
    c("edge-invalid-json", &["JSON.SET", "edge:bad", "$", "{bad"], false, "S05"),
    // Composed depth 129 from operands of at most 127 levels, under two
    // enclosing containers (ADR-0042 A1): RedisJSON stores each result.
    c("depth-set-fixture", &["JSON.SET", "deep", "$", r#"{"r":[0],"a":[],"g":[0]}"#], false, "A1"),
    c("depth-set-129", &["JSON.SET", "deep", "$.r[0]", ARRAYS_127], false, "A1"),
    c("depth-arrappend-129", &["JSON.ARRAPPEND", "deep", "$.a", ARRAYS_127], false, "A1"),
    c("depth-arrinsert-129", &["JSON.ARRINSERT", "deep", "$.a", "0", ARRAYS_127], false, "A1"),
    c("depth-merge-129", &["JSON.MERGE", "deep", "$.g[0]", OBJECTS_127], false, "A1"),
    // The parsed-value bound: a 128-level value and a 128-level element.
    c("depth-set-128-value", &["JSON.SET", "deep128", "$", ARRAYS_128], false, "A1"),
    c("depth-arrappend-128-element", &["JSON.ARRAPPEND", "deep", "$.a", ARRAYS_128], false, "A1"),
    // One account for the whole reply (ADR-0173 D1): one 16,000,000-byte
    // string document, read 8 times (128,000,140 B, under the 128 MiB
    // default) and 9 times (144,000,157 B, over it).
    JsonCase {
        generated: Some(GeneratedArg { index: 3, text: big_string_document }),
        ..c("mget-big-document", &["JSON.SET", "big", "$", BIG_DOCUMENT], false, "ADR-0173")
    },
    c(
        "mget-at-reply-budget",
        &["JSON.MGET", "big", "big", "big", "big", "big", "big", "big", "big", "$"],
        true,
        "ADR-0173",
    ),
    c(
        "mget-over-reply-budget",
        &["JSON.MGET", "big", "big", "big", "big", "big", "big", "big", "big", "big", "$"],
        false,
        "ADR-0173",
    ),
    // One entry meter a command (ADR-0217 D6): a negative index passes the
    // array's elements twice and the reply's text is one block, so 2,097,151
    // elements charge 4,194,303 of a command's 4,194,304, and one more
    // element is refused.
    JsonCase {
        generated: Some(GeneratedArg { index: 3, text: array_at_the_meter }),
        ..c("meter-set-at", &["JSON.SET", "meter", "$", METER_ARRAY], false, "ADR-0217")
    },
    c("meter-get-at", &["JSON.GET", "meter", "$[-1]"], true, "ADR-0217"),
    JsonCase {
        generated: Some(GeneratedArg { index: 3, text: array_over_the_meter }),
        ..c("meter-set-over", &["JSON.SET", "meter", "$", METER_ARRAY], false, "ADR-0217")
    },
    c(METER_REFUSED_CASE, &["JSON.GET", "meter", "$[-1]"], true, "ADR-0217"),
    // JSONPath filters, judged by the predicate VM (ADR-0246): where its
    // verdict is RedisJSON's, and each place the allowlist says they differ.
    c("filter-set", &["JSON.SET", "f", "$", FILTER_DOCUMENT], false, "ADR-0246"),
    c("filter-get-gt", &["JSON.GET", "f", "$.items[?(@.price > 10)].n"], true, "ADR-0246"),
    c("filter-get-lt-equal", &["JSON.GET", "f", "$.items[?(@.price < 10)].n"], true, "ADR-0246"),
    c("filter-get-mirror", &["JSON.GET", "f", "$.items[?(10 < @.price)].n"], true, "ADR-0246"),
    c(
        "filter-get-or",
        &["JSON.GET", "f", "$.items[?(@.n == 'c' || @.price < 6)].price"],
        true,
        "ADR-0246",
    ),
    c(
        "filter-get-and-ne",
        &["JSON.GET", "f", "$.items[?(@.price >= 10 && @.n != 'b')].n"],
        true,
        "ADR-0246",
    ),
    c(
        "filter-get-grouped",
        &["JSON.GET", "f", "$.items[?(@.price == 12 && (@.n == 'b' || @.n == 'q'))].n"],
        true,
        "ADR-0246",
    ),
    c("filter-get-exists", &["JSON.GET", "f", "$.items[?(@.price)].n"], true, "ADR-0246"),
    c("filter-get-float", &["JSON.GET", "f", "$.items[?(@.price == 10.0)].n"], true, "ADR-0246"),
    c("filter-get-dquote", &["JSON.GET", "f", r#"$.items[?(@.n == "c")].price"#], true, "ADR-0246"),
    // The guide's other values under a filter: an object's members, booleans
    // in order (`false < true`), a bare `@` over scalars, an explicit `null`
    // and a container each under a comparison with a number.
    c("filter-values-set", &["JSON.SET", "fv", "$", FILTER_VALUES], false, "ADR-0246"),
    c("filter-get-members", &["JSON.GET", "fv", "$.o[?(@.tag)]"], true, "ADR-0246"),
    c("filter-get-bool-order", &["JSON.GET", "fv", "$.flags[?(@ < true)]"], true, "ADR-0246"),
    c("filter-get-bare", &["JSON.GET", "fv", "$.nums[?(@ > 1)]"], true, "ADR-0246"),
    c("filter-get-null-value", &["JSON.GET", "fv", "$.items[?(@.p < 10)]"], true, "ADR-0246"),
    c("filter-get-container", &["JSON.GET", "fv", "$.items[?(@.p == 5)]"], true, "ADR-0246"),
    c("filter-get-string-lt", &["JSON.GET", "f", "$.items[?(@.n > 'a')].n"], true, "ADR-0246"),
    c("filter-get-index", &["JSON.GET", "f", "$.items[?(@.t[0] == 'z')].n"], true, "ADR-0246"),
    c("filter-get-descend", &["JSON.GET", "f", "$..[?(@.n == 'b')].price"], true, "ADR-0246"),
    c("filter-get-legacy", &["JSON.GET", "f", ".items[?(@.price>6)].n"], true, "ADR-0246"),
    c("filter-get-multi", &["JSON.GET", "f", "$.items[?(@.t[*] == 'x')].n"], true, "ADR-0246"),
    c("filter-get-ne-multi", &["JSON.GET", "f", "$.items[?(@.t[*] != 'x')].n"], true, "ADR-0246"),
    c("filter-get-ne-missing", &["JSON.GET", "f", "$.items[?(@.no != 1)].n"], true, "ADR-0246"),
    c("filter-get-ne-type", &["JSON.GET", "f", "$.items[?(@.n != 1)].n"], true, "ADR-0246"),
    c("filter-get-object-star", &["JSON.GET", "f", "$.items[?(@.* == 5)].n"], true, "ADR-0246"),
    c("filter-get-not", &["JSON.GET", "f", "$.items[?(!(@.price > 6))].n"], true, "ADR-0246"),
    c("filter-get-exponent", &["JSON.GET", "f", "$.items[?(@.price == 1e1)].n"], true, "ADR-0246"),
    c("filter-get-null", &["JSON.GET", "f", "$.items[?(@.price == null)].n"], true, "ADR-0246"),
    c("filter-get-descend-path", &["JSON.GET", "f", "$.items[?(@..n)].n"], true, "ADR-0246"),
    c(
        "filter-get-path-path",
        &["JSON.GET", "f", "$.items[?(@.price == @.price)].n"],
        true,
        "ADR-0246",
    ),
    c("filter-get-literals", &["JSON.GET", "f", "$.items[?(1 == 1)].n"], true, "ADR-0246"),
    c("filter-get-regex", &["JSON.GET", "f", "$.items[?(@.n =~ 'a')].n"], true, "ADR-0246"),
    c(
        "filter-get-past-i64",
        &["JSON.GET", "f", "$.items[?(@.price < 9223372036854775808)].n"],
        true,
        "ADR-0246",
    ),
    c("filter-mget", &["JSON.MGET", "f", "nope", "$.items[?(@.price > 1)].n"], true, "ADR-0246"),
    c("filter-type", &["JSON.TYPE", "f", "$.items[?(@.price > 11)]"], false, "ADR-0246"),
    c(
        "filter-numincrby",
        &["JSON.NUMINCRBY", "f", "$.items[?(@.price > 9)].price", "1"],
        true,
        "ADR-0246",
    ),
    c(
        "filter-set-edit",
        &["JSON.SET", "f", "$.items[?(@.price > 12)].n", r#""B""#],
        false,
        "ADR-0246",
    ),
    c(
        "filter-merge-match",
        &["JSON.MERGE", "f", "$.items[?(@.price < 9)]", r#"{"x":1}"#],
        false,
        "ADR-0246",
    ),
    c("filter-del", &["JSON.DEL", "f", "$.items[?(@.n == 'c')]"], false, "ADR-0246"),
    c("filter-get-written", &["JSON.GET", "f"], true, "ADR-0246"),
    c("filter-create-setup", &["JSON.SET", "fc", "$", FILTER_DOCUMENT], false, "ADR-0246"),
    c(
        "filter-set-create",
        &["JSON.SET", "fc", "$.items[?(@.price > 9)].tag", "1"],
        false,
        "ADR-0246",
    ),
    c(
        "filter-merge-create",
        &["JSON.MERGE", "fc", "$.items[?(@.price < 9)].m", r#"{"x":1}"#],
        false,
        "ADR-0246",
    ),
    c("filter-last-setup", &["JSON.SET", "fl", "$", "[1]"], false, "ADR-0246"),
    c("filter-set-last-segment", &["JSON.SET", "fl", "$[?(@>9)]", "1"], false, "ADR-0246"),
    JsonCase {
        generated: Some(GeneratedArg { index: 3, text: tags_past_the_fuel_cap }),
        ..c("filter-fuel-setup", &["JSON.SET", "fuel", "$", FUEL_DOCUMENT], false, "ADR-0246")
    },
    c(FILTER_FUEL_CASE, &["JSON.GET", "fuel", "$[?(@.t[*] == 1)]"], true, "ADR-0246"),
];

/// The document the filter cases read and write.
const FILTER_DOCUMENT: &str = concat!(
    r#"{"items":[{"price":5,"n":"a","t":["x","y"]},"#,
    r#"{"price":12,"n":"b","t":["z"]},{"price":10,"n":"c","t":[]}]}"#,
);

/// The document the value cases read: members, booleans, scalars, and a
/// `null`, a number, an array and an object under one name.
const FILTER_VALUES: &str = concat!(
    r#"{"o":{"a":{"tag":1},"b":{"x":2}},"flags":[false,true],"nums":[1,2,3],"#,
    r#""items":[{"p":null},{"p":5},{"p":[5]},{"p":{"q":5}}]}"#,
);

/// The placeholder `filter-fuel-setup` writes for its generated document.
const FUEL_DOCUMENT: &str = "<one object whose t holds 5,000 zeros, in an array>";

/// The case whose one test passes the per-test step cap: RedisJSON answers
/// it.
pub const FILTER_FUEL_CASE: &str = "filter-fuel-get";

/// `[{"t":[0, …]}]` of 5,000 zeros: `@.t[*] == 1` visits every one, past
/// the 4,092 steps one test may run.
fn tags_past_the_fuel_cap() -> String {
    format!(r#"[{{"t":{}}}]"#, zeros(5_000))
}

/// The placeholder `mget-big-document` writes for its generated document.
const BIG_DOCUMENT: &str = "<a JSON string of 16,000,000 x>";

/// A JSON string of 16,000,000 `x`: 16,000,002 bytes of JSON text, under the
/// 16 MiB document cap; its `$` element is a 16,000,004-byte bulk.
fn big_string_document() -> String {
    format!("\"{}\"", "x".repeat(16_000_000))
}

/// The placeholder `meter-set-at` and `meter-set-over` write for their
/// generated documents.
const METER_ARRAY: &str = "<a JSON array of 2,097,151 zeros, or of one more>";

/// The case whose path passes more entries than a command may: RedisJSON
/// answers it.
pub const METER_REFUSED_CASE: &str = "meter-get-over";

/// Elements a command's meter holds twice, with the reply's block.
const METER_ELEMENTS: usize = (1 << 21) - 1;

fn array_at_the_meter() -> String {
    zeros(METER_ELEMENTS)
}

fn array_over_the_meter() -> String {
    zeros(METER_ELEMENTS + 1)
}

fn zeros(count: usize) -> String {
    format!("[{}]", vec!["0"; count].join(","))
}

pub struct Deviation {
    pub case_id: &'static str,
    pub protocol: Protocol,
    /// Command that owns the semantic difference. This may differ from the
    /// observation command when a follow-up read exposes an earlier write's
    /// state divergence.
    pub command: &'static str,
    pub justification: &'static str,
}

const fn d(
    case_id: &'static str,
    protocol: Protocol,
    command: &'static str,
    justification: &'static str,
) -> Deviation {
    Deviation { case_id, protocol, command, justification }
}

/// `JSON.GET`'s row of the family's entry limit, whose text the rendered
/// matrix holds to the reply.
const METER_REFUSED: &str = "a path that passes more than 4,194,304 document entries: \
     InfinityDB answers `ERR path examined too many entries`; RedisJSON answers any path, \
     however long it runs — a permanent limit (ADR-0217 D13)";

/// A filter's verdict is the predicate VM's (ADR-0246 D3), which reads a path
/// of several values existentially.
const FILTER_ANY_VALUE: &str = "a filter whose `@` path selects several values: InfinityDB \
     holds a comparison when any of them compares true (the predicate VM's verdict, one with \
     INF.QL's); RedisJSON compares such a path as false — a permanent product boundary \
     (ADR-0246 D3, ADR-0079 D4)";

const FILTER_NOT_EQUAL: &str = "`!=` in a filter: InfinityDB holds it when a selected value of \
     the literal's type differs, so a missing path or a value of another type is false; \
     RedisJSON holds the negation of `==`, true on a missing path or another type — a \
     permanent product boundary, the predicate VM's verdict (ADR-0246 D3, ADR-0079 D4)";

const FILTER_OBJECT_STAR: &str = "`@.*` in a filter over an object: InfinityDB selects its \
     member values, as `*` does anywhere in a path; RedisJSON's filter wildcard selects nothing \
     on an object — a permanent product boundary (ADR-0246 D2)";

const FILTER_PERMISSIVE: &str = "a filter RedisJSON's grammar refuses at its parse (`!`, a \
     number with an exponent): InfinityDB judges it — a permissive difference, a permanent \
     product boundary (ADR-0246 D2)";

const FILTER_OPERAND: &str = "a filter operand outside the predicate VM (`null`, path against \
     path, literal against literal, `=~`): InfinityDB answers `ERR unsupported filter operand \
     at offset n` before any read; RedisJSON judges it — a permanent product boundary \
     (ADR-0246 D2, ADR-0079 D8)";

const FILTER_PATH_SHAPE: &str = "an `@` path with `..`, a slice or a union: InfinityDB answers \
     `ERR filter path takes only names, indexes and * at offset n`; RedisJSON walks it — a \
     permanent product boundary (ADR-0246 D2)";

const FILTER_PAST_I64: &str = "an integer literal past i64 in a filter: InfinityDB answers \
     `ERR invalid number in path`; RedisJSON reads it as a float — a permanent product \
     boundary (ADR-0246 D2)";

const FILTER_CREATE: &str = "a write that creates a member through a filter: InfinityDB \
     creates it in each matched element and logs the document's full image; RedisJSON answers \
     `Err wrong static path` — a permanent product boundary (ADR-0246 D1, ADR-0239 D6)";

const FILTER_LAST_SEGMENT: &str = "a write whose path ends in a filter and matches nothing: \
     InfinityDB answers the missing-path error, as for any path with no parent to create in; \
     RedisJSON answers `Err wrong static path` — a permanent product boundary (ADR-0246 D1)";

const FILTER_FUEL: &str = "a filter test past 4,092 steps (`@.t[*] == 1` over 5,000 values): \
     InfinityDB answers `ERR predicate fuel exhausted` and changes nothing; RedisJSON bounds no \
     test — until 2027-05-31, owner the successor of the predicate fuel rule (ADR-0079 D6, \
     ADR-0246 D5)";

/// The only accepted RedisJSON byte deviations. Entries are populated from
/// observed, understood differences; the runtime test rejects stale entries.
pub static DEVIATIONS: &[Deviation] = &[
    d(
        "mget-over-reply-budget",
        Protocol::Resp2,
        "JSON.MGET",
        "the whole reply shares one doc-max-reply-bytes budget (128 MiB by default): InfinityDB \
         answers ERR reply too large and serves no element; RedisJSON has no reply budget and \
         answers the array",
    ),
    d(
        "mget-over-reply-budget",
        Protocol::Resp3,
        "JSON.MGET",
        "the whole reply shares one doc-max-reply-bytes budget (128 MiB by default): InfinityDB \
         answers ERR reply too large and serves no element; RedisJSON has no reply budget and \
         answers the array",
    ),
    d(METER_REFUSED_CASE, Protocol::Resp2, "JSON.GET", METER_REFUSED),
    d(METER_REFUSED_CASE, Protocol::Resp3, "JSON.GET", METER_REFUSED),
    d(
        "s15-debug-missing",
        Protocol::Resp2,
        "JSON.DEBUG",
        "missing document: InfinityDB returns null; RedisJSON returns integer 0",
    ),
    d(
        "edge-get-after-abort",
        Protocol::Resp2,
        "JSON.ARRINSERT",
        "InfinityDB validates the full match set before commit; RedisJSON mutates an earlier match \
             before a later index error",
    ),
    d(
        "edge-del-overlap",
        Protocol::Resp2,
        "JSON.DEL",
        "recursive overlap: InfinityDB reports three raw matches; RedisJSON reports two removals; \
             post-state is identical",
    ),
    d(
        "edge-wrongtype-get",
        Protocol::Resp2,
        "JSON.GET",
        "InfinityDB uses the core Redis WRONGTYPE envelope; RedisJSON uses module-specific error \
             text",
    ),
    d(
        "edge-wrongtype-arrlen",
        Protocol::Resp2,
        "JSON.ARRLEN",
        "InfinityDB uses the core Redis WRONGTYPE envelope; RedisJSON uses module-specific error \
             text",
    ),
    d(
        "edge-debug-memory",
        Protocol::Resp2,
        "JSON.DEBUG",
        "InfinityDB reports canonical document attribution; RedisJSON reports module allocator \
             bytes",
    ),
    d(
        "fuzz-exp-get",
        Protocol::Resp2,
        "JSON.GET",
        "large-exponent f64 parsing and canonical text differ from RedisJSON rounding",
    ),
    d(
        "edge-invalid-json",
        Protocol::Resp2,
        "JSON.SET",
        "both reject the malformed input at the first member; parser-specific error text differs",
    ),
    d(
        "edge-merge-overlap-get",
        Protocol::Resp2,
        "JSON.MERGE",
        "InfinityDB computes retaining overlaps from one snapshot and lets a changed ancestor \
             supersede descendants; RedisJSON cascades descendant results",
    ),
    d(
        "edge-trim-overlap",
        Protocol::Resp2,
        "JSON.ARRTRIM",
        "overlapping mixed-type matches reach the same post-state; RedisJSON returns a path error \
             while InfinityDB reports per-match length/null results",
    ),
    d(
        "depth-set-129",
        Protocol::Resp2,
        "JSON.SET",
        "composed depth 129: InfinityDB refuses a write whose result would nest past 128 \
             containers (`ERR document nesting too deep`, nothing changed); RedisJSON stores it, \
             and its JSON.SET then refuses that document's JSON.GET text — a permanent product \
             boundary (ADR-0042 A1)",
    ),
    d(
        "depth-arrappend-129",
        Protocol::Resp2,
        "JSON.ARRAPPEND",
        "composed depth 129: InfinityDB refuses a write whose result would nest past 128 \
             containers (`ERR document nesting too deep`, nothing changed); RedisJSON stores it, \
             and its JSON.SET then refuses that document's JSON.GET text — a permanent product \
             boundary (ADR-0042 A1)",
    ),
    d(
        "depth-arrinsert-129",
        Protocol::Resp2,
        "JSON.ARRINSERT",
        "composed depth 129: InfinityDB refuses a write whose result would nest past 128 \
             containers (`ERR document nesting too deep`, nothing changed); RedisJSON stores it, \
             and its JSON.SET then refuses that document's JSON.GET text — a permanent product \
             boundary (ADR-0042 A1)",
    ),
    d(
        "depth-merge-129",
        Protocol::Resp2,
        "JSON.MERGE",
        "composed depth 129: InfinityDB refuses a write whose result would nest past 128 \
             containers (`ERR document nesting too deep`, nothing changed); RedisJSON stores it, \
             and its JSON.SET then refuses that document's JSON.GET text — a permanent product \
             boundary (ADR-0042 A1)",
    ),
    d(
        "depth-set-128-value",
        Protocol::Resp2,
        "JSON.SET",
        "a 128-level value: InfinityDB accepts it (its bound is 128 containers); RedisJSON \
             refuses a parsed value's 128th container — a permissive difference, a permanent \
             product boundary (ADR-0042 A1)",
    ),
    d(
        "depth-arrappend-128-element",
        Protocol::Resp2,
        "JSON.ARRAPPEND",
        "a 128-level element: both refuse it before the write; InfinityDB answers `ERR \
             document nesting too deep`, RedisJSON its recursion-limit parse error — a permanent \
             product boundary (ADR-0042 A1)",
    ),
    d(
        "s15-debug-missing",
        Protocol::Resp3,
        "JSON.DEBUG",
        "missing document: InfinityDB returns null; RedisJSON returns integer 0",
    ),
    d(
        "edge-get-after-abort",
        Protocol::Resp3,
        "JSON.ARRINSERT",
        "InfinityDB validates the full match set before commit; RedisJSON mutates an earlier match \
             before a later index error",
    ),
    d(
        "edge-del-overlap",
        Protocol::Resp3,
        "JSON.DEL",
        "recursive overlap: InfinityDB reports three raw matches; RedisJSON reports two removals; \
             post-state is identical",
    ),
    d(
        "edge-wrongtype-get",
        Protocol::Resp3,
        "JSON.GET",
        "InfinityDB uses the core Redis WRONGTYPE envelope; RedisJSON uses module-specific error \
             text",
    ),
    d(
        "edge-wrongtype-arrlen",
        Protocol::Resp3,
        "JSON.ARRLEN",
        "InfinityDB uses the core Redis WRONGTYPE envelope; RedisJSON uses module-specific error \
             text",
    ),
    d(
        "edge-debug-memory",
        Protocol::Resp3,
        "JSON.DEBUG",
        "InfinityDB reports canonical document attribution; RedisJSON reports module allocator \
             bytes",
    ),
    d(
        "fuzz-exp-get",
        Protocol::Resp3,
        "JSON.GET",
        "large-exponent f64 parsing and canonical text differ from RedisJSON rounding",
    ),
    d(
        "edge-invalid-json",
        Protocol::Resp3,
        "JSON.SET",
        "both reject the malformed input at the first member; parser-specific error text differs",
    ),
    d(
        "edge-merge-overlap-get",
        Protocol::Resp3,
        "JSON.MERGE",
        "InfinityDB computes retaining overlaps from one snapshot and lets a changed ancestor \
             supersede descendants; RedisJSON cascades descendant results",
    ),
    d(
        "edge-trim-overlap",
        Protocol::Resp3,
        "JSON.ARRTRIM",
        "overlapping mixed-type matches reach the same post-state; RedisJSON returns a path error \
             while InfinityDB reports per-match length/null results",
    ),
    d(
        "depth-set-129",
        Protocol::Resp3,
        "JSON.SET",
        "composed depth 129: InfinityDB refuses a write whose result would nest past 128 \
             containers (`ERR document nesting too deep`, nothing changed); RedisJSON stores it, \
             and its JSON.SET then refuses that document's JSON.GET text — a permanent product \
             boundary (ADR-0042 A1)",
    ),
    d(
        "depth-arrappend-129",
        Protocol::Resp3,
        "JSON.ARRAPPEND",
        "composed depth 129: InfinityDB refuses a write whose result would nest past 128 \
             containers (`ERR document nesting too deep`, nothing changed); RedisJSON stores it, \
             and its JSON.SET then refuses that document's JSON.GET text — a permanent product \
             boundary (ADR-0042 A1)",
    ),
    d(
        "depth-arrinsert-129",
        Protocol::Resp3,
        "JSON.ARRINSERT",
        "composed depth 129: InfinityDB refuses a write whose result would nest past 128 \
             containers (`ERR document nesting too deep`, nothing changed); RedisJSON stores it, \
             and its JSON.SET then refuses that document's JSON.GET text — a permanent product \
             boundary (ADR-0042 A1)",
    ),
    d(
        "depth-merge-129",
        Protocol::Resp3,
        "JSON.MERGE",
        "composed depth 129: InfinityDB refuses a write whose result would nest past 128 \
             containers (`ERR document nesting too deep`, nothing changed); RedisJSON stores it, \
             and its JSON.SET then refuses that document's JSON.GET text — a permanent product \
             boundary (ADR-0042 A1)",
    ),
    d(
        "depth-set-128-value",
        Protocol::Resp3,
        "JSON.SET",
        "a 128-level value: InfinityDB accepts it (its bound is 128 containers); RedisJSON \
             refuses a parsed value's 128th container — a permissive difference, a permanent \
             product boundary (ADR-0042 A1)",
    ),
    d(
        "depth-arrappend-128-element",
        Protocol::Resp3,
        "JSON.ARRAPPEND",
        "a 128-level element: both refuse it before the write; InfinityDB answers `ERR \
             document nesting too deep`, RedisJSON its recursion-limit parse error — a permanent \
             product boundary (ADR-0042 A1)",
    ),
    d("filter-get-multi", Protocol::Resp2, "JSON.GET", FILTER_ANY_VALUE),
    d("filter-get-multi", Protocol::Resp3, "JSON.GET", FILTER_ANY_VALUE),
    d("filter-get-ne-multi", Protocol::Resp2, "JSON.GET", FILTER_NOT_EQUAL),
    d("filter-get-ne-multi", Protocol::Resp3, "JSON.GET", FILTER_NOT_EQUAL),
    d("filter-get-ne-missing", Protocol::Resp2, "JSON.GET", FILTER_NOT_EQUAL),
    d("filter-get-ne-missing", Protocol::Resp3, "JSON.GET", FILTER_NOT_EQUAL),
    d("filter-get-ne-type", Protocol::Resp2, "JSON.GET", FILTER_NOT_EQUAL),
    d("filter-get-ne-type", Protocol::Resp3, "JSON.GET", FILTER_NOT_EQUAL),
    d("filter-get-object-star", Protocol::Resp2, "JSON.GET", FILTER_OBJECT_STAR),
    d("filter-get-object-star", Protocol::Resp3, "JSON.GET", FILTER_OBJECT_STAR),
    d("filter-get-not", Protocol::Resp2, "JSON.GET", FILTER_PERMISSIVE),
    d("filter-get-not", Protocol::Resp3, "JSON.GET", FILTER_PERMISSIVE),
    d("filter-get-exponent", Protocol::Resp2, "JSON.GET", FILTER_PERMISSIVE),
    d("filter-get-exponent", Protocol::Resp3, "JSON.GET", FILTER_PERMISSIVE),
    d("filter-get-null", Protocol::Resp2, "JSON.GET", FILTER_OPERAND),
    d("filter-get-null", Protocol::Resp3, "JSON.GET", FILTER_OPERAND),
    d("filter-get-descend-path", Protocol::Resp2, "JSON.GET", FILTER_PATH_SHAPE),
    d("filter-get-descend-path", Protocol::Resp3, "JSON.GET", FILTER_PATH_SHAPE),
    d("filter-get-path-path", Protocol::Resp2, "JSON.GET", FILTER_OPERAND),
    d("filter-get-path-path", Protocol::Resp3, "JSON.GET", FILTER_OPERAND),
    d("filter-get-literals", Protocol::Resp2, "JSON.GET", FILTER_OPERAND),
    d("filter-get-literals", Protocol::Resp3, "JSON.GET", FILTER_OPERAND),
    d("filter-get-regex", Protocol::Resp2, "JSON.GET", FILTER_OPERAND),
    d("filter-get-regex", Protocol::Resp3, "JSON.GET", FILTER_OPERAND),
    d("filter-get-past-i64", Protocol::Resp2, "JSON.GET", FILTER_PAST_I64),
    d("filter-get-past-i64", Protocol::Resp3, "JSON.GET", FILTER_PAST_I64),
    d("filter-set-create", Protocol::Resp2, "JSON.SET", FILTER_CREATE),
    d("filter-set-create", Protocol::Resp3, "JSON.SET", FILTER_CREATE),
    d("filter-merge-create", Protocol::Resp2, "JSON.MERGE", FILTER_CREATE),
    d("filter-merge-create", Protocol::Resp3, "JSON.MERGE", FILTER_CREATE),
    d("filter-set-last-segment", Protocol::Resp2, "JSON.SET", FILTER_LAST_SEGMENT),
    d("filter-set-last-segment", Protocol::Resp3, "JSON.SET", FILTER_LAST_SEGMENT),
    d(FILTER_FUEL_CASE, Protocol::Resp2, "JSON.GET", FILTER_FUEL),
    d(FILTER_FUEL_CASE, Protocol::Resp3, "JSON.GET", FILTER_FUEL),
];

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum Comparison {
    Exact,
    Allowed { deviation_index: usize, semantic_equal: bool },
}

pub fn compare(
    case: &JsonCase,
    protocol: Protocol,
    oracle: &[u8],
    candidate: &[u8],
    deviations: &[Deviation],
) -> Result<Comparison, String> {
    if oracle == candidate {
        return Ok(Comparison::Exact);
    }
    let semantic_equal = case.json_reply
        && semantic_json_values(oracle).zip(semantic_json_values(candidate)).is_some_and(
            |(left, right)| {
                left.len() == right.len()
                    && left.iter().zip(&right).all(|(left, right)| json_semantic_eq(left, right))
            },
        );
    if let Some((deviation_index, _)) = deviations
        .iter()
        .enumerate()
        .find(|(_, deviation)| deviation.case_id == case.id && deviation.protocol == protocol)
    {
        return Ok(Comparison::Allowed { deviation_index, semantic_equal });
    }
    Err(format!(
        "{} {} {}: unallowlisted byte mismatch (semantic_equal={semantic_equal})\n  oracle    \
             {:?}\n  candidate {:?}",
        protocol.name(),
        case.id,
        case.argv[0],
        String::from_utf8_lossy(oracle),
        String::from_utf8_lossy(candidate),
    ))
}

fn semantic_json_values(reply: &[u8]) -> Option<Vec<serde_json::Value>> {
    frame_len(reply).ok().flatten().filter(|length| *length == reply.len())?;
    let mut values = Vec::new();
    collect_bulk_json(reply, 0, &mut values).ok()?;
    (!values.is_empty()).then_some(values)
}

fn json_semantic_eq(left: &serde_json::Value, right: &serde_json::Value) -> bool {
    use serde_json::Value;

    match (left, right) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(left), Value::Bool(right)) => left == right,
        (Value::String(left), Value::String(right)) => left == right,
        (Value::Number(left), Value::Number(right)) => {
            let integer = |number: &serde_json::Number| {
                number.as_i64().map(i128::from).or_else(|| number.as_u64().map(i128::from))
            };
            match (integer(left), integer(right)) {
                (Some(left), Some(right)) => left == right,
                _ => left.as_f64().zip(right.as_f64()).is_some_and(|(left, right)| left == right),
            }
        }
        (Value::Array(left), Value::Array(right)) => {
            left.len() == right.len()
                && left.iter().zip(right).all(|(left, right)| json_semantic_eq(left, right))
        }
        (Value::Object(left), Value::Object(right)) => {
            left.len() == right.len()
                && left.iter().all(|(key, left)| {
                    right.get(key).is_some_and(|right| json_semantic_eq(left, right))
                })
        }
        _ => false,
    }
}

fn collect_bulk_json(
    reply: &[u8],
    at: usize,
    values: &mut Vec<serde_json::Value>,
) -> Result<usize, ()> {
    let tag = *reply.get(at).ok_or(())?;
    match tag {
        b'$' | b'=' => {
            let (head_end, len) = header(reply, at)?;
            if len < 0 {
                return Ok(head_end);
            }
            let end = head_end + len as usize;
            let payload = reply.get(head_end..end).ok_or(())?;
            if let Ok(value) = serde_json::from_slice(payload) {
                values.push(value);
            }
            Ok(end + 2)
        }
        b'*' | b'~' | b'>' => aggregate(reply, at, 1, values),
        b'%' | b'|' => aggregate(reply, at, 2, values),
        b'+' | b'-' | b':' | b'#' | b',' | b'(' | b'_' => line_end(reply, at + 1),
        _ => Err(()),
    }
}

fn aggregate(
    reply: &[u8],
    at: usize,
    width: usize,
    values: &mut Vec<serde_json::Value>,
) -> Result<usize, ()> {
    let (mut cursor, count) = header(reply, at)?;
    if count < 0 {
        return Ok(cursor);
    }
    for _ in 0..count as usize * width {
        cursor = collect_bulk_json(reply, cursor, values)?;
    }
    Ok(cursor)
}

fn header(reply: &[u8], at: usize) -> Result<(usize, i64), ()> {
    let end = line_end(reply, at + 1)?;
    let value =
        std::str::from_utf8(&reply[at + 1..end - 2]).map_err(|_| ())?.parse().map_err(|_| ())?;
    Ok((end, value))
}

fn line_end(reply: &[u8], from: usize) -> Result<usize, ()> {
    let offset =
        reply.get(from..).ok_or(())?.windows(2).position(|bytes| bytes == b"\r\n").ok_or(())?;
    Ok(from + offset + 2)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn an_unallowlisted_deviation_fails() {
        let case = c("canary", &["JSON.GET", "k"], true, "canary");
        assert!(compare(&case, Protocol::Resp2, b"$1\r\n1\r\n", b"$3\r\n1.0\r\n", &[]).is_err());
    }

    #[test]
    fn semantic_equality_is_diagnostic_only() {
        let case = c("canary", &["JSON.GET", "k"], true, "canary");
        let deviation = Deviation {
            case_id: "canary",
            protocol: Protocol::Resp2,
            command: "JSON.GET",
            justification: "test-only",
        };
        assert_eq!(
            compare(&case, Protocol::Resp2, b"$1\r\n1\r\n", b"$3\r\n1.0\r\n", &[deviation]),
            Ok(Comparison::Allowed { deviation_index: 0, semantic_equal: true })
        );
    }

    fn three_x() -> String {
        format!("\"{}\"", "x".repeat(3))
    }

    /// A generated argument replaces its placeholder and nothing else; a
    /// case without one sends its argv as written.
    #[test]
    fn a_generated_argument_replaces_its_placeholder() {
        let generated = GeneratedArg { index: 3, text: three_x };
        let case = JsonCase {
            generated: Some(generated),
            ..c("g", &["JSON.SET", "k", "$", "<3 x>"], false, "g")
        };
        assert_eq!(case.args(), ["JSON.SET", "k", "$", "\"xxx\""]);
        let plain = c("p", &["JSON.GET", "k"], true, "p");
        assert_eq!(plain.args(), ["JSON.GET", "k"]);
    }

    #[test]
    fn case_and_allowlist_keys_are_unique_and_total() {
        let mut ids = BTreeSet::new();
        for case in JSON_CASES {
            assert!(ids.insert(case.id), "duplicate JSON case id {}", case.id);
            assert!(!case.argv.is_empty() && !case.source.is_empty());
        }
        let mut entries = BTreeSet::new();
        for deviation in DEVIATIONS {
            assert!(entries.insert((deviation.case_id, deviation.protocol.name())));
            JSON_CASES.iter().find(|case| case.id == deviation.case_id).expect("case");
            assert!(
                JSON_CASES.iter().any(|case| case.argv[0] == deviation.command),
                "uncovered owner command {}",
                deviation.command
            );
            assert!(!deviation.justification.is_empty());
        }
    }
}
