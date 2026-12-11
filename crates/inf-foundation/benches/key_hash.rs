#![allow(
    clippy::disallowed_methods,
    reason = "bench target: the wall clock is the instrument, not cell code"
)]
//! ADR-0232 D4 — the key hash's per-key cost, both functions in one run:
//! `hash64` (the M0 digest fold the index used to place keys with) and
//! `KeyHasher::hash` (SipHash-1-3 under a secret, the key hash now), at
//! the key lengths the compat corpus and the gate rows use, a path's
//! shortest (1 B, 4 B) and a cached text's longest (1,024 B, 8,192 B).
//! Same box, same loop, interleaved legs (Correctness-only: the security
//! argument ships the change, the cost is measured, not accepted).
//!
//! The reading (ADR-0239 F3): each length's figure is the midpoint of its
//! two legs, which agree within 3 %. `hash64` is the same-binary control:
//! at 8 to 128 B it reads within 10 % of ADR-0232 D4's column, and its six
//! ratios to that column lie within 5 % of their mean `r`. SipHash-1-3 is
//! read against its bound times `r`, the raw figure beside it. A run that
//! fails either spread prints `INVALID`, no verdict, and exits 2: re-run,
//! never read. Every leg checks that its fold saw the hash at every call, or
//! prints `VACUOUS` and the bench exits 1 with no verdict.
//!
//! `leg` is one code body an arm: never inlined, and both legs of an arm pass
//! it the same closure value, so the 3 % rule compares time, not two copies'
//! layout. A warm leg, read by nothing, runs before the first length, so no
//! timed leg is the process's first. Run on one P-core thread whose SMT
//! sibling is idle (ADR-0239 F3):
//!
//!   cargo bench -p inf-foundation --bench key_hash --no-run
//!   taskset -c <cpu> cargo bench -p inf-foundation --bench key_hash

use std::hint::black_box;
use std::time::Instant;

use inf_foundation::{KeyHasher, hash64};

const ITERS: u64 = 20_000_000;
const WARM_ITERS: u64 = ITERS / 10;
const LENGTHS: [usize; 10] = [1, 4, 8, 16, 32, 48, 64, 128, 1024, 8192];
/// ADR-0232 D4's measured table (dev box, 2026-08-28): key bytes, `hash64`
/// ns/key, SipHash-1-3 ns/key.
const D4_TABLE: [(usize, f64, f64); 6] = [
    (8, 2.52, 6.38),
    (16, 2.51, 7.79),
    (32, 2.22, 11.08),
    (48, 2.94, 14.58),
    (64, 3.55, 18.22),
    (128, 5.51, 32.97),
];
const LEG_SPREAD_MAX: f64 = 0.03;
const CONTROL_SPREAD_MAX: f64 = 0.10;
const RATIO_SPREAD_MAX: f64 = 0.05;
const F3_MARGIN: f64 = 0.10;

struct Leg {
    ns: f64,
    live: bool,
}

/// Nanoseconds a hash: the wall time of `ITERS` calls on one fixed key of
/// `len` bytes, after `WARM_ITERS` warm calls. The fold adds every result,
/// so it equals the key's hash times the calls only if each call reached it.
#[inline(never)]
fn leg(name: &str, len: usize, f: impl Fn(&[u8]) -> u64) -> Leg {
    let key: Vec<u8> = (0..len).map(|i| (i as u8).wrapping_mul(29).wrapping_add(3)).collect();
    let mut acc = 0u64;
    for _ in 0..WARM_ITERS {
        acc = acc.wrapping_add(f(black_box(&key)));
    }
    let started = Instant::now();
    for _ in 0..ITERS {
        acc = acc.wrapping_add(f(black_box(&key)));
    }
    let ns = started.elapsed().as_nanos() as f64 / ITERS as f64;
    // 22,000,000 = 2^7 x 171,875: a real hash folds to 0 with probability 2^-57.
    let live = acc == f(&key).wrapping_mul(WARM_ITERS + ITERS) && acc != 0;
    if !live {
        println!("VACUOUS {name} len {len}");
    }
    println!("{name:>10} len {len:>4}: {ns:6.2} ns/key");
    Leg { ns, live }
}

/// The midpoint of two legs, and whether they agree within `LEG_SPREAD_MAX`.
fn midpoint(name: &str, len: usize, first: &Leg, second: &Leg) -> (f64, bool) {
    let mid = f64::midpoint(first.ns, second.ns);
    let agree = (first.ns - second.ns).abs() <= LEG_SPREAD_MAX * mid;
    if !agree {
        println!(
            "INVALID {name} len {len}: legs {:.2} and {:.2} ns apart past 3 %",
            first.ns, second.ns
        );
    }
    (mid, agree)
}

/// ADR-0239 D2.4's bound on SipHash-1-3: 6.38 ns at 8 B and below, ADR-0232
/// D4's column at 16 to 128 B, 3.5 ns plus 0.23 ns a byte past 128 B.
fn bound_ns(len: usize) -> f64 {
    if len <= 8 {
        return 6.38;
    }
    match D4_TABLE.iter().find(|row| row.0 == len) {
        Some(row) => row.2,
        None => 3.5 + 0.23 * len as f64,
    }
}

/// `r`, the control's mean ratio to ADR-0232 D4's column, if the control
/// holds: each figure within 10 % of its row, each ratio within 5 % of `r`.
fn control_ratio(control: &[(usize, f64)]) -> Option<f64> {
    let mut ratios = Vec::new();
    let mut holds = true;
    for &(len, ns) in control {
        let Some(row) = D4_TABLE.iter().find(|row| row.0 == len) else { continue };
        let ratio = ns / row.1;
        if (ratio - 1.0).abs() > CONTROL_SPREAD_MAX {
            println!("INVALID control len {len}: {ns:.2} ns against D4's {:.2}, past 10 %", row.1);
            holds = false;
        }
        ratios.push(ratio);
    }
    if ratios.len() != D4_TABLE.len() {
        println!("INVALID control: {} of {} rows read", ratios.len(), D4_TABLE.len());
        return None;
    }
    let r = ratios.iter().sum::<f64>() / ratios.len() as f64;
    for (&(len, _, _), &ratio) in D4_TABLE.iter().zip(&ratios) {
        if (ratio - r).abs() > RATIO_SPREAD_MAX * r {
            println!("INVALID control len {len}: ratio {ratio:.3} past 5 % of r {r:.3}");
            holds = false;
        }
    }
    holds.then_some(r)
}

fn main() {
    let hasher = KeyHasher::from_seed(0xC0FFEE);
    // Each passed by value to every leg of its arm, the warm leg included: a
    // reference or a second closure literal is another type, so another `leg`.
    let control_hash = |k: &[u8]| hash64(k, 0x1AF1_D8A5_0DB5_EED1);
    let sip_hash = |k: &[u8]| hasher.hash(k);
    println!("key_hash A/B (ADR-0232 D4): {ITERS} iterations per leg, legs interleaved");
    leg("warm", 1, control_hash);
    let (mut live, mut agree) = (true, true);
    let (mut control, mut readings) = (Vec::new(), Vec::new());
    for &len in &LENGTHS {
        // Interleaved: A, B, A, B; an arm's figure is the midpoint of its two.
        let a1 = leg("hash64", len, control_hash);
        let b1 = leg("siphash13", len, sip_hash);
        let a2 = leg("hash64", len, control_hash);
        let b2 = leg("siphash13", len, sip_hash);
        live &= a1.live && b1.live && a2.live && b2.live;
        let (a, a_agree) = midpoint("hash64", len, &a1, &a2);
        let (b, b_agree) = midpoint("siphash13", len, &b1, &b2);
        agree &= a_agree && b_agree;
        println!("   delta len {len:>4}: {:+6.2} ns/key ({:.2} x)", b - a, b / a);
        control.push((len, a));
        readings.push((len, b));
    }
    let r = control_ratio(&control);
    // A verdict is read only from a live run whose legs agree and whose
    // control holds; any other run prints none, so its text is not a reading.
    if !live {
        println!("VACUOUS run: no F3 reading");
        std::process::exit(1);
    }
    let Some(r) = r.filter(|_| agree) else {
        println!("INVALID run: no F3 reading");
        std::process::exit(2);
    };
    println!("control r {r:.3} (hash64 over ADR-0232 D4's column, 8 to 128 B)");
    for &(len, ns) in &readings {
        let line = bound_ns(len) * r * (1.0 + F3_MARGIN);
        let verdict = if ns <= line { "within" } else { "past" };
        println!("siphash13 len {len:>4}: {ns:8.2} ns, F3's line {line:8.2} ns: {verdict}");
    }
}
