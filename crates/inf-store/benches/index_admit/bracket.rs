//! The bracket's rows: ns a bracket of 1 to 16 inserts into a tree of 10⁴,
//! 10⁵ and 10⁷ entries, the reservation, the inserts and the close. A chunk
//! past the allocator's mapping threshold is a system call, which no count of
//! user instructions sees, and a bracket at a chunk's edge takes one and may
//! give it back; so two builds of the tree are read against each other here.

use super::claim::aa;
use super::*;
use inf_store::{AliasView, Fixed8, InstanceIssuer, Keep, OrderedMap, Taken, TreeStage};
use std::num::NonZeroU32;

const ENTRIES: [u64; 3] = [10_000, 100_000, 10_000_000];
const INSERTS: [u32; 5] = [1, 2, 4, 8, 16];
/// A round's inserts, whatever a bracket's.
const INSERTS_PER_ROUND: u32 = 8_192;
/// A row over the earlier build's by more is `REJECT`; the earlier build
/// against itself by more, `VOID`.
const REJECT_OVER: f64 = 0.05;
const AA_MAX: f64 = 0.025;
/// What the four runs of a verdict share.
const SAME: [&str; 3] = ["rounds", "inserts_per_round", "cpus"];

fn row_name(entries: u64, inserts: u32) -> String {
    format!("bracket_{entries}_{inserts}")
}

/// Pair `i` of the corpus: an odd multiplier walks the keys.
fn pair(i: u64) -> ([u8; 8], PkRef) {
    (i.wrapping_mul(0x9E37_79B9_7F4A_7C15).to_be_bytes(), PkRef::from_key_hash(i))
}

/// One bracket of `pairs`, timed whole. Answers its ns and the chunks its
/// reservation took.
fn bracket(tree: &mut OrderedMap<Fixed8>, pairs: &[([u8; 8], PkRef)]) -> (f64, u32) {
    let ins = NonZeroU32::new(pairs.len() as u32).expect("a bracket inserts");
    let started = Instant::now();
    let taken = tree.reserve_stage(TreeStage { ins }).expect("the need is granted");
    let mut fresh = true;
    for (key, entry_ref) in black_box(pairs) {
        fresh &= tree.insert(key, *entry_ref).expect("the need covers it");
    }
    tree.close(Keep::Spare);
    let ns = started.elapsed().as_nanos() as f64;
    assert!(fresh, "every insert is of a new pair");
    let chunks = match taken {
        Taken::Skipped | Taken::Kept => 0,
        Taken::Held { chunks } => chunks,
    };
    (ns, chunks)
}

/// Every row on this build, one tree a size: each bracket's pairs leave
/// untimed, so every bracket meets the row's count of entries.
pub fn rows() {
    let mut issuer = InstanceIssuer::new();
    for entries in ENTRIES {
        let mut tree: OrderedMap<Fixed8> = OrderedMap::new(issuer.mint());
        for i in 0..entries {
            let (key, entry_ref) = pair(i);
            assert_eq!(tree.insert(&key, entry_ref), Ok(true), "the fill");
        }
        let mut next = entries;
        for inserts in INSERTS {
            row(&mut tree, entries, inserts, &mut next);
        }
    }
}

fn row(tree: &mut OrderedMap<Fixed8>, entries: u64, inserts: u32, next: &mut u64) {
    let brackets = INSERTS_PER_ROUND / inserts;
    let (mut rounds, mut taken) = (Vec::new(), 0u64);
    for round in 0..=ROUNDS {
        let mut spent = 0.0;
        for _ in 0..brackets {
            let pairs: Vec<_> = (*next..*next + u64::from(inserts)).map(pair).collect();
            *next += u64::from(inserts);
            let (ns, chunks) = bracket(tree, &pairs);
            spent += ns;
            taken += u64::from(chunks);
            for (key, entry_ref) in &pairs {
                assert!(tree.remove(key, &AliasView::unaliased_for_tests(*entry_ref)));
            }
        }
        // The first is the warm-up.
        if round > 0 {
            rounds.push(spent / f64::from(brackets));
        }
    }
    let live = tree.len() == entries && tree.reserve_shorts() == 0;
    println!(
        "row={} ns={:.2} chunks_a_bracket={:.4} rounds={ROUNDS} \
         inserts_per_round={INSERTS_PER_ROUND} cpus={} verdict={}",
        row_name(entries, inserts),
        median(rounds),
        taken as f64 / (f64::from(brackets) * (ROUNDS + 1) as f64),
        cpus(),
        if live { "LIVE" } else { "VACUOUS" },
    );
}

/// `<before> <before again> <candidate> <planted>`, a run each. A row is
/// `VOID` where the earlier build reads itself over `AA_MAX`, `VACUOUS` where
/// a run is not live or the build that takes a chunk every bracket
/// (`inf_canary_acquire_takes_fresh`) does not read over `REJECT_OVER`,
/// `REJECT` where the candidate does, else `PASS`.
pub fn verdict(runs: &[Run]) {
    let [before, again, candidate, planted] = runs else { panic!("four runs, in that order") };
    for entries in ENTRIES {
        for inserts in INSERTS {
            let row = row_name(entries, inserts);
            for (run, key) in runs.iter().flat_map(|run| SAME.map(|key| (run, key))) {
                assert_eq!(run.field(&row, key), before.field(&row, key), "{row}: {key}");
            }
            let over = |run: &Run| run.number(&row, "ns") / before.number(&row, "ns") - 1.0;
            let itself = aa(before.number(&row, "ns"), again.number(&row, "ns"), AA_MAX);
            let live = runs.iter().all(|run| run.field(&row, "verdict") == "LIVE");
            let word = if !itself.steady {
                "VOID"
            } else if !live || over(planted) <= REJECT_OVER {
                "VACUOUS"
            } else if over(candidate) > REJECT_OVER {
                "REJECT"
            } else {
                "PASS"
            };
            println!(
                "row={row}_claim over={:.4} aa_share={:.4} planted_over={:.4} \
                 reject_over={REJECT_OVER} aa_max={AA_MAX} verdict={word}",
                over(candidate),
                itself.share,
                over(planted),
            );
        }
    }
}
