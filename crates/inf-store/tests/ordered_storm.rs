//! M4.5-S01 AC storm: 10⁶ random ops against the `BTreeSet` model —
//! identical contents and iteration order, invariants audited by the
//! full-scan equality (a wrong split/merge/borrow surfaces as a missing
//! or misordered pair).
//!
//! Deterministic (fixed xorshift seeds — L7 posture for tests) and
//! release-sized: run explicitly with
//! `cargo test -p inf-store --release --test ordered_storm -- --ignored`.
//!
//! It carries the crash-matrix row of `idx_backing_refuse` too: an insert
//! whose chunk, table or heap heads the allocator refuses answers
//! `NoMemory` with its entries unchanged, against a twin tree never refused.

#[path = "../../../tests/crash-matrix/receipt.rs"]
mod receipt;

use std::collections::BTreeSet;

use inf_foundation::fault::{self, FaultSpec};
use inf_store::fault::IDX_BACKING_REFUSE;
use inf_store::{
    AliasView, Fixed8, InstanceIssuer, KeyScheme, OrderedCursor, OrderedMap, OrderedMapBacking,
    OrderedMapError, OrderedMapMemory, PkRef, VarKey,
};

fn pk(raw: u64) -> PkRef {
    PkRef::from_key_hash(raw)
}

/// A bare tree has no record table behind it, so no ref has an alias.
fn unaliased(raw: u64) -> AliasView<'static> {
    AliasView::unaliased_for_tests(pk(raw))
}

struct XorShift(u64);

impl XorShift {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

/// Drive `ops` random insert/removes over a small key space (dense
/// duplicate/merge traffic), asserting per-op agreement with the model
/// and full-scan equality at the checkpoints.
fn storm_var(seed: u64, ops: usize, key_space: u64, ref_space: u64) {
    let mut rng = XorShift(seed);
    let mut map: OrderedMap<VarKey, 64> = OrderedMap::new(InstanceIssuer::new().mint());
    let mut model: BTreeSet<(Vec<u8>, u64)> = BTreeSet::new();
    for op in 0..ops {
        let key_val = rng.next() % key_space;
        // Variable-length keys around the 8-byte prefix edge.
        let len = 1 + (rng.next() % 12) as usize;
        let mut key = key_val.to_be_bytes().to_vec();
        key.resize(len, 0xAB);
        let entry_ref = rng.next() % ref_space;
        if rng.next() % 5 < 3 {
            let inserted = map.insert(&key, pk(entry_ref)).expect("capacity");
            assert_eq!(inserted, model.insert((key, entry_ref)), "insert verdict @op {op}");
        } else {
            let removed = map.remove(&key, &unaliased(entry_ref));
            assert_eq!(removed, model.remove(&(key, entry_ref)), "remove verdict @op {op}");
        }
        if op % 100_000 == 0 {
            assert_eq!(map.len(), model.len() as u64, "len @op {op}");
        }
    }
    let mut cursor = OrderedCursor::from_start();
    let mut scanned = Vec::with_capacity(model.len());
    while let Some((key, entry_ref)) = cursor.next(&map) {
        scanned.push((key.to_vec(), entry_ref.to_raw()));
    }
    let want: Vec<(Vec<u8>, u64)> = model.into_iter().collect();
    assert_eq!(scanned, want, "full scan must equal the model in order");
}

/// The fixed8 twin: 8-byte keys, heavy ref-duplication.
fn storm_fixed(seed: u64, ops: usize, key_space: u64) {
    let mut rng = XorShift(seed);
    let mut map: OrderedMap<Fixed8, 64> = OrderedMap::new(InstanceIssuer::new().mint());
    let mut model: BTreeSet<(u64, u64)> = BTreeSet::new();
    for op in 0..ops {
        let key_val = rng.next() % key_space;
        let entry_ref = rng.next() % 4;
        if rng.next() % 5 < 3 {
            let inserted = map.insert(&key_val.to_be_bytes(), pk(entry_ref)).expect("capacity");
            assert_eq!(inserted, model.insert((key_val, entry_ref)), "insert verdict @op {op}");
        } else {
            let removed = map.remove(&key_val.to_be_bytes(), &unaliased(entry_ref));
            assert_eq!(removed, model.remove(&(key_val, entry_ref)), "remove verdict @op {op}");
        }
    }
    let mut cursor = OrderedCursor::from_start();
    let mut scanned = Vec::with_capacity(model.len());
    while let Some((key, entry_ref)) = cursor.next(&map) {
        scanned.push((u64::from_be_bytes(key.try_into().unwrap()), entry_ref.to_raw()));
    }
    let want: Vec<(u64, u64)> = model.into_iter().collect();
    assert_eq!(scanned, want, "full scan must equal the model in order");
}

#[test]
#[ignore = "10^6-op storm (S01 AC artifact) — run in release explicitly"]
fn million_op_model_storm() {
    // Three key-space densities: churn-heavy (constant merges), mixed,
    // and growth-heavy (deep trees) — 10^6 ops total across schemes.
    storm_var(0x51CE_D001, 250_000, 1_000, 4);
    storm_var(0x51CE_D002, 250_000, 100_000, 2);
    storm_fixed(0x51CE_D003, 250_000, 2_000);
    storm_fixed(0x51CE_D004, 250_000, 500_000);
}

/// What a refusal is judged by: a tree's accounting and its counter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Accounts {
    memory: OrderedMapMemory,
    chunks: u64,
    backing: OrderedMapBacking,
}

impl Accounts {
    fn of<S: KeyScheme>(map: &OrderedMap<S>) -> Accounts {
        Accounts { memory: map.memory(), chunks: map.chunks(), backing: map.backing() }
    }

    /// Each pool's bytes, the heap's and the chunk count at most `other`'s.
    fn within(&self, other: &Accounts) -> bool {
        let (held, cap) = (self.memory, other.memory);
        held.leaf_bytes <= cap.leaf_bytes
            && held.internal_bytes <= cap.internal_bytes
            && held.heap_bytes <= cap.heap_bytes
            && self.chunks <= other.chunks
    }
}

/// The tries a fill refused, by what each would have taken.
#[derive(Debug, Default)]
struct Refused {
    chunks: u64,
    tables: u64,
    heads: u64,
    /// Inserts whose draw grew the heap.
    heap_growths: u64,
}

fn full_scan<S: KeyScheme>(map: &OrderedMap<S>) -> Vec<(Vec<u8>, u64)> {
    let mut cursor = OrderedCursor::from_start();
    let mut out = Vec::new();
    while let Some((key, entry_ref)) = cursor.next(map) {
        out.push((key.to_vec(), entry_ref.to_raw()));
    }
    out
}

/// Inserts the pair into twin trees. `probe` runs it with the point counting
/// and never firing: its tries, and what they took. `subject` runs it refused
/// at each of those tries in turn, some more than once, then clean. Adds the
/// tries to `refused`.
fn insert_refusing_each_try<S: KeyScheme>(
    (probe, subject): (&mut OrderedMap<S>, &mut OrderedMap<S>),
    model: &mut BTreeSet<(Vec<u8>, u64)>,
    (key, raw): (&[u8], u64),
    refused: &mut Refused,
) {
    let from = Accounts::of(probe);
    assert_eq!(Accounts::of(subject), from, "the twins agree before the insert");
    fault::arm(IDX_BACKING_REFUSE, FaultSpec::Nth(u64::MAX));
    assert_eq!(probe.insert(key, pk(raw)), Ok(true));
    let tries = fault::occurrences(IDX_BACKING_REFUSE);
    fault::disarm(IDX_BACKING_REFUSE);
    let took = Accounts::of(probe);
    let entries: Vec<(Vec<u8>, u64)> =
        if tries == 0 { Vec::new() } else { model.iter().cloned().collect() };
    let (mut nth, mut refusals, mut left) = (1, 0, tries);
    loop {
        let before = Accounts::of(subject);
        fault::arm(IDX_BACKING_REFUSE, FaultSpec::Nth(nth));
        let got = subject.insert(key, pk(raw));
        let fired = fault::fired(IDX_BACKING_REFUSE);
        fault::disarm(IDX_BACKING_REFUSE);
        if fired == 0 {
            assert_eq!(got, Ok(true), "the insert after its refusals proceeds");
            break;
        }
        refusals += 1;
        assert_eq!(got, Err(OrderedMapError::NoMemory), "try {nth} of {tries}");
        assert_eq!(subject.validate(), Ok(()), "try {nth}: the nodes");
        assert_eq!(full_scan(subject), entries, "try {nth}: the entries");
        let after = Accounts::of(subject);
        assert_eq!(after.backing.reserve_shorts, before.backing.reserve_shorts, "the counter");
        // What an earlier growth of the insert took stays, owned free: a chunk
        // or a table and its chunk, so the next call makes that many tries
        // fewer, and each of them is refused from the first on.
        let kept = after != before;
        assert!(nth > 1 || !kept, "the refused first try kept: {before:?} to {after:?}");
        assert!(after.within(&took), "kept more than the insert takes: {after:?}");
        // The first refused call after a keep is the first of the tries left.
        left -= if kept { nth - 1 } else { 0 };
        nth = if kept { 1 } else { nth + 1 };
    }
    assert_eq!(nth, left + 1, "each try left was refused, {refusals} refusals in all");
    assert!(refusals >= tries, "{refusals} refusals of {tries} tries");
    assert_eq!(Accounts::of(subject), took, "every take returned, or spent by the insert");
    model.insert((key.to_vec(), raw));
    let chunks = took.chunks - from.chunks;
    let heads = u64::from(from.memory.heap_bytes == 0 && took.memory.heap_bytes > 0);
    refused.chunks += chunks;
    refused.heads += heads;
    refused.tables += tries.checked_sub(chunks + heads).expect("a try takes one allocation");
    refused.heap_growths += u64::from(took.memory.heap_bytes > from.memory.heap_bytes);
}

/// A scrambled fill of 3,000 pairs, each insert refused at every try.
fn fill_refusing_each_try<S: KeyScheme>(key_of: impl Fn(u64) -> Vec<u8>) -> Refused {
    let mut issuer = InstanceIssuer::new();
    let mut probe = OrderedMap::<S>::new(issuer.mint());
    let mut subject = OrderedMap::<S>::new(issuer.mint());
    let (mut model, mut refused) = (BTreeSet::new(), Refused::default());
    for v in 0..3_000u64 {
        let twins = (&mut probe, &mut subject);
        insert_refusing_each_try(twins, &mut model, (&key_of(v), v), &mut refused);
    }
    assert_eq!(full_scan(&subject), model.into_iter().collect::<Vec<_>>());
    assert_eq!(subject.validate(), Ok(()));
    refused
}

/// `idx_backing_refuse` in the middle of an insert into an index tree: a
/// node pool's chunk, a table of them, the heap's heads and a chunk of a
/// draw that grows it. Each refusal is the typed `NoMemory` with the tree,
/// its entries and its counter unchanged, and with nothing kept at the
/// insert's first try; the insert then proceeds and ends equal to a twin
/// never refused.
#[test]
fn a_refused_chunk_table_or_heads_rolls_the_insert_back() {
    let scrambled = |v: u64| v.wrapping_mul(0x9E37_79B9_7F4A_7C15).to_be_bytes();
    let fixed = fill_refusing_each_try::<Fixed8>(|v| scrambled(v).to_vec());
    // A suffix past a node's bytes: each insert draws a block.
    let var = fill_refusing_each_try::<VarKey>(|v| [&scrambled(v)[..], &[0x5A; 24]].concat());
    // Leaf chunks 0 to 2 and the first internal one; a table of each pool.
    assert!(fixed.chunks >= 4 && fixed.tables >= 2, "VACUOUS: {fixed:?}");
    assert_eq!((fixed.heads, fixed.heap_growths), (0, 0), "a `Fixed8` tree has no heap");
    // The heads once; a chunk the heap's second draw past 4 KiB needs; the
    // heap's table beside the two pools'.
    assert!(var.heads == 1 && var.heap_growths >= 2 && var.tables >= 3, "VACUOUS: {var:?}");
    eprintln!("idx_backing_refuse: refused {fixed:?} in `Fixed8`, {var:?} in `VarKey`");
    receipt::verified("idx_backing_refuse", "backing-refusal-rolls-back");
}
