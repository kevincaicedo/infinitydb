//! Review of 2026-08-30 — the ring-invariant class (H0 / F-L06-01 /
//! F-L06-05, ADR-0102): ADR-0052 D1's `R ≥ 2 × RECORD_INLINE_MAX` and
//! the four-page ring floor are enforced typed — at the `TierSpec` range
//! gauntlet for operators and structurally inside `TieredTable` for
//! every caller — never by `AddressSpace`'s release asserts, which are
//! reachable from a client `MEM-BUDGET` / `SET` today.
//!
//! Falsifiers (each run red on `5f22be3` with the review's signature):
//! - `inline_record_above_half_ring_refuses_typed` — the pre-fix panic
//!   `allocation exceeds half the ring` in `AddressSpace::alloc`
//!   (F-L06-01: a 5 MiB value under the 16 MiB default threshold in an
//!   8 MiB ring);
//! - `blob_stall_probe_never_sizes_from_the_value` — the same assert in
//!   `AddressSpace::stall_target` (F-L06-05: the blob path handed the
//!   value, not the 24-byte reference, to the stall probe);
//! - `sub_floor_budget_refuses_at_the_spec_gauntlet` — the pre-fix panic
//!   `ring smaller than four pages` in `AddressSpace::new` (H0:
//!   `MEM-BUDGET 1mb`);
//! - `default_blob_threshold_derives_from_the_ring` — the pre-fix default
//!   (16 MiB regardless of the ring) is exactly what let F-L06-01 in.

// nextest-stall-default: the store sits below the server plane, which alone
// arms the tail stall (ADR-0053 D4): no write here waits on it.

use inf_alloc::REGION_PAGE_BYTES;
use inf_log::{FsyncClass, NsId};
use inf_store::{
    AddressSpaceConfig, BlobConfig, DemotionConfig, InstanceIssuer, KeyHasher, Keyspace,
    LogicalAddr, MAX_KEY_LEN, NsError, NsMode, NsSpec, OpError, RecordLenMax, StoreConfig,
    TierSpec, TieredTable,
};
use proptest::prelude::*;

/// An 8 MiB ring: `MEM-BUDGET 4mb` + the 1 MiB default slice, the
/// smallest ring the lane's scenario named (`ring / 2` = 4 MiB).
fn eight_mib_ring() -> TieredTable {
    let demote = DemotionConfig::for_budget(4 << 20, REGION_PAGE_BYTES as u64);
    let table = table_of(demote);
    assert_eq!(table.space().ring_bytes(), 8 << 20, "next_pow2(4 MiB + 1 MiB)");
    table
}

/// A table over the ring `demote` derives.
fn table_of(demote: DemotionConfig) -> TieredTable {
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    let reserve_bytes = demote.ring_reserve_bytes().expect("valid budget");
    TieredTable::new(
        AddressSpaceConfig {
            reserve_bytes,
            page_bytes: REGION_PAGE_BYTES,
            life_origin: LogicalAddr::ZERO,
        },
        demote,
        64,
        KeyHasher::default(),
        &census,
        &mut InstanceIssuer::new(),
    )
    .expect("ring")
}

fn tiered_spec(id: u32, name: &[u8], tier: TierSpec) -> NsSpec {
    NsSpec {
        id: NsId(id),
        name: name.to_vec(),
        mode: NsMode::Durable,
        fsync: Some(FsyncClass::Everysec),
        policy: None,
        maxmemory: None,
        tier: Some(tier),
        path_entries_max: None,
    }
}

/// F-L06-01: a value between `ring / 2` and the blob threshold was
/// routed inline and tripped `alloc`'s release assert. The store now
/// clamps its effective threshold to the ring's inline bound (so the
/// plane routes such a value out of line) and, independently, refuses
/// an over-bound inline record typed — two enforcement points for one
/// invariant (INFINITY_STYLE: pair assertions across a boundary).
#[test]
fn inline_record_above_half_ring_refuses_typed() {
    let mut table = eight_mib_ring();
    let inline_max = usize::try_from(table.record_len_max().bytes()).expect("fits");
    assert_eq!(inline_max, 4 << 20, "half the ring");
    // The structural clamp: the effective threshold never lets the
    // largest inline record (header + 255-byte key + value) exceed
    // `ring / 2`, whatever the registered spec says.
    let threshold = table.blob_config().threshold_bytes as usize;
    assert!(
        TieredTable::RECORD_HEADER_LEN + MAX_KEY_LEN + threshold - 1 <= inline_max,
        "effective threshold {threshold} admits an inline record above {inline_max}"
    );
    // The typed refusal: pre-fix this call panicked inside `alloc`.
    let value = vec![0u8; 5 << 20];
    let hash = table.hash_key(b"big");
    assert!(
        matches!(table.insert(b"big", &value, hash), Err(OpError::TooLarge)),
        "an over-bound inline record refuses typed, never panics"
    );
    assert_eq!(table.len(), 0, "the refusal mutated nothing");
}

/// F-L06-05: the blob path's refusal handler sized its stall probe
/// from the out-of-line value (up to 1 GiB) instead of the 24-byte
/// reference record — a release assert above `ring / 2`, a wrong wait
/// target below it. The probe now has an extent arm sized from the
/// reference, and the inline probe answers an over-bound length with
/// `None` (no watermark progress can ever fit it) instead of aborting.
#[test]
fn blob_stall_probe_never_sizes_from_the_value() {
    let mut table = eight_mib_ring();
    let value = vec![0u8; 5 << 20];
    // Pre-fix: `assert!(len <= ring / 2)` in `stall_target`.
    assert_eq!(table.write_stall_target(b"big", &value), None, "over-bound: nothing can help");
    // The extent arm probes the reference record's length — it never
    // sees the value, so it is total over every legal blob size.
    assert_eq!(table.extent_stall_target(b"big"), None, "the space has room: fits now");
    assert!(matches!(table.ask_extent(b"big", 5 << 20, None), Ok(())), "and is not refused");
    // Drive the window to refusal (no MAINTAIN drains it here), then the
    // extent arm names a real wait key — the F-L06-05 "wrong target"
    // half: the reference record's target, not a 5 MiB value's.
    let chunk = vec![7u8; 3 << 10];
    let mut id = 0u64;
    let refused = loop {
        let key = format!("fill:{id:06}").into_bytes();
        let hash = table.hash_key(&key);
        match table.insert(&key, &chunk, hash) {
            Ok(_) => id += 1,
            Err(OpError::OutOfMemory) => break id,
            Err(e) => panic!("unexpected refusal {e:?}"),
        }
        assert!(id < 100_000, "the window never bound");
    };
    assert!(refused > 0, "the fill placed records before refusing");
    // The extent probe is the inline probe of a 24-byte value: same
    // record length, same answer — whichever it is at this tail.
    let reference = [0u8; inf_store::EXTENT_REF_LEN];
    assert_eq!(table.extent_stall_target(b"big"), table.write_stall_target(b"big", &reference));
    // A 3 KiB refusal leaves page room for a 50-byte record; pack the
    // tail with tiny records until even the reference record is refused,
    // then the probe names real watermark progress and counts the stall.
    let tiny = [1u8; 8];
    let mut id = 0u64;
    loop {
        let key = format!("tiny:{id:07}").into_bytes();
        let hash = table.hash_key(&key);
        match table.insert(&key, &tiny, hash) {
            Ok(_) => id += 1,
            Err(OpError::OutOfMemory) => break,
            Err(e) => panic!("unexpected refusal {e:?}"),
        }
        assert!(id < 2_000_000, "the window never bound for tiny records");
    }
    let stalls_before = table.space().counters().tail_alloc_stalls;
    let target = table.extent_stall_target(b"big").expect("a flushed-watermark target");
    assert!(target.to_raw() > 0, "the target names watermark progress");
    assert_eq!(table.space().counters().tail_alloc_stalls, stalls_before + 1, "the stall counted");
    // Asked ahead of its extent, the reference is refused as its placement is.
    assert!(matches!(table.ask_extent(b"big", 5 << 20, None), Err(OpError::OutOfMemory)));
}

/// H0: `INF.NS CREATE … MEM-BUDGET 1mb` reached `AddressSpace::new`'s
/// release assert (`ring smaller than four pages`) before any typed
/// check — the guarded range was simply wrong (`2mb` refused typed,
/// `1mb` killed the node). The floor is now a `TierSpec::validate`
/// rule, so the registry refuses it typed and the constructor's assert
/// is a genuine internal invariant again.
#[test]
fn sub_floor_budget_refuses_at_the_spec_gauntlet() {
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    for (budget, what) in
        [(64u64 << 10, "64kb"), (256 << 10, "256kb"), (1 << 20, "1mb"), (2 << 20, "2mb")]
    {
        let spec = TierSpec::for_budget(budget);
        let err = spec.validate().expect_err(what);
        assert!(err.contains("MEM-BUDGET + MAINTAIN-SLICE"), "{what}: {err}");
        // Pre-fix: `ns_create` panicked here for 64kb..=1mb.
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        assert!(
            matches!(
                ks.ns_create(tiered_spec(16, b"tiny", spec), &census),
                Err(NsError::InvalidTierConfig(_))
            ),
            "{what}: the registry refuses typed"
        );
        assert_eq!(ks.ns_iter().count(), 0, "{what}: nothing registered");
    }
    // 3mb is the smallest legal budget at the default slice (window =
    // 3 MiB + 1 MiB = four commit pages).
    let spec = TierSpec::for_budget(3 << 20);
    assert!(spec.validate().is_ok());
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    ks.ns_create(tiered_spec(16, b"small", spec), &census).expect("the floor budget materializes");
}

/// ADR-0102 D2: the default `BLOB-THRESHOLD` is a function of the ring
/// — a quarter of it, ceilinged at the u24 inline bound — so a
/// namespace created with `MEM-BUDGET` alone can never admit an inline
/// record the ring cannot hold; an explicit threshold above the ring's
/// inline bound is refused at the gauntlet.
#[test]
fn default_blob_threshold_derives_from_the_ring() {
    let small = TierSpec::for_budget(4 << 20); // ring 8 MiB
    assert_eq!(small.blob_threshold_bytes, 2 << 20, "ring / 4");
    assert!(small.validate().is_ok());
    let big = TierSpec::for_budget(64 << 20); // ring 128 MiB
    assert_eq!(big.blob_threshold_bytes, 1 << 24, "ceilinged at the u24 inline bound");
    let explicit = TierSpec { blob_threshold_bytes: 1 << 24, ..TierSpec::for_budget(4 << 20) };
    let err = explicit.validate().expect_err("16 MiB threshold in an 8 MiB ring");
    assert!(err.contains("BLOB-THRESHOLD"), "{err}");
    // The bound itself: the largest inline record fits half the ring.
    let cap = TierSpec::blob_threshold_max(8 << 20);
    assert_eq!(TieredTable::RECORD_HEADER_LEN + MAX_KEY_LEN + cap as usize - 1, 4 << 20);
    assert!(TierSpec { blob_threshold_bytes: cap, ..small }.validate().is_ok());
    assert!(TierSpec { blob_threshold_bytes: cap + 1, ..small }.validate().is_err());
}

/// ADR-0102 D3: a catalog written before the rule (a small budget with
/// the old 16 MiB default) boots — the threshold normalizes to the
/// ring's inline bound at seed time, counted, never a refused boot and
/// never a silent panic on the first large value.
#[test]
fn legacy_catalog_threshold_normalizes_at_seed() {
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    let mut source = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    source
        .ns_create(tiered_spec(16, b"legacy", TierSpec::for_budget(4 << 20)), &census)
        .expect("create");
    let mut catalog = source.export_catalog(17).with_index(inf_store::IndexCatalog::default());
    // Forge the pre-rule shape: the registry never admits it, so write
    // the entry directly.
    catalog.entries[0].tier.as_mut().expect("tiered").blob_threshold_bytes = 1 << 24;
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    ks.seed_catalog(&catalog, &census).expect("a legacy catalog boots");
    let seeded = ks.ns_get(b"legacy").expect("seeded").tier.expect("tiered");
    assert_eq!(seeded.blob_threshold_bytes, TierSpec::blob_threshold_max(8 << 20));
    assert_eq!(ks.seed_normalized_thresholds(), 1, "counted, never silent");
    let table = ks.tiered_store(NsId(16)).expect("materialized");
    assert_eq!(table.blob_config().threshold_bytes, seeded.blob_threshold_bytes);
}

/// The least and the greatest `MAINTAIN-SLICE`, and the least window.
const SLICE_MIN: u64 = 64 << 10;
const SLICE_MAX: u64 = 64 << 20;
const WINDOW_MIN: u64 = 4 << 20;

/// A spec the gauntlet passes: the two settings that derive the bound, the
/// budget below, at and above each power of two as often as elsewhere, and
/// every fraction, which derives nothing.
fn legal_spec() -> impl Strategy<Value = TierSpec> {
    let budget = prop_oneof![
        1u64..=(600 << 20),
        ((0u32..=29), -2i64..=2)
            .prop_map(|(shift, off)| (1u64 << shift).saturating_add_signed(off)),
    ];
    let slice = prop_oneof![
        Just(SLICE_MIN),
        Just(SLICE_MAX),
        SLICE_MIN..=SLICE_MAX,
        (16u32..=26).prop_map(|shift| 1u64 << shift),
    ];
    let permille = prop_oneof![Just(1u32), Just(999), 1u32..=999];
    // The least window: four pages, the budget what the slice leaves of them.
    let least = (1u64..=WINDOW_MIN - SLICE_MIN).prop_map(|budget| (budget, WINDOW_MIN - budget));
    (prop_oneof![4 => (budget, slice), 1 => least], permille)
        .prop_map(|((budget, maintain_slice_bytes), mutable_permille)| {
            let spec = TierSpec::for_budget(budget);
            TierSpec { maintain_slice_bytes, mutable_permille, ..spec }
                .with_default_blob_threshold()
        })
        .prop_filter("the gauntlet passes it", |spec| spec.validate().is_ok())
}

/// ADR-0257 D1: a write asks the bound of the settings in force, and not of
/// the ring that this life reserved under a larger budget. A value which half
/// the ring still holds is refused by its length, waits for no room, and goes
/// out of line once the threshold is given again.
#[test]
fn a_write_under_a_lowered_budget_asks_the_lowered_bound() {
    let page = REGION_PAGE_BYTES as u64;
    let mut table = table_of(DemotionConfig::for_budget(15 << 20, page));
    table.set_blob_config(BlobConfig { threshold_bytes: 7 << 20, ..table.blob_config() });
    let value = vec![7u8; 5 << 19];
    let hash = |key: &[u8]| KeyHasher::default().hash(key);
    assert!(table.insert(b"before", &value, hash(b"before")).is_ok(), "half of 16 MiB holds it");

    table.set_demotion(DemotionConfig::for_budget(3 << 20, page)).expect("inside the ring");
    assert_eq!((table.space().ring_bytes(), table.record_len_max().bytes()), (16 << 20, 2 << 20));
    let refused = table.insert(b"after", &value, hash(b"after"));
    assert!(matches!(refused, Err(OpError::TooLarge)), "{refused:?}");
    assert_eq!(table.write_stall_target(b"after", &value), None, "no progress makes room for it");
    assert!(table.room_for(2 << 20).is_some() && table.room_for((2 << 20) + 1).is_none());
    table.set_blob_config(table.blob_config());
    assert_eq!(table.blob_config().threshold_bytes, TierSpec::blob_threshold_max(4 << 20));
}

/// ADR-0255 A2: settings make a record long for a command that kept an older
/// threshold where the tail refuses its length and the threshold in force gives
/// its value an extent. A command that reads its terms again is so judged once.
#[test]
fn a_kept_threshold_is_overtaken_where_the_tail_refuses_the_record() {
    let page = REGION_PAGE_BYTES as u64;
    let mut table = table_of(DemotionConfig::for_budget(15 << 20, page));
    table.set_blob_config(BlobConfig { threshold_bytes: 7 << 20, ..table.blob_config() });
    let kept = table.blob_config().threshold();
    let long = vec![7u8; 5 << 19];
    assert!(!table.made_long(kept, b"k", &long), "under the settings it was judged by");

    table.set_demotion(DemotionConfig::for_budget(3 << 20, page)).expect("inside the ring");
    assert!(!table.made_long(kept, b"k", &long), "the same threshold would judge it the same");
    table.set_blob_config(BlobConfig { threshold_bytes: 1 << 20, ..table.blob_config() });
    assert!(table.made_long(kept, b"k", &long));
    let in_force = table.blob_config().threshold();
    assert!(!table.made_long(in_force, b"k", &long), "judged again, it goes to an extent");
    assert!(!table.made_long(kept, b"k", &vec![7u8; 7 << 20]), "kept, it was one already");

    // Each length about the bound, all past the threshold in force. One the
    // full ring refuses is refused for room, not for its length.
    let bound = usize::try_from(table.record_len_max().bytes()).expect("fits");
    let mut verdicts = [0; 2];
    for overhead in 0..64_u8 {
        let (key, value) = ([overhead], vec![7u8; bound - usize::from(overhead)]);
        let taken = table.insert_under(&key, &value, KeyHasher::default().hash(&key), kept);
        let refused = matches!(taken, Err(OpError::TooLarge));
        assert_eq!(table.made_long(kept, &key, &value), refused, "{} B", value.len());
        verdicts[usize::from(refused)] += 1;
    }
    assert!(verdicts.iter().all(|&met| met > 0), "VACUOUS: {verdicts:?}");
}

/// ADR-0255 A2: a command that keeps a threshold is told that its record was
/// made long exactly where the store refuses the record by its length, and once
/// it has read the threshold in force it never is again under those settings.
/// The lengths beside both bounds, with the shortest and the longest key, under
/// the greatest threshold the lowered budget takes and under a small one.
#[test]
fn a_record_is_made_long_where_the_store_refuses_it_and_once() {
    let page = REGION_PAGE_BYTES as u64;
    let lowered = DemotionConfig::for_budget(3 << 20, page);
    let bound = 2usize << 20;
    let greatest = TierSpec::blob_threshold_max(4 << 20);
    let (mut made, mut taken) = (0, 0);
    for threshold_bytes in [greatest, 1 << 20] {
        let mut table = table_of(DemotionConfig::for_budget(15 << 20, page));
        table.set_blob_config(BlobConfig { threshold_bytes: 7 << 20, ..table.blob_config() });
        let kept = table.blob_config().threshold();
        table.set_demotion(lowered).expect("inside the ring");
        table.set_blob_config(BlobConfig { threshold_bytes, ..table.blob_config() });
        let now = table.blob_config().threshold();
        for key in [vec![b'k'; 1], vec![b'k'; MAX_KEY_LEN]] {
            let longest = bound - TieredTable::RECORD_HEADER_LEN - key.len();
            let at = threshold_bytes as usize;
            for len in [at - 1, at, longest - 1, longest, longest + 1, 5 << 19] {
                let (value, hash) = (vec![7u8; len], table.hash_key(&key));
                let long = table.made_long(kept, &key, &value);
                let probe = table.insert_under(&key, &value, hash, kept);
                assert_eq!(matches!(probe, Err(OpError::TooLarge)), long, "{at} {len}: {probe:?}");
                assert_eq!(long, len > longest, "{at} {len}");
                assert!(!table.made_long(now, &key, &value), "{at} {len}: long a second time");
                (made, taken) = (made + u32::from(long), taken + u32::from(!long));
                if let Ok(addr) = probe {
                    table.delete(hash, addr, TieredTable::RECORD_HEADER_LEN + key.len() + len);
                }
            }
        }
    }
    assert!(made > 0 && taken > 0, "VACUOUS: {made} made long, {taken} taken");
}

/// The corners by name, which a drawn spec meets by chance: the least window
/// both ways round, the least budget under the greatest slice, a window a byte
/// under, at and over a power of two, and the largest inline record of the
/// format.
#[test]
fn the_bound_at_the_corners_of_a_legal_spec() {
    const KIB: u64 = 1 << 10;
    const MIB: u64 = 1 << 20;
    /// 16 MiB, the longest key, the header and the expiry.
    const FORMAT: u64 = 16_777_483;
    let rows = [
        (4 * MIB - 64 * KIB, 64 * KIB, 2 * MIB),
        (1, 4 * MIB - 1, 2 * MIB),
        (1, 4 * MIB, 4 * MIB),
        (1, 64 * MIB, FORMAT),
        (7 * MIB - 1, MIB, 4 * MIB),
        (7 * MIB, MIB, 4 * MIB),
        (7 * MIB + 1, MIB, 8 * MIB),
        (15 * MIB, MIB, 8 * MIB),
        (15 * MIB + 1, MIB, 16 * MIB),
        (31 * MIB + 1, MIB, FORMAT),
    ];
    for (mem_budget_bytes, maintain_slice_bytes, bound) in rows {
        for mutable_permille in [1, 999] {
            let spec = TierSpec {
                maintain_slice_bytes,
                mutable_permille,
                ..TierSpec::for_budget(mem_budget_bytes)
            }
            .with_default_blob_threshold();
            let at = format!("{mem_budget_bytes} + {maintain_slice_bytes}");
            assert_eq!(spec.validate(), Ok(()), "{at}");
            assert_eq!(spec.record_len_max().bytes(), bound, "{at}");
            assert_eq!(table_of(spec.demotion_config()).record_len_max().bytes(), bound, "{at}");
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 256,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    /// ADR-0257 D1, for every legal spec: the longest placeable record fits
    /// half the ring and the whole pages of the window, so a flush and a
    /// release always make room for it; the largest threshold routes no
    /// longer record inline; and a table asks the bound of the settings in
    /// force, which is the next boot's, while the ring of its life stands.
    #[test]
    fn the_longest_placeable_record_fits_the_ring_and_the_window(
        raised in legal_spec(),
        lowered in legal_spec(),
    ) {
        let page = REGION_PAGE_BYTES as u64;
        for spec in [raised, lowered] {
            let (bound, ring) = (spec.record_len_max(), spec.ring_bytes().expect("legal"));
            prop_assert_eq!(bound, RecordLenMax::in_ring(ring));
            prop_assert!(bound.bytes() <= ring / 2);
            let window = spec.mem_budget_bytes + spec.maintain_slice_bytes;
            prop_assert!(bound.bytes() <= window / page * page, "{bound:?} of {window}");
            let inline = u64::from(TierSpec::blob_threshold_max(ring)) - 1;
            let overhead = (TieredTable::RECORD_HEADER_LEN + MAX_KEY_LEN) as u64;
            prop_assert!(overhead + inline <= bound.bytes());
            let longest = usize::try_from(bound.bytes()).expect("fits");
            prop_assert!(bound.placeable(longest).is_some_and(|len| len.bytes() == longest));
            prop_assert!(bound.placeable(longest + 1).is_none());
        }

        let mut table = table_of(raised.demotion_config());
        let ring = table.space().ring_bytes();
        prop_assert_eq!(table.record_len_max(), raised.record_len_max());
        let taken = table.set_demotion(lowered.demotion_config()).is_ok();
        let window = lowered.mem_budget_bytes + lowered.maintain_slice_bytes;
        prop_assert_eq!(taken, window <= ring, "a budget inside the ring is taken");
        let in_force = if taken { lowered } else { raised };
        prop_assert_eq!(table.record_len_max(), in_force.record_len_max());
        prop_assert_eq!(table.space().ring_bytes(), ring);
        prop_assert!(table.record_len_max().bytes() <= table.space().window_limit());
    }
}
