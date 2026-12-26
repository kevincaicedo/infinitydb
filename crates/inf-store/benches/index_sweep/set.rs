//! `sweep_set`: the bracketed `JSON.SET` sweep that `index_maint` times for
//! its pair row and `index_admit` for the common admit's falsifier, kept in
//! one home so both read one loop and one engagement.
//!
//! The engagement is the counters at the sweep's three marks: before its
//! untimed round, before its first timed round and after its last. Over an
//! indexed sweep every write is one remove and one insert in one bracket;
//! over an unindexed one, no bracket and no maintenance.

use std::hint::black_box;
use std::time::Instant;

use inf_doc::{CanonicalDoc, JsonParser};
use inf_foundation::time::Nanos;
use inf_store::{IdxCounters, Keyspace, NsId};

/// A sweep's shape: `rounds` timed rounds of `ops` writes, after one
/// untimed round.
#[derive(Clone, Copy)]
pub struct Shape {
    pub rounds: usize,
    pub ops: usize,
}

/// What a sweep read: the median ns a write over its timed rounds, and the
/// counters at its three marks.
pub struct Swept {
    pub ns_op: f64,
    /// Before the untimed round, before the first timed round, after the
    /// last.
    #[allow(dead_code, reason = "bracket_entry reads the median alone, the pair rows the marks")]
    pub marks: [IdxCounters; 3],
}

/// The key every sweep writes.
pub const HOT_KEY: &[u8] = b"bench:hot";

/// The sweep's two documents, alternated: each write moves `$.price`.
pub const DOC_A: &str = r#"{"price":1234.5,"pad":"xxxxxxxxxxxxxxxx"}"#;
pub const DOC_B: &str = r#"{"price":6789.5,"pad":"xxxxxxxxxxxxxxxx"}"#;

/// Median ns per bracketed `JSON.SET` alternating the two documents, each
/// write in its bracket when `indexed`.
pub fn sweep_set(label: &str, ks: &mut Keyspace, ns: NsId, indexed: bool, shape: Shape) -> Swept {
    let key = HOT_KEY;
    let bytes_a = JsonParser::new().parse(DOC_A.as_bytes()).expect("valid bench JSON");
    let bytes_b = JsonParser::new().parse(DOC_B.as_bytes()).expect("valid bench JSON");
    // Receipts built once, outside the timed rounds.
    let doc_a = CanonicalDoc::validate(&bytes_a).expect("canonical fixture");
    let doc_b = CanonicalDoc::validate(&bytes_b).expect("canonical fixture");
    let now = Nanos(1_000_000_000);
    let mut rounds = Vec::with_capacity(shape.rounds);
    let mut checksum = 0u64;
    let mut marks = [ks.idx_counters_total(); 3];
    for round in 0..=shape.rounds {
        if round == 1 {
            marks[1] = ks.idx_counters_total();
        }
        let started = (round != 0).then(Instant::now);
        for i in 0..shape.ops {
            let doc = if i % 2 == 0 { &doc_a } else { &doc_b };
            let bracket = indexed.then(|| {
                ks.idx_bracket_enter(ns).expect("the guard is free");
                ks.idx_bracket_begin(ns, &[key], None).expect("headroom")
            });
            ks.db_mut(ns.0 as usize)
                .json_set(key, black_box(doc), Default::default(), now)
                .expect("set");
            if let Some(bracket) = bracket {
                ks.idx_bracket_commit(ns, bracket);
                ks.idx_bracket_exit(ns);
            }
            checksum = checksum.wrapping_add(i as u64);
        }
        if let Some(started) = started {
            rounds.push(started.elapsed().as_nanos() as f64 / shape.ops as f64);
        }
    }
    marks[2] = ks.idx_counters_total();
    black_box(checksum);
    for (round, ns_op) in rounds.iter().enumerate() {
        println!("sample={label} round={round} ops={} ns_per_op={ns_op:.6}", shape.ops);
    }
    rounds.sort_by(f64::total_cmp);
    let ns_op = rounds[rounds.len() / 2];
    println!("row={label} ops={} ns_per_op={ns_op:.1}", shape.ops);
    Swept { ns_op, marks }
}
