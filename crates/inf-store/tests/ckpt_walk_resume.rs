#![allow(
    clippy::disallowed_types,
    reason = "test target: std containers in test code, outside cell code (ADR-0163 D2)"
)]
//! ADR-0117 D2 (review of 2026-08-30, F-L03-02): the checkpoint walk's
//! in-chain resume. A refused image stops the walk *before* that entry;
//! the next slice re-enters the home group at exactly it — no miss, no
//! duplicate on a quiescent index, and the at-least-once contract under
//! interleaved churn (doublings, tombstone recycles, deletes) exactly as
//! `scan_guarantee.rs` proves for the group-only cursor.

use std::collections::{BTreeSet, HashMap};

use inf_foundation::time::Nanos;
use inf_store::{
    AddressSpaceConfig, CheckpointImage, DemotionConfig, InstanceIssuer, KeyHasher, Keyspace,
    LogicalAddr, NsId, NsMode, NsSpec, SetOptions, StoreConfig, TieredTable, WalkCursor,
};

const NOW: Nanos = Nanos(1_000_000);

fn xorshift(x: &mut u64) -> u64 {
    *x ^= *x << 13;
    *x ^= *x >> 7;
    *x ^= *x << 17;
    *x
}

/// One walk over a quiescent store with every `refuse_every`-th emission
/// refused once: the emitted sequence names every key exactly once, and
/// the first emission after each refusal is the refused key.
fn walk_refusing(store: &mut inf_store::StoreMut<'_>, refuse_every: u64) -> Vec<Vec<u8>> {
    let mut cursor = WalkCursor::START;
    let mut emitted: Vec<Vec<u8>> = Vec::new();
    let mut calls = 0u64;
    let mut refused: Option<Vec<u8>> = None;
    loop {
        let mut first_this_call: Option<Vec<u8>> = None;
        let mut just_refused: Option<Vec<u8>> = None;
        let done = store.scan_checkpoint_images_bounded(&mut cursor, 32, NOW, |key, _img, _| {
            calls += 1;
            if first_this_call.is_none() {
                first_this_call = Some(key.to_vec());
            }
            if just_refused.is_none() && calls.is_multiple_of(refuse_every) {
                just_refused = Some(key.to_vec());
                return false;
            }
            emitted.push(key.to_vec());
            true
        });
        if let Some(want) = refused.take() {
            assert_eq!(first_this_call.as_deref(), Some(want.as_slice()), "resume at the refusal");
        }
        if let Some(key) = just_refused {
            assert!(cursor.chain.is_some(), "a refusal leaves an in-chain resume");
            refused = Some(key);
        }
        if done {
            assert_eq!(cursor, WalkCursor::START);
            return emitted;
        }
    }
}

#[test]
fn a_refusal_resumes_at_the_refused_entry_with_no_miss_and_no_duplicate() {
    let mut keyspace_store = inf_store::Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    let mut store = keyspace_store.db_mut(0);
    let keys: BTreeSet<Vec<u8>> = (0..3000u32).map(|i| format!("k:{i:05}").into_bytes()).collect();
    for key in &keys {
        store.set(key, b"v", SetOptions::default(), NOW).expect("set");
    }
    for refuse_every in [2u64, 3, 7, 50] {
        let emitted = walk_refusing(&mut store, refuse_every);
        assert_eq!(
            emitted.len(),
            keys.len(),
            "every key exactly once (refuse every {refuse_every})"
        );
        let set: BTreeSet<Vec<u8>> = emitted.iter().cloned().collect();
        assert_eq!(set, keys);
    }
}

/// The at-least-once contract with refusals *and* churn between slices:
/// inserts that double the table, insert/delete cycles that recycle it
/// at the same size, deletes of pre-existing keys ahead of and behind
/// the resume. Every key present for the whole walk is emitted.
#[test]
fn persistent_keys_survive_refusals_under_interleaved_churn() {
    let rounds = if cfg!(miri) { 2 } else { 24 };
    let mut x: u64 = 0x1DEA_0117;
    for round in 0..rounds {
        let mut keyspace_store = inf_store::Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let mut store = keyspace_store.db_mut(0);
        let persistent: Vec<Vec<u8>> = (0..200 + xorshift(&mut x) % 400)
            .map(|i| format!("p:{round}:{i}").into_bytes())
            .collect();
        for key in &persistent {
            store.set(key, b"v", SetOptions::default(), NOW).expect("set");
        }
        let mut churn: Vec<Vec<u8>> = Vec::new();
        for i in 0..xorshift(&mut x) % 300 {
            let key = format!("c:{round}:{i}").into_bytes();
            store.set(&key, b"v", SetOptions::default(), NOW).expect("set");
            churn.push(key);
        }
        let mut next_churn = churn.len() as u64;
        let mut seen: HashMap<Vec<u8>, u32> = HashMap::new();
        let mut cursor = WalkCursor::START;
        let mut guard = 0u32;
        loop {
            let refuse_at = xorshift(&mut x) % 6;
            let mut n = 0u64;
            let done = store.scan_checkpoint_images_bounded(&mut cursor, 16, NOW, |key, img, _| {
                assert!(matches!(img, CheckpointImage::String(b"v")));
                if n == refuse_at {
                    return false;
                }
                n += 1;
                *seen.entry(key.to_vec()).or_default() += 1;
                true
            });
            if done {
                break;
            }
            guard += 1;
            assert!(guard < 100_000, "the walk must terminate");
            match xorshift(&mut x) % 4 {
                0 => {
                    // A burst that forces a doubling.
                    for _ in 0..xorshift(&mut x) % 128 {
                        let key = format!("c:{round}:{next_churn}").into_bytes();
                        next_churn += 1;
                        store.set(&key, b"v", SetOptions::default(), NOW).expect("set");
                        churn.push(key);
                    }
                }
                1 => {
                    // Insert/delete cycles: tombstones pile up until a
                    // same-size recycle rebuilds the table.
                    for _ in 0..xorshift(&mut x) % 96 {
                        let key = format!("c:{round}:{next_churn}").into_bytes();
                        next_churn += 1;
                        store.set(&key, b"v", SetOptions::default(), NOW).expect("set");
                        store.del(&key, NOW);
                    }
                }
                _ => {
                    // Deletes of pre-existing churn keys, wherever they sit.
                    for _ in 0..xorshift(&mut x) % 8 {
                        if churn.is_empty() {
                            break;
                        }
                        let at = (xorshift(&mut x) % churn.len() as u64) as usize;
                        let key = churn.swap_remove(at);
                        store.del(&key, NOW);
                    }
                }
            }
        }
        for key in &persistent {
            assert!(seen.contains_key(key), "round {round}: persistent key {key:?} never emitted");
        }
    }
}

/// The tiered walk's image half resumes the same way (pass 1 of the
/// hybrid walk, ADR-0057 D1): with nothing flushed every entry images,
/// refusals stop before the entry and the next slice re-enters at it.
#[test]
fn the_tiered_image_walk_resumes_at_the_refused_entry() {
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    let demote = DemotionConfig::for_budget(1 << 20, 4 << 10);
    let space = AddressSpaceConfig {
        reserve_bytes: demote.ring_reserve_bytes().expect("valid budget"),
        page_bytes: 4 << 10,
        life_origin: LogicalAddr::ZERO,
    };
    let hasher = KeyHasher::default();
    let mut table =
        TieredTable::new(space, demote, 2048, hasher, &census, &mut InstanceIssuer::new())
            .expect("ring");
    let keys: BTreeSet<Vec<u8>> = (0..1200u32).map(|i| format!("t:{i:04}").into_bytes()).collect();
    for key in &keys {
        table.insert(key, b"value", hasher.hash(key)).expect("fits");
    }
    table.begin_ckpt_walk(1);
    let mut cursor = WalkCursor::START;
    let mut emitted: Vec<Vec<u8>> = Vec::new();
    let mut calls = 0u64;
    let mut refused: Option<Vec<u8>> = None;
    loop {
        let mut first: Option<Vec<u8>> = None;
        let mut just_refused: Option<Vec<u8>> = None;
        let done = table.ckpt_walk_slice_bounded(
            &mut cursor,
            64,
            |_, _| panic!("nothing is flushed: no entry sits below the watermark"),
            |parts| {
                calls += 1;
                if first.is_none() {
                    first = Some(parts.key.to_vec());
                }
                if just_refused.is_none() && calls.is_multiple_of(5) {
                    just_refused = Some(parts.key.to_vec());
                    return false;
                }
                emitted.push(parts.key.to_vec());
                true
            },
        );
        if let Some(want) = refused.take() {
            assert_eq!(first.as_deref(), Some(want.as_slice()), "resume at the refusal");
        }
        refused = just_refused;
        if done {
            break;
        }
    }
    table.end_ckpt_walk();
    assert_eq!(emitted.len(), keys.len(), "every entry exactly once");
    assert_eq!(emitted.into_iter().collect::<BTreeSet<_>>(), keys);
}

/// A tiered table of a 1 MiB budget.
fn small_tiered_table() -> TieredTable {
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    let demote = DemotionConfig::for_budget(1 << 20, 4 << 10);
    let space = AddressSpaceConfig {
        reserve_bytes: demote.ring_reserve_bytes().expect("valid budget"),
        page_bytes: 4 << 10,
        life_origin: LogicalAddr::ZERO,
    };
    let (hasher, mut ids) = (KeyHasher::default(), InstanceIssuer::new());
    TieredTable::new(space, demote, 64, hasher, &census, &mut ids).expect("ring")
}

/// Inserts the key `name:n`, and answers it and its address.
fn insert(table: &mut TieredTable, name: &str, n: u32) -> (Vec<u8>, LogicalAddr) {
    let key = format!("{name}:{n:04}").into_bytes();
    let at = table.insert(&key, b"value", table.hash_key(&key)).expect("fits");
    (key, at)
}

/// The index doubles under a tiered walk, in each pass, while entries are
/// written: the names are those of a still index, and an entry written after
/// the begin has none in either pass (ADR-0260 D3).
#[test]
fn the_tiered_walk_names_nothing_late_across_doublings() {
    let mut table = small_tiered_table();
    let stood: Vec<_> = (0..200).map(|n| insert(&mut table, "stood", n)).collect();
    // Half of them are flushed, so both passes have names to give.
    let watermark = stood[100].1;
    table.space_mut().advance_ro_boundary(watermark);
    table.space_mut().advance_flushed(watermark);
    table.begin_ckpt_walk(1);
    let groups = table.index_group_count();
    let mut late = 0;
    let (mut refs, mut images) = (Vec::new(), Vec::new());
    for pass in 0..2 {
        let mut cursor = 0u64;
        loop {
            let (mut named, mut imaged) = (Vec::new(), Vec::new());
            cursor = table.ckpt_walk_slice(
                cursor,
                16,
                |_, at| named.push(at),
                |parts| imaged.push(parts.key.to_vec()),
            );
            if pass == 0 {
                refs.append(&mut named);
            } else {
                images.append(&mut imaged);
            }
            if cursor == 0 {
                break;
            }
            for _ in 0..40 {
                insert(&mut table, "late", late);
                late += 1;
            }
        }
    }
    table.end_ckpt_walk();
    let refs: BTreeSet<LogicalAddr> = refs.into_iter().collect();
    let images: BTreeSet<Vec<u8>> = images.into_iter().collect();
    assert_eq!(refs, stood[..100].iter().map(|(_, at)| *at).collect(), "below the watermark");
    let held = stood[100..].iter().map(|(key, _)| key.clone()).collect();
    assert_eq!(images, held, "from the watermark to the cut, and nothing late");
    assert!(table.index_group_count() >= 4 * groups, "VACUOUS: the index did not double twice");
}

/// A slice's count bounds the entries it visits, those the walk leaves out
/// with them: a table written whole under its walk is walked in as many slices
/// as one that stood, so no turn of its cell runs over all of it.
#[test]
fn a_slice_counts_the_entries_its_walk_leaves_out() {
    const ENTRIES: u32 = 4000;
    const COUNT: u32 = 16;
    let slices_of = |late: bool| {
        let mut table = small_tiered_table();
        if late {
            table.begin_ckpt_walk(1);
        }
        for n in 0..ENTRIES {
            insert(&mut table, "key", n);
        }
        if !late {
            table.begin_ckpt_walk(1);
        }
        let (mut slices, mut named) = (0u32, 0u32);
        let mut cursor = 0u64;
        loop {
            cursor = table.ckpt_walk_slice(cursor, COUNT as usize, |_, _| {}, |_| named += 1);
            slices += 1;
            if cursor == 0 {
                return (slices, named);
            }
        }
    };
    let (stood, late) = (slices_of(false), slices_of(true));
    assert_eq!((stood.1, late.1), (ENTRIES, 0), "every entry is named, and none");
    assert_eq!(late.0, stood.0, "the entries left out are not counted");
}

/// A group that holds no entry is a visit, so a slice over an index whose
/// entries are gone ends at its count, not at the index's end.
#[test]
fn a_slice_counts_the_groups_that_hold_no_entry() {
    const COUNT: usize = 16;
    let mut table = small_tiered_table();
    let stood: Vec<_> = (0..4000).map(|n| insert(&mut table, "key", n)).collect();
    for (key, at) in &stood {
        let len = table.record(*at).encoded_len;
        table.delete(table.hash_key(key), *at, len);
    }
    table.begin_ckpt_walk(1);
    let (mut slices, mut cursor) = (0, 0u64);
    loop {
        cursor = table.ckpt_walk_slice(cursor, COUNT, |_, _| {}, |_| panic!("no entry is left"));
        slices += 1;
        if cursor == 0 {
            break;
        }
    }
    assert_eq!(slices, table.index_group_count() / COUNT, "slices over the emptied groups");
}

/// Cuts a walk inside the first home group's chain.
fn cut_in_the_first_group(store: &mut inf_store::StoreMut<'_>) -> WalkCursor {
    let mut cursor = WalkCursor::START;
    let mut taken = 0;
    let done = store.scan_checkpoint_images_bounded(&mut cursor, usize::MAX, NOW, |_, _, _| {
        taken += 1;
        taken <= 3
    });
    assert!(!done && cursor.group == 0, "engagement: the cut is in the first group: {cursor:?}");
    assert!(cursor.chain.is_some(), "engagement: a refusal leaves an in-chain resume");
    cursor
}

fn fill(store: &mut inf_store::StoreMut<'_>, round: u32) -> BTreeSet<Vec<u8>> {
    let keys: BTreeSet<Vec<u8>> = (0..60u32).map(|i| format!("{round}:{i}").into_bytes()).collect();
    for key in &keys {
        store.set(key, b"v", SetOptions::default(), NOW).expect("set");
    }
    keys
}

/// The rest of a walk over a store refilled after its table was replaced: it
/// restarts its group, so it names every key of the new table.
fn the_rest_is_the_new_table(
    site: &str,
    store: &mut inf_store::StoreMut<'_>,
    mut cursor: WalkCursor,
    round: u32,
) {
    let keys = fill(store, round);
    let mut walked = BTreeSet::new();
    while !store.scan_checkpoint_images_bounded(&mut cursor, 32, NOW, |key, _, _| {
        walked.insert(key.to_vec())
    }) {}
    assert_eq!(walked, keys, "{site}, round {round}: every key of the new table");
}

fn one_chain_a_group() -> StoreConfig {
    StoreConfig { initial_keys: 64, ..StoreConfig::default() }
}

/// A position cut in a record table is void in the table that takes its
/// place (ADR-0213 D3), at every site that replaces one and each time it
/// does.
#[test]
fn a_position_is_void_in_the_table_that_replaces_its_own() {
    // Both sites run through the keyspace, so the cell's one issuer stamps
    // the table that replaces the cut one (ADR-0213 D1).
    const NS: NsId = NsId(16);
    type Replace = fn(&mut Keyspace);
    let sites: [(&str, Replace); 2] = [
        ("flush", |ks| ks.flush_ns(NS, NOW)),
        ("reserve_keys", |ks| {
            let mut store = ks.ns_store_mut(NS).expect("registered");
            for key in walk_refusing(&mut store, u64::MAX) {
                assert!(store.del(&key, NOW));
            }
            ks.reserve_ns(NS, 100);
        }),
    ];
    for (site, replace) in sites {
        let mut ks = Keyspace::new(
            one_chain_a_group(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
        ks.ns_create(memory_spec(NS), &census).expect("create");
        fill(&mut ks.ns_store_mut(NS).expect("registered"), 0);
        for round in 1..4 {
            let cursor = cut_in_the_first_group(&mut ks.ns_store_mut(NS).expect("registered"));
            replace(&mut ks);
            let mut store = ks.ns_store_mut(NS).expect("registered");
            the_rest_is_the_new_table(site, &mut store, cursor, round);
        }
    }
}

fn memory_spec(id: NsId) -> NsSpec {
    NsSpec {
        id,
        name: b"cache".to_vec(),
        mode: NsMode::Memory,
        fsync: None,
        policy: None,
        maxmemory: None,
        tier: None,
        path_entries_max: None,
    }
}

#[test]
fn a_position_is_void_in_the_table_a_keyspace_replaces() {
    type Replace = fn(&mut Keyspace, NsId);
    let sites: [(&str, Replace); 2] =
        [("FLUSHDB", |ks, ns| ks.flush_ns(ns, NOW)), ("FLUSHALL", |ks, _| ks.flush_all(NOW))];
    for (site, replace) in sites {
        for ns in [NsId(0), NsId(16)] {
            let mut ks = Keyspace::new(
                one_chain_a_group(),
                &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
            );
            let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
            ks.ns_create(memory_spec(NsId(16)), &census).expect("create");
            fn store(ks: &mut Keyspace, ns: NsId) -> inf_store::StoreMut<'_> {
                if ns.0 < 16 { ks.db_mut(0) } else { ks.ns_store_mut(ns).expect("registered") }
            }
            fill(&mut store(&mut ks, ns), 0);
            for round in 1..4 {
                let cursor = cut_in_the_first_group(&mut store(&mut ks, ns));
                replace(&mut ks, ns);
                the_rest_is_the_new_table(site, &mut store(&mut ks, ns), cursor, round);
            }
        }
    }
}

/// A slice ends with the group whose entries reach its count, not one later.
#[test]
fn a_slice_ends_at_the_group_that_reaches_its_count() {
    let mut table = small_tiered_table();
    for n in 0..400 {
        insert(&mut table, "key", n);
    }
    table.begin_ckpt_walk(1);
    let first = |count: usize| {
        let mut named = 0;
        (table.ckpt_walk_slice(0, count, |_, _| {}, |_| named += 1), named)
    };
    let (next, held) = first(1);
    assert!(held > 1, "VACUOUS: the first group holds {held}");
    assert_eq!(first(held), (next, held), "its count reached, a slice walked on");
}
