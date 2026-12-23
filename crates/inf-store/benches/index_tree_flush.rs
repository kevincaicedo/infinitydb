#![allow(
    clippy::disallowed_methods,
    reason = "bench target: the environment sizes it, not cell code"
)]
//! `FLUSHDB` of an index of `INDEX_TREE_N` entries: what the command asks
//! of the allocator, and the ticks that give the tree's backing back.
//!
//! One `row=flush`: the allocator calls and the bytes freed inside the
//! flush, beside those of a keyspace whose tree is empty (the record
//! table's own); `idx_tree_bytes` beside what a counting allocator saw the
//! fill keep, before and after, so a spare that is not counted is seen; the
//! ticks and the allocations they freed; and what is left beside a tree
//! that never grew past a leaf.
//!
//! Run: `cargo bench -p inf-store --bench index_tree_flush`

use inf_alloc::CountingAllocator;
use inf_doc::path::compile;
use inf_foundation::time::Nanos;
use inf_store::{
    IndexId, IndexKeyType, IndexSpec, IndexState, Keyspace, NsId, PkRef, StoreConfig, TrimAllowance,
};

mod corpus;

use corpus::{Shape, mix};

#[global_allocator]
static ALLOC: CountingAllocator = CountingAllocator::new();

const NS: NsId = NsId(0);
const INDEX: IndexId = IndexId(1);
const NOW: Nanos = Nanos(1_000_000_000);
/// Entries of a tree that uses one chunk of each pool and of the heap.
const ONE_CHUNK_ENTRIES: u64 = 33;

fn held_bytes() -> i128 {
    i128::from(ALLOC.thread_bytes()) - i128::from(ALLOC.thread_freed_bytes())
}

fn indexed(entries: u64) -> Keyspace {
    let mut keyspace = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    keyspace
        .idx_create(IndexSpec {
            id: INDEX,
            generation: 1,
            ns: NS,
            name: b"idx-1".to_vec(),
            program: compile(b"$.name").expect("valid path").as_bytes().to_vec(),
            key_type: IndexKeyType::Utf8,
            state: IndexState::Declared,
        })
        .expect("declare");
    keyspace.db_mut(0);
    fill(&mut keyspace, entries);
    keyspace
}

fn fill(keyspace: &mut Keyspace, entries: u64) {
    let (shape, mut key) = (Shape::Length(48), Vec::new());
    for i in 0..entries {
        shape.key(i, &mut key);
        let at = PkRef::from_key_hash(mix(i ^ 0xBEEF_0006));
        assert_eq!(keyspace.idx_tree_insert(NS, INDEX, &key, at), Some(Ok(true)));
    }
}

/// Allocator calls and freed bytes of one flush.
fn flush(keyspace: &mut Keyspace) -> (u64, u64) {
    let before = (ALLOC.thread_allocations(), ALLOC.thread_freed_bytes());
    keyspace.flush_ns(NS, NOW);
    (ALLOC.thread_allocations() - before.0, ALLOC.thread_freed_bytes() - before.1)
}

fn main() {
    let value = std::env::var("INDEX_TREE_N").ok();
    let n: u64 = value.and_then(|value| value.parse().ok()).unwrap_or(10_000_000);
    println!("# index_tree_flush bench: n={n}");
    let bare = flush(&mut indexed(0));
    let mut keyspace = indexed(0);
    let before = held_bytes();
    fill(&mut keyspace, n);
    let counted = held_bytes() - before;
    let full = keyspace.report().idx_tree_bytes;
    let started = keyspace.idx_backing();
    let took = flush(&mut keyspace);
    let dropped = keyspace.idx_backing().tree_unsliced_drops - started.tree_unsliced_drops;
    let emptied = keyspace.report().idx_tree_bytes;
    let before = held_bytes();
    let mut ticks = 0u64;
    while keyspace.idx_trim_tick(u32::MAX, &mut TrimAllowance::tick()) > 0 {
        ticks += 1;
    }
    let returned = before - held_bytes();
    let trimmed = keyspace.idx_backing().trim_allocations - started.trim_allocations;
    let left = keyspace.report().idx_tree_bytes;
    let kept = indexed(ONE_CHUNK_ENTRIES).report().idx_tree_bytes;
    println!(
        "row=flush n={n} alloc_calls={} bare_alloc_calls={} freed_bytes={} bare_freed_bytes={} \
         unsliced_drops={dropped} tree_bytes={full} counted_bytes={counted} \
         tree_bytes_flushed={emptied} ticks={ticks} trim_allocations={trimmed} \
         returned_bytes={returned} tree_bytes_left={left} kept_bytes={kept}",
        took.0, bare.0, took.1, bare.1
    );
    println!("# done");
}
