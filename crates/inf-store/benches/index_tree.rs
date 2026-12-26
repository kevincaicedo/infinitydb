#![allow(
    clippy::disallowed_methods,
    reason = "bench target: the wall clock is the instrument, not cell code"
)]
//! What an attached index tree costs beside a bare one, and what its chunks
//! cost the cells beside it.
//!
//! - `mark`: one op list on a bare tree and on an attached one, whose mark
//!   is read after each insert while it is set and after each removal (two
//!   checked counts of the node pools, and the heap's last chunk). One
//!   process runs both, the first by `INDEX_TREE_MARK_FIRST`; `op=check`
//!   times that read alone.
//!   `marked_after` is the liveness figure: a row whose mark never followed
//!   its tree priced nothing.
//! - `map`: four threads, each on a CPU of its own. One builds and drops a
//!   string index tree in a loop, so chunks are mapped and unmapped; three
//!   read records of their own store. `loop=idle` runs the same thread
//!   probing one built tree instead. `loop=hammer` maps, writes and unmaps
//!   a page as fast as it can: the planted red, whose percentiles must move.
//!   A p99 moves where over 1 % of the reads are hit; unmapping 1 MiB at a
//!   time spends itself on page faults, and raised no shootdowns on the
//!   readers' CPUs over `loop=idle` (measured 2026-12-01).
//!   `tlb_shootdowns` on the readers' CPUs is the liveness figure. The reads
//!   are the store's: no command of the wire declares an index tree.
//!
//! Run: `cargo bench -p inf-store --bench index_tree`
//! Env: `INDEX_TREE_N` (10,000,000), `INDEX_TREE_ROWS=mark,map`,
//! `INDEX_TREE_MARK_FIRST=bare|attached`,
//! `INDEX_TREE_MAP_LOOP=idle|churn|hammer`, `INDEX_TREE_MAP_SECONDS` (30),
//! `INDEX_TREE_MAP_CPUS=4,6,8,10` (the first is the loop's). The `mark`
//! family pins nothing: start it under `taskset`.

use std::hint::black_box;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use inf_foundation::time::Nanos;
use inf_store::{
    AliasView, AttachedTree, IndexKeyType, IndexTree, InstanceIssuer, InstanceStamp, Keyspace,
    PkRef, SetOptions, StoreConfig,
};

const KEY_TYPE: IndexKeyType = IndexKeyType::Utf8;

mod corpus;

use corpus::{Shape, median, mix};

fn env<T: std::str::FromStr>(name: &str, default: T) -> T {
    std::env::var(name).ok().and_then(|value| value.parse().ok()).unwrap_or(default)
}

/// A bare tree or an attached one, behind one op set that compiles to each.
trait Subject {
    fn make(stamp: InstanceStamp) -> Self;
    fn put(&mut self, key: &[u8], at: PkRef) -> bool;
    fn take(&mut self, key: &[u8], at: PkRef) -> bool;
    fn empty(&mut self, issuer: &mut InstanceIssuer);
    fn is_marked(&self) -> Option<bool>;
}

impl Subject for IndexTree {
    fn make(stamp: InstanceStamp) -> IndexTree {
        AttachedTree::bare(KEY_TYPE, stamp)
    }
    fn put(&mut self, key: &[u8], at: PkRef) -> bool {
        self.insert(key, at).expect("capacity")
    }
    fn take(&mut self, key: &[u8], at: PkRef) -> bool {
        self.remove(key, &AliasView::unaliased_for_tests(at))
    }
    fn empty(&mut self, issuer: &mut InstanceIssuer) {
        self.truncate(issuer.mint());
    }
    fn is_marked(&self) -> Option<bool> {
        None
    }
}

impl Subject for AttachedTree {
    fn make(stamp: InstanceStamp) -> AttachedTree {
        AttachedTree::new(KEY_TYPE, stamp)
    }
    fn put(&mut self, key: &[u8], at: PkRef) -> bool {
        self.insert(key, at).expect("capacity")
    }
    fn take(&mut self, key: &[u8], at: PkRef) -> bool {
        self.remove(key, &AliasView::unaliased_for_tests(at))
    }
    fn empty(&mut self, issuer: &mut InstanceIssuer) {
        self.truncate(issuer.mint());
    }
    fn is_marked(&self) -> Option<bool> {
        Some(AttachedTree::is_marked(self))
    }
}

/// Keys are made untimed, this many at a time.
const KEY_BATCH: u64 = 4_096;

fn timed(
    n: u64,
    shape: Shape,
    order: impl Fn(u64) -> u64,
    mut op: impl FnMut(&[u8], PkRef) -> bool,
) -> f64 {
    let mut keys: Vec<(Vec<u8>, PkRef)> =
        (0..KEY_BATCH).map(|_| (Vec::new(), PkRef::from_key_hash(0))).collect();
    let (mut done, mut spent) = (0u64, 0u128);
    while done < n {
        let batch = KEY_BATCH.min(n - done);
        for (slot, (key, at)) in keys.iter_mut().take(batch as usize).enumerate() {
            let i = order(done + slot as u64);
            shape.key(i, key);
            *at = PkRef::from_key_hash(mix(i ^ 0xBEEF_0006));
        }
        let started = Instant::now();
        for (key, at) in keys.iter().take(batch as usize) {
            assert!(op(black_box(key), *at), "every pair is its own");
        }
        spent += started.elapsed().as_nanos();
        done += batch;
    }
    spent as f64 / n as f64
}

/// `[insert, remove, insert over the spares of a truncate]`, ns an op, and
/// the mark after each.
fn mark_round<T: Subject>(n: u64, shape: Shape) -> ([f64; 3], [Option<bool>; 3]) {
    let mut issuer = InstanceIssuer::new();
    let mut tree = T::make(issuer.mint());
    let insert = timed(n, shape, |at| at, |key, at| tree.put(key, at));
    let filled = tree.is_marked();
    // A stride coprime to every count below it visits each entry once.
    let stride = 0x9E37_79B1u64;
    let scattered = |at: u64| ((u128::from(at) * u128::from(stride)) % u128::from(n)) as u64;
    let remove = timed(n, shape, scattered, |key, at| tree.take(key, at));
    let emptied = tree.is_marked();
    drop(tree);
    let mut tree = T::make(issuer.mint());
    timed(n, shape, |at| at, |key, at| tree.put(key, at));
    tree.empty(&mut issuer);
    // Half of them: the other half's chunks stay spares, so the mark is set
    // to the last insert and each insert reads it.
    let over = timed(n / 2, shape, |at| at, |key, at| tree.put(key, at));
    ([insert, remove, over], [filled, emptied, tree.is_marked()])
}

const MARK_OPS: [&str; 3] = ["insert", "remove", "insert_over_spares"];
const CHECKS: u64 = 100_000_000;

fn mark_rows(n: u64, shape: Shape) {
    let first = std::env::var("INDEX_TREE_MARK_FIRST").unwrap_or_else(|_| "bare".into());
    let order = match first.as_str() {
        "bare" => ["bare", "attached"],
        "attached" => ["attached", "bare"],
        other => panic!("INDEX_TREE_MARK_FIRST '{other}' is no tree"),
    };
    // The first round of a process pays for its first touches of memory.
    black_box(mark_round::<IndexTree>(n.min(1_000_000), shape));
    for name in order {
        let (figures, marks) = if name == "bare" {
            mark_round::<IndexTree>(n, shape)
        } else {
            mark_round::<AttachedTree>(n, shape)
        };
        for ((op, ns), marked) in MARK_OPS.into_iter().zip(figures).zip(marks) {
            let marked = marked.map_or("none", |marked| if marked { "1" } else { "0" });
            println!(
                "row=mark op={op} tree={name} corpus={} n={n} marked_after={marked} \
                 ns_per_op={ns:.3}",
                shape.name()
            );
        }
    }
    let mut issuer = InstanceIssuer::new();
    let mut tree = AttachedTree::new(KEY_TYPE, issuer.mint());
    timed(n.min(1_000_000), shape, |at| at, |key, at| tree.put(key, at));
    let mut rounds = Vec::new();
    for _ in 0..5 {
        let started = Instant::now();
        let mut marked = 0u64;
        for _ in 0..CHECKS {
            marked += u64::from(black_box(&tree).reads_marked());
        }
        assert_eq!(black_box(marked), 0, "a fill leaves no spare");
        rounds.push(started.elapsed().as_nanos() as f64 / CHECKS as f64);
    }
    println!(
        "row=mark op=check tree=attached corpus={} n={CHECKS} marked_after=0 ns_per_op={:.4}",
        shape.name(),
        median(rounds)
    );
}

#[derive(Clone, Copy, PartialEq)]
enum Loop {
    Idle,
    Churn,
    Hammer,
}

impl Loop {
    fn name(self) -> &'static str {
        match self {
            Loop::Idle => "idle",
            Loop::Churn => "churn",
            Loop::Hammer => "hammer",
        }
    }
}

/// Steps an octave: a step is at most 0.4 % of its figure, so two of them
/// are inside a 2 % budget.
const STEPS: u64 = 256;

/// Log-linear histogram of ns; one step a ns below `2 * STEPS`.
struct Histogram(Vec<u64>);

impl Histogram {
    fn new() -> Histogram {
        Histogram(vec![0; 40 * STEPS as usize])
    }
    fn at(ns: u64) -> usize {
        let octave = u64::from(ns.max(STEPS).ilog2() - STEPS.ilog2());
        // Below the first octave the step is the ns itself.
        (octave * STEPS + (ns >> octave)).min(40 * STEPS - 1) as usize
    }
    /// The lower edge of a step.
    fn edge(at: usize) -> u64 {
        let octave = (at as u64 / STEPS).saturating_sub(1);
        (at as u64 - octave * STEPS) << octave
    }
    fn add(&mut self, ns: u64) {
        self.0[Histogram::at(ns)] += 1;
    }
    fn merge(&mut self, other: &Histogram) {
        for (into, from) in self.0.iter_mut().zip(&other.0) {
            *into += from;
        }
    }
    fn count(&self) -> u64 {
        self.0.iter().sum()
    }
    /// The lower edge of the step that holds the quantile.
    fn quantile(&self, q: f64) -> f64 {
        let rank = (self.count() as f64 * q) as u64;
        let mut seen = 0;
        for (at, count) in self.0.iter().enumerate() {
            seen += count;
            if seen > rank {
                return Histogram::edge(at) as f64;
            }
        }
        f64::NAN
    }
    /// Every step's edge is the least figure that falls in it, and the next
    /// step's is at most 1 / `STEPS` above it.
    fn check() {
        for at in 0..40 * STEPS as usize - 1 {
            let (edge, next) = (Histogram::edge(at), Histogram::edge(at + 1));
            assert_eq!((Histogram::at(edge), Histogram::at(next - 1)), (at, at), "step {at}");
            assert!(next - edge <= (edge / STEPS).max(1), "step {at}: {edge} to {next}");
        }
    }
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code, reason = "bench target: the thread's own CPU mask")]
fn pin(cpu: usize) {
    // SAFETY: `cpu_set_t` is plain old data, valid zeroed; the set is this
    // frame's, its size is passed with it, and pid 0 is the calling thread.
    let pinned = unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_SET(cpu, &mut set);
        libc::sched_setaffinity(0, size_of::<libc::cpu_set_t>(), &set)
    };
    assert_eq!(pinned, 0, "CPU {cpu} is this process's");
}

/// An unpinned figure is none: elsewhere the bench refuses.
#[cfg(not(target_os = "linux"))]
fn pin(cpu: usize) {
    panic!("CPU {cpu}: this bench pins its thread, which it does on Linux alone");
}

/// The planted red: a page mapped, written and unmapped.
#[allow(unsafe_code, reason = "bench target: the planted mapping loop")]
fn map_and_unmap() {
    const BYTES: usize = 4_096;
    // SAFETY: an anonymous private mapping at an address the kernel picks;
    // the write is inside it, and it is unmapped once, unaliased.
    unsafe {
        let at = libc::mmap(
            std::ptr::null_mut(),
            BYTES,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        );
        assert_ne!(at, libc::MAP_FAILED, "a page maps");
        at.cast::<u8>().write_volatile(1);
        assert_eq!(libc::munmap(at, BYTES), 0, "the mapping is this frame's");
    }
}

/// TLB shootdowns the kernel delivered to `cpus` so far.
fn tlb_shootdowns(cpus: &[usize]) -> u64 {
    let text = std::fs::read_to_string("/proc/interrupts").unwrap_or_default();
    let row = text.lines().find(|line| line.trim_start().starts_with("TLB:"));
    let Some(row) = row else { return 0 };
    let counts: Vec<u64> =
        row.split_whitespace().skip(1).map_while(|word| word.parse().ok()).collect();
    cpus.iter().filter_map(|&cpu| counts.get(cpu)).sum()
}

const RECORDS: u64 = 200_000;
const READ_BATCH: usize = 256;

fn record_key(i: u64) -> [u8; 24] {
    let mut key = *b"record:0000000000000000.";
    key[7..23].copy_from_slice(format!("{:016x}", mix(i)).as_bytes());
    key
}

/// One reader cell: its own store, its own keys, each `GET` timed.
fn read_cell(cpu: usize, ready: &Barrier, stop: &AtomicBool) -> Histogram {
    pin(cpu);
    let now = Nanos(1_000_000_000);
    let mut keyspace = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    let store: &mut inf_store::StoreMut<'_> = &mut keyspace.db_mut(0);
    for i in 0..RECORDS {
        let set = store.set(&record_key(i), &[7u8; 64], SetOptions::default(), now);
        set.expect("the record is admitted");
    }
    let order: Vec<u64> = (0..RECORDS).map(|i| corpus::permuted(i, RECORDS)).collect();
    let (mut histogram, mut at) = (Histogram::new(), 0usize);
    ready.wait();
    while !stop.load(Ordering::Relaxed) {
        for _ in 0..READ_BATCH {
            let key = record_key(order[at]);
            at = (at + 1) % order.len();
            let started = Instant::now();
            let held = store.get(black_box(&key), now).is_some();
            histogram.add(started.elapsed().as_nanos() as u64);
            assert!(held, "every record is held");
        }
    }
    histogram
}

/// The loop cell: answers what it did, chunks dropped or mappings made.
fn loop_cell(cpu: usize, kind: Loop, n: u64, ready: &Barrier, stop: &AtomicBool) -> u64 {
    pin(cpu);
    let mut issuer = InstanceIssuer::new();
    let shape = Shape::Length(137);
    let build = |issuer: &mut InstanceIssuer, stop: &AtomicBool| {
        let mut tree = AttachedTree::bare(KEY_TYPE, issuer.mint());
        let mut key = Vec::new();
        for i in 0..n {
            if i % 4_096 == 0 && stop.load(Ordering::Relaxed) {
                break;
            }
            shape.key(i, &mut key);
            tree.insert(&key, PkRef::from_key_hash(mix(i))).expect("capacity");
        }
        tree
    };
    let idle = build(&mut issuer, &AtomicBool::new(kind != Loop::Idle));
    ready.wait();
    let mut did = 0;
    while !stop.load(Ordering::Relaxed) {
        match kind {
            Loop::Idle => {
                let mut key = Vec::new();
                for i in 0..4_096 {
                    shape.key(i % n, &mut key);
                    assert!(black_box(idle.contains(&key, PkRef::from_key_hash(mix(i % n)))));
                }
            }
            Loop::Churn => {
                let tree = build(&mut issuer, stop);
                did += tree.chunks();
                drop(tree);
            }
            Loop::Hammer => {
                map_and_unmap();
                did += 1;
            }
        }
    }
    did
}

fn map_row(n: u64) {
    Histogram::check();
    let kind = match std::env::var("INDEX_TREE_MAP_LOOP").as_deref() {
        Ok("churn") => Loop::Churn,
        Ok("hammer") => Loop::Hammer,
        Ok("idle") | Err(_) => Loop::Idle,
        Ok(other) => panic!("INDEX_TREE_MAP_LOOP '{other}' is no loop"),
    };
    let seconds: u64 = env("INDEX_TREE_MAP_SECONDS", 30);
    let cpus: Vec<usize> = std::env::var("INDEX_TREE_MAP_CPUS")
        .unwrap_or_else(|_| "4,6,8,10".into())
        .split(',')
        .map(|cpu| cpu.parse().expect("a CPU number"))
        .collect();
    assert_eq!(cpus.len(), 4, "one loop cell and three readers");
    let ready = Arc::new(Barrier::new(cpus.len() + 1));
    let stop = Arc::new(AtomicBool::new(false));
    let spawn = |cpu: usize| {
        let (ready, stop) = (ready.clone(), stop.clone());
        std::thread::spawn(move || read_cell(cpu, &ready, &stop))
    };
    let readers: Vec<_> = cpus[1..].iter().copied().map(spawn).collect();
    let looping = {
        let (cpu, ready, stop) = (cpus[0], ready.clone(), stop.clone());
        std::thread::spawn(move || loop_cell(cpu, kind, n, &ready, &stop))
    };
    ready.wait();
    let before = tlb_shootdowns(&cpus[1..]);
    std::thread::sleep(Duration::from_secs(seconds));
    let shot = tlb_shootdowns(&cpus[1..]) - before;
    stop.store(true, Ordering::Relaxed);
    let mut all = Histogram::new();
    for reader in readers {
        all.merge(&reader.join().expect("a reader ends"));
    }
    let did = looping.join().expect("the loop ends");
    println!(
        "row=get_p99 loop={} n={n} seconds={seconds} reads={} loop_did={did} tlb_shootdowns={shot} \
         p50_ns={:.1} p99_ns={:.1} p999_ns={:.1}",
        kind.name(),
        all.count(),
        all.quantile(0.50),
        all.quantile(0.99),
        all.quantile(0.999),
    );
}

fn main() {
    let n: u64 = env("INDEX_TREE_N", 10_000_000);
    let rows = std::env::var("INDEX_TREE_ROWS").unwrap_or_else(|_| "mark,map".into());
    let wants = |family: &str| rows.split(',').any(|row| row == family);
    println!("# index_tree bench: n={n}");
    if wants("mark") {
        mark_rows(n, Shape::Length(48));
    }
    if wants("map") {
        map_row(n);
    }
    println!("# done");
}
