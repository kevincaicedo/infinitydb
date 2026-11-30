#![allow(
    clippy::disallowed_methods,
    reason = "test-only: filesystem fixtures outside cell code (ADR-0144 D5)"
)]
//! M1-S13: the published compat matrix is generated, never hand-edited.
//!
//! `generated_matrix_is_current` fails whenever `docs/compat-matrix.md`
//! diverges from the renderer — CI (and therefore the release pipeline)
//! refuses a stale matrix. Regenerate with
//! `INF_REGEN_MATRIX=1 cargo test -p compat --test matrix_artifact`.

use std::path::PathBuf;

use compat::candidate::Candidate;
use compat::json_oracle::JSON_CASES;
use compat::matrix::MATRIX;
use compat::matrixgen::{Status, classify_corpus, entry_limit_refusal, render, rows};
use compat::resp::encode_command;
use inf_foundation::time::Nanos;

fn doc_path(name: &str) -> PathBuf {
    // tests/compat → tests → Rust workspace → docs.
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../docs").join(name)
}

fn artifact_path() -> PathBuf {
    doc_path("compat-matrix.md")
}

/// The declaration table is mechanically consistent with the registry and
/// the corpus (`rows()` panics otherwise — see matrixgen.rs): every command
/// declared, every `full` claim backed by ≥ 1 byte-compared case, every
/// `partial` justified.
#[test]
fn declared_statuses_are_mechanically_enforced() {
    let rows = rows();
    assert!(rows.iter().any(|r| r.status == Status::Full), "a surface exists");
    // The M1-E5 surface is declared.
    for name in ["SUBSCRIBE", "UNSUBSCRIBE", "PSUBSCRIBE", "PUNSUBSCRIBE", "PUBLISH", "PUBSUB"] {
        assert!(rows.iter().any(|r| r.name == name), "{name} missing from the matrix");
    }
    // The M3 §10.1 `JSON.*` surface is declared (M3-S22), so the staleness
    // gate below demonstrably covers the JSON section: dropping a JSON row
    // from the registry or the declaration table fails here, and any status/
    // note/deviation drift fails `generated_matrix_is_current`.
    for name in [
        "JSON.SET",
        "JSON.GET",
        "JSON.MGET",
        "JSON.DEL",
        "JSON.FORGET",
        "JSON.TYPE",
        "JSON.NUMINCRBY",
        "JSON.NUMMULTBY",
        "JSON.STRAPPEND",
        "JSON.STRLEN",
        "JSON.TOGGLE",
        "JSON.CLEAR",
        "JSON.ARRAPPEND",
        "JSON.ARRINSERT",
        "JSON.ARRINDEX",
        "JSON.ARRLEN",
        "JSON.ARRPOP",
        "JSON.ARRTRIM",
        "JSON.OBJKEYS",
        "JSON.OBJLEN",
        "JSON.MERGE",
        "JSON.DEBUG",
    ] {
        assert!(rows.iter().any(|r| r.name == name), "{name} missing from the matrix");
    }
}

/// M3-S22: the rendered artifact carries the whole JSON section — the
/// RedisJSON oracle pin, per-command RedisJSON deviation entries, and the
/// `JSON.RESP` absent row (deprecated upstream, declared absent). Byte
/// equality in `generated_matrix_is_current` then extends the release
/// pipeline's staleness refusal to the JSON section as a whole.
#[test]
fn rendered_matrix_covers_the_json_section() {
    let rendered = render();
    for needle in [
        "redis/redis-stack-server:7.4.0-v8",
        "| `JSON.SET` |",
        "RedisJSON RESP2 `",
        "RedisJSON RESP3 `",
        "| `JSON.RESP` | Never — deprecated upstream; declared absent |",
    ] {
        assert!(rendered.contains(needle), "rendered matrix lost the JSON section: {needle:?}");
    }
}

/// The rendered evidence cannot depend on how fast the corpus runs. The
/// render's candidate reads the process's monotonic clock, so a case
/// whose value-or-null turns on the millisecond the run reaches it
/// would make `generated_matrix_is_current` red on an unchanged tree.
/// Classified with the clock held inside its first millisecond and held
/// a second later, every case agrees.
#[test]
fn corpus_evidence_does_not_depend_on_the_candidate_clock() {
    let first_ms = classify_corpus(Candidate::with_clock_held_at(Nanos(1)));
    let later = classify_corpus(Candidate::with_clock_held_at(Nanos::from_millis(1_000)));
    let differing: Vec<String> = MATRIX
        .iter()
        .zip(first_ms.iter().zip(&later))
        .enumerate()
        .filter(|(_, (_, (first, then)))| first != then)
        .map(|(index, (case, (first, then)))| {
            format!("case {index} {:?}: evidence {first} in the first ms, {then} at 1 s", case.argv)
        })
        .collect();
    assert!(differing.is_empty(), "clock-dependent corpus evidence: {differing:#?}");
}

/// The entry limit the documents state is the one the executor holds: the
/// corpus's array at the limit answers its last element, the array with one
/// more is refused, and the matrix and the path grammar carry that refusal.
#[test]
fn the_entry_limit_rows_are_the_executors() {
    let mut candidate = Candidate::new();
    let replies: Vec<(&str, Vec<u8>)> = JSON_CASES
        .iter()
        .filter(|case| case.id.starts_with("meter-"))
        .map(|case| (case.id, candidate.execute_wire(&encode_command(&case.args()))))
        .collect();
    let refusal = entry_limit_refusal();
    let line = |text: &str| format!("{text}\r\n").into_bytes();
    let want = [
        ("meter-set-at", line("+OK")),
        ("meter-get-at", line("$3\r\n[0]")),
        ("meter-set-over", line("+OK")),
        ("meter-get-over", line(&format!("-{refusal}"))),
    ];
    assert_eq!(replies, want, "the corpus's entry-limit cases");
    let rendered = render();
    for rows in ["### `JSON.GET`", "### The `JSON.*` family"] {
        let at = rendered.find(rows).unwrap_or_else(|| panic!("no {rows:?} section"));
        let section = &rendered[at..][4..];
        let section = &section[..section.find("\n##").unwrap_or(section.len())];
        assert!(section.contains(&format!("`{refusal}`")), "{rows:?} quotes {refusal:?}");
    }
    let grammar = std::fs::read_to_string(doc_path("jsonpath-subset.md")).expect("the grammar");
    assert!(grammar.contains(&format!("\n{refusal}\n")), "the grammar quotes {refusal:?}");
}

#[test]
fn generated_matrix_is_current() {
    let want = render();
    let path = artifact_path();
    if std::env::var_os("INF_REGEN_MATRIX").is_some() {
        std::fs::write(&path, &want).expect("write docs/compat-matrix.md");
        println!("regenerated {}", path.display());
        return;
    }
    let got = std::fs::read_to_string(&path).unwrap_or_default();
    assert!(
        got == want,
        "docs/compat-matrix.md is stale — regenerate with \
         `INF_REGEN_MATRIX=1 cargo test -p compat --test matrix_artifact`"
    );
}
