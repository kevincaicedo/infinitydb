//! What the ordered-map benches fill their trees from, and the one place
//! that makes a tree: a bench of another revision of the map differs here
//! alone.

#![allow(dead_code, reason = "each bench target reads a part of it")]

use inf_store::{InstanceIssuer, KeyScheme, ORDERED_KEY_MAX, OrderedMap};

pub fn new_map<S: KeyScheme, const F: usize>() -> OrderedMap<S, F> {
    OrderedMap::new(InstanceIssuer::new().mint())
}

pub fn shuffle<T>(items: &mut [T], mut seed: u64) {
    for i in (1..items.len()).rev() {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        items.swap(i, (seed % (i as u64 + 1)) as usize);
    }
}

pub fn median(mut xs: Vec<f64>) -> f64 {
    xs.sort_by(|a, b| a.partial_cmp(b).unwrap());
    xs[xs.len() / 2]
}

pub fn entry_count() -> usize {
    std::env::var("ORDERED_BENCH_N").ok().and_then(|v| v.parse().ok()).unwrap_or(10_000_000)
}

/// One string key shape of the memory gate (ADR-0214): every entry's key is
/// a pure function of its ordinal, so nothing holds the key set in memory.
#[derive(Clone, Copy)]
pub enum Shape {
    /// Keys of one length, each its own.
    Length(usize),
    /// Keys of one length that share their first bytes.
    Shared { length: usize, run: usize },
    /// Values of one length, each under this many documents.
    Documents { length: usize, each: u64 },
    /// Each key its own, 9 to 1,024 bytes.
    Mixed,
}

impl Shape {
    pub fn name(self) -> String {
        match self {
            Shape::Length(length) => format!("len{length}"),
            Shape::Shared { length, run } => format!("len{length}-shared{run}"),
            Shape::Documents { length, each } => format!("len{length}-docs{each}"),
            Shape::Mixed => "mixed".to_string(),
        }
    }

    /// The key of entry `i`: filler, the entry's own 8 bytes, more filler.
    pub fn key(self, i: u64, out: &mut Vec<u8>) {
        let (length, at, value) = match self {
            Shape::Length(length) => (length, 0, i),
            Shape::Shared { length, run } => (length, run, i),
            Shape::Documents { length, each } => (length, 0, i / each),
            Shape::Mixed => {
                let span = (ORDERED_KEY_MAX - 9 + 1) as u64;
                (9 + (mix(i ^ 0xBEEF_0005) % span) as usize, 0, i)
            }
        };
        out.clear();
        out.resize(length, 0x5A);
        out[at..at + 8].copy_from_slice(&mix(value).to_be_bytes());
    }
}

/// A bijection of `u64`, so distinct ordinals give distinct keys.
pub fn mix(mut x: u64) -> u64 {
    x ^= x >> 30;
    x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// The order a fill's pairs arrive in.
#[derive(Clone, Copy, PartialEq)]
pub enum Order {
    /// Ordinals in turn: values in random order, each value's documents one
    /// after another.
    Arrival,
    /// Keys ascending.
    Key,
    /// Pairs of value and document in random order.
    Random,
}

impl Order {
    pub fn name(self) -> &'static str {
        match self {
            Order::Arrival => "arrival",
            Order::Key => "key",
            Order::Random => "random",
        }
    }

    /// The ordinal of the pair that arrives `at`-th of `n`.
    pub fn ordinal(self, at: u64, n: u64) -> u64 {
        match self {
            Order::Arrival | Order::Key => at,
            Order::Random => permuted(at, n),
        }
    }
}

/// A permutation of `0..n`: mixing steps over `n`'s bits, walked until it is
/// back inside.
pub fn permuted(at: u64, n: u64) -> u64 {
    let bits = u64::BITS - (n - 1).leading_zeros();
    let mask = (1u64 << bits) - 1;
    let mut x = at;
    loop {
        for multiplier in [0xBF58_476D_1CE4_E5B9u64, 0x94D0_49BB_1331_11EB, 0x9E37_79B9_7F4A_7C15] {
            x ^= x >> (bits / 2 + 1);
            x = x.wrapping_mul(multiplier) & mask;
        }
        if x < n {
            return x;
        }
    }
}
