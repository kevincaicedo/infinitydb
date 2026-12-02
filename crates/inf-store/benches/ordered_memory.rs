#![allow(
    clippy::disallowed_methods,
    reason = "bench target: the environment sizes it, not cell code"
)]
//! What an ordered map holds an entry, at every key shape the index memory
//! gate binds (ADR-0214): its total bytes less the key's own, and beside
//! them the bytes a counting allocator saw the fill keep. A row's count is
//! `ORDERED_BENCH_N` entries, or what the suffix heap addresses when that
//! is fewer; `ended` says which. Counts, not times: a row reads the same on
//! every run of one binary.
//!
//! Two more families drive the heap's fragmentation bound (a chunk with no
//! live block is free, and freed space serves any request it is large
//! enough for): `drift` moves a key set through every block size one key at
//! a time, `ladder` frees every other key of a size and refills at twice
//! the size.
//!
//! Run: `cargo bench -p inf-store --bench ordered_memory`
//! Row families: `ORDERED_MEMORY_ROWS=gate,drift,ladder` (the default).
//! `ORDERED_MEMORY_IDS=len73,mixed` reads those gate rows alone.
//! `ORDERED_MEMORY_PLANT=strand` is the fixed rows' planted red: three of
//! four entries are removed after the fill, so their nodes are held free.

use inf_alloc::CountingAllocator;
use inf_store::{AliasView, Fixed8, KeyScheme, OrderedMap, OrderedMapError, PkRef, VarKey};

mod corpus;

use corpus::{Order, Shape, entry_count, mix, new_map, shuffle};

#[global_allocator]
static ALLOC: CountingAllocator = CountingAllocator::new();

/// Bytes this thread asked for and has not given back.
fn held_bytes() -> i128 {
    i128::from(ALLOC.thread_bytes()) - i128::from(ALLOC.thread_freed_bytes())
}

/// A ref as the engine's are, a hash of the document's key; or one that
/// ascends with the documents, which the engine makes none of.
#[derive(Clone, Copy, PartialEq)]
enum Refs {
    Hashed,
    Ascending,
}

impl Refs {
    fn of(self, i: u64) -> PkRef {
        PkRef::from_key_hash(if self == Refs::Hashed { mix(i ^ 0xBEEF_0006) } else { i })
    }
}

/// What one fill came to.
struct Filled {
    entries: u64,
    key_bytes: u64,
    /// The heap refused the next entry.
    heap_full: bool,
}

fn fill<S: KeyScheme, const F: usize>(
    map: &mut OrderedMap<S, F>,
    n: u64,
    mut entry: impl FnMut(u64, &mut Vec<u8>) -> PkRef,
) -> Filled {
    let (mut key, mut filled) =
        (Vec::with_capacity(1_024), Filled { entries: 0, key_bytes: 0, heap_full: false });
    for at in 0..n {
        let pk_ref = entry(at, &mut key);
        match map.insert(&key, pk_ref) {
            Ok(inserted) => assert!(inserted, "every pair is its own"),
            Err(OrderedMapError::HeapFull) => {
                filled.heap_full = true;
                break;
            }
            Err(other) => panic!("the fill was refused: {other:?}"),
        }
        filled.entries += 1;
        filled.key_bytes += key.len() as u64;
    }
    filled
}

fn print_row<S: KeyScheme, const F: usize>(
    id: &str,
    map: &OrderedMap<S, F>,
    filled: &Filled,
    counted: i128,
) {
    let memory = map.memory();
    assert_eq!(memory.entries, filled.entries, "the map counts what was filled");
    let each = |bytes: u64| bytes as f64 / filled.entries as f64;
    println!(
        "row=memory id={id} fanout={F} entries={} ended={} leaf={:.4} internal={:.4} heap={:.4} \
         slack={:.4} total={:.4} key={:.4} overhead={:.4} memory_bytes={} counted_bytes={counted}",
        filled.entries,
        if filled.heap_full { "heap_full" } else { "n" },
        each(memory.leaf_bytes),
        each(memory.internal_bytes),
        each(memory.heap_bytes),
        each(memory.slack_bytes),
        each(memory.total_bytes()),
        each(filled.key_bytes),
        each(memory.total_bytes()) - each(filled.key_bytes),
        memory.total_bytes(),
    );
}

fn fixed_row<const F: usize>(id: &str, n: u64, ascending: bool) {
    let before = held_bytes();
    let mut map: OrderedMap<Fixed8, F> = new_map();
    let word_of = |at: u64| if ascending { at } else { mix(at ^ 0xBEEF_0001) };
    let mut filled = fill(&mut map, n, |at, key| {
        let word = word_of(at);
        key.clear();
        key.extend_from_slice(&word.to_be_bytes());
        PkRef::from_key_hash(word)
    });
    if std::env::var("ORDERED_MEMORY_PLANT").is_ok_and(|plant| plant == "strand") {
        for at in (0..n).filter(|at| !at.is_multiple_of(4)) {
            let pk_ref = PkRef::from_key_hash(word_of(at));
            let aliases = AliasView::unaliased_for_tests(pk_ref);
            assert!(map.remove(&word_of(at).to_be_bytes(), pk_ref, &aliases), "it was filled");
        }
        filled.entries = map.len();
        filled.key_bytes = 8 * filled.entries;
    }
    let counted = held_bytes() - before;
    print_row(id, &map, &filled, counted);
}

/// One string row. A fill the heap refuses is made again at fewer values
/// when its shape gives a value several documents, so that each has its own.
fn var_row(id: &str, n: u64, shape: Shape, order: Order, refs: Refs) {
    let each = match shape {
        Shape::Documents { each, .. } => each,
        Shape::Length(_) | Shape::Shared { .. } | Shape::Mixed => 1,
    };
    let mut count = n - n % each;
    let mut refused = false;
    loop {
        let before = held_bytes();
        let mut map: OrderedMap<VarKey, 32> = new_map();
        let mut filled = fill(&mut map, count, |at, key| {
            let i = order.ordinal(at, count);
            shape.key(i, key);
            if order == Order::Key {
                key[..8].copy_from_slice(&i.to_be_bytes());
            }
            refs.of(i)
        });
        let counted = held_bytes() - before;
        if !filled.heap_full || each == 1 {
            filled.heap_full |= refused;
            return print_row(id, &map, &filled, counted);
        }
        refused = true;
        let held = filled.entries;
        count = held - held % each - each * (held / each / 512);
    }
}

fn gate_rows(n: u64, wants: impl Fn(&str) -> bool) {
    for (id, ascending) in [("fixed8_random", false), ("fixed8_key", true)] {
        if wants(id) {
            fixed_row::<32>(id, n, ascending);
        }
    }
    let mut rows: Vec<(String, Shape, Order, Refs)> = vec![
        ("var16_random".into(), Shape::Length(16), Order::Random, Refs::Hashed),
        ("var16_key".into(), Shape::Length(16), Order::Key, Refs::Hashed),
    ];
    for length in [9, 12, 13, 16, 21, 24, 29, 48, 56, 73, 137, 416, 521, 925, 957, 1017] {
        rows.push((format!("len{length}"), Shape::Length(length), Order::Arrival, Refs::Hashed));
    }
    for (length, run) in [(137, 64), (957, 256), (1017, 1000)] {
        let shape = Shape::Shared { length, run };
        rows.push((format!("shared{length}x{run}"), shape, Order::Arrival, Refs::Hashed));
    }
    for length in [73, 1017] {
        for order in [Order::Random, Order::Arrival] {
            for (refs, suffix) in [(Refs::Hashed, ""), (Refs::Ascending, "_ascending")] {
                let shape = Shape::Documents { length, each: 64 };
                let id = format!("docs{length}x64_{}{suffix}", order.name());
                rows.push((id, shape, order, refs));
            }
        }
    }
    rows.push(("mixed".into(), Shape::Mixed, Order::Arrival, Refs::Hashed));
    for (id, shape, order, refs) in rows {
        if wants(&id) {
            var_row(&id, n, shape, order, refs);
        }
    }
}

/// The key of ordinal `key`: its own 8 bytes, and a suffix of `suffix`.
fn key_of(key: u64, suffix: usize, out: &mut Vec<u8>) {
    out.clear();
    out.extend_from_slice(&mix(key).to_be_bytes());
    out.resize(8 + suffix, 0x5A);
}

/// The largest suffix a block of `bytes` takes: two tags of two bytes.
fn suffix_of(bytes: u64) -> usize {
    (bytes as usize - 4).min(1_016)
}

/// The heap's bytes, spares among them, against the bound for a live peak of
/// block bytes: twice it and one chunk. A heap's list heads and directory
/// pages are beside its chunks and are read with them. `worst_percent` is
/// read from half the expected peak on: below it one chunk is the figure.
struct InUse {
    expected_peak: u64,
    live: u64,
    peak: u64,
    used_max: u64,
    worst_percent: u64,
    over: u64,
    steps: u64,
}

const CHUNK_BYTES_MAX: u64 = 1 << 20;
/// The heads, and the directory of at most 256 chunks.
const HEADS_AND_PAGES_BYTES_MAX: u64 = 1_024 + 2_048 + 10_240;

impl InUse {
    fn new(expected_peak: u64) -> InUse {
        InUse { expected_peak, live: 0, peak: 0, used_max: 0, worst_percent: 0, over: 0, steps: 0 }
    }

    fn observe<const F: usize>(&mut self, map: &OrderedMap<VarKey, F>) {
        self.peak = self.peak.max(self.live);
        let used = map.memory().heap_bytes;
        self.used_max = self.used_max.max(used);
        if self.peak >= self.expected_peak / 2 {
            self.worst_percent = self.worst_percent.max(used * 100 / self.peak);
        }
        let bound = 2 * self.peak + CHUNK_BYTES_MAX + HEADS_AND_PAGES_BYTES_MAX;
        self.over += u64::from(used > bound);
        self.steps += 1;
    }

    fn print(&self, family: &str) {
        println!(
            "row={family} peak_bytes={} expected_peak_bytes={} used_bytes_max={} \
             worst_percent={} steps={} steps_over_bound={}",
            self.peak, self.expected_peak, self.used_max, self.worst_percent, self.steps, self.over
        );
    }
}

/// A key set moved through every block size, one key at a time in a shuffled
/// order.
fn drift_row(keys: u64) {
    let mut map: OrderedMap<VarKey, 32> = new_map();
    let (mut seen, mut key) = (InUse::new(keys * 1_024), Vec::with_capacity(1_024));
    let mut before: Option<u64> = None;
    for bytes in (16..=1_024u64).step_by(8) {
        let mut order: Vec<u64> = (0..keys).collect();
        shuffle(&mut order, 0xD1F7_5EED ^ bytes);
        for at in order {
            let pk_ref = Refs::Hashed.of(at);
            if let Some(was) = before {
                key_of(at, suffix_of(was), &mut key);
                let aliases = AliasView::unaliased_for_tests(pk_ref);
                assert!(map.remove(&key, pk_ref, &aliases), "every key is held");
                seen.live -= was;
            }
            key_of(at, suffix_of(bytes), &mut key);
            assert_eq!(map.insert(&key, pk_ref), Ok(true), "a block");
            seen.live += bytes;
            seen.observe(&map);
        }
        before = Some(bytes);
    }
    seen.print("drift");
}

/// Fill with the smallest block to a fixed peak, free every other, refill to
/// the peak with blocks twice the size, and so on up.
fn ladder_row(peak: u64) {
    let mut map: OrderedMap<VarKey, 32> = new_map();
    let (mut seen, mut key) = (InUse::new(peak), Vec::with_capacity(1_024));
    let (mut held, mut next, mut bytes) = (Vec::<u64>::new(), 0u64, 16u64);
    while bytes <= 1_024 {
        held.clear();
        while seen.live + bytes <= peak {
            key_of(next, suffix_of(bytes), &mut key);
            assert_eq!(map.insert(&key, Refs::Hashed.of(next)), Ok(true), "a block");
            held.push(next);
            next += 1;
            seen.live += bytes;
            seen.observe(&map);
        }
        for at in held.iter().copied().step_by(2) {
            let pk_ref = Refs::Hashed.of(at);
            key_of(at, suffix_of(bytes), &mut key);
            let aliases = AliasView::unaliased_for_tests(pk_ref);
            assert!(map.remove(&key, pk_ref, &aliases), "every key is held");
            seen.live -= bytes;
        }
        bytes *= 2;
    }
    seen.print("ladder");
}

fn main() {
    let n = entry_count() as u64;
    let listed = |name: &str, default: &str| {
        let value = std::env::var(name).unwrap_or_else(|_| default.into());
        value.split(',').map(str::to_owned).collect::<Vec<_>>()
    };
    let families = listed("ORDERED_MEMORY_ROWS", "gate,drift,ladder");
    let ids = listed("ORDERED_MEMORY_IDS", "");
    let wants = |family: &str| families.iter().any(|named| named == family);
    println!("# ordered_memory bench: n={n}");
    if wants("gate") {
        gate_rows(n, |id| ids[0].is_empty() || ids.iter().any(|named| named == id));
    }
    if wants("drift") {
        drift_row((n / 500).clamp(2_048, 20_000));
    }
    if wants("ladder") {
        ladder_row((n * 4).clamp(1 << 19, 32 << 20));
    }
    println!("# done");
}
