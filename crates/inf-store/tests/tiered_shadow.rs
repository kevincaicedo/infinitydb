#![allow(
    clippy::disallowed_types,
    reason = "test target: std containers in test code, outside cell code (ADR-0163 D2)"
)]
//! M4.5-S37 — shadow-slot reconciliation at the seam tier (ADR-0093):
//! the eligible write's probe and admission, the winner's supremacy in
//! lookup order, the record pin on the release ceiling, the
//! reconciler's verdicts (same key / collision / stale) with the exact
//! death and the origin chain, the ticket following an overwrite, the
//! removal-site hooks, the recovery appliers re-forming pairs in both
//! orders, compaction and promotion refusing to relocate a ticket's
//! cold address, enumeration skipping it, `len()` arithmetic, and
//! every bound's refusal — each an ADR-0093 invariant pinned by a test,
//! not a comment.
//!
//! The simulated tier store is the `tiered_oracle` shape (record bytes
//! captured as `flushed` passes them); the compaction leg runs the real
//! `TierFlush` over `MemFs` (the `tiered_compaction` shape).

use std::collections::HashMap;
use std::path::Path;

use inf_log::fs::mem::MemFs;
use inf_log::{
    NsId, TIER_FRAME_BYTES, TierFlush, TierFlushConfig, TierIoMode, tier_extract,
    tier_frame_offset, tier_frame_span,
};
use inf_store::KeyHasher;
use inf_store::{
    AddrClass, AddressSpaceConfig, CompactionConfig, CompactionWork, DemotionConfig, Displaced,
    Index, InstanceIssuer, KeyWindow, LogicalAddr, RebuildStep, SHADOW_READS_IN_FLIGHT,
    SHADOW_TICKETS_CAP, SettleError, SettleOutcome, SettleReason, SettleSlot, ShadowProbe,
    ShadowRebuildError, ShadowRefusal, ShadowVerdict, TieredLookup, TieredMode, TieredTable,
    forced_collision_pair, forced_collision_triple,
};

/// A rebuild driver for tables whose walk must hand back nothing: any
/// settle slot is a test failure.
fn no_settle(slot: &SettleSlot) -> Result<KeyWindow, String> {
    Err(format!("unexpected settle slot {slot:?}"))
}

/// A replayed image on a table whose boot fits (ADR-0174 R5 through the
/// replay entry, no boot pipeline behind it): the key-verified upsert.
fn image(t: &mut TieredTable, key: &[u8], value: &[u8], hash: u64) -> LogicalAddr {
    t.replay_upsert(&[], key, value, hash).expect("fits")
}

/// The settle read's answer for a whole record image: the window is the
/// image (shorter than the key window at a file's end is legal) and the
/// file holds exactly it.
fn window_of(image: &[u8]) -> KeyWindow {
    KeyWindow { bytes: image.to_vec(), left: image.len() as u64 }
}

const RING: u64 = 1 << 20;
const PAGE: u64 = 1 << 12;

/// A table with a simulated tier: records captured at flush time, every
/// watermark driven by the test (§3.1 order), accounting asserted after
/// every step.
struct Harness {
    table: TieredTable,
    /// Every allocation this life, in address order: (addr, len).
    log: Vec<(u64, usize)>,
    tier: HashMap<u64, Vec<u8>>,
    flush_cursor: usize,
}

impl Harness {
    fn new() -> Harness {
        Self::with_demote(DemotionConfig::for_budget(RING, PAGE), RING)
    }

    fn with_demote(demote: DemotionConfig, ring: u64) -> Harness {
        let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
        let mut table = TieredTable::new(
            AddressSpaceConfig {
                reserve_bytes: ring as usize,
                page_bytes: PAGE as usize,
                life_origin: LogicalAddr::ZERO,
            },
            demote,
            64,
            KeyHasher::default(),
            &census,
            &mut InstanceIssuer::new(),
        )
        .expect("reservation");
        // The arm under test; the shipping default is off (ADR-0093 D8).
        table.set_shadow_enabled(true);
        Harness { table, log: Vec::new(), tier: HashMap::new(), flush_cursor: 0 }
    }

    fn note(&mut self, addr: LogicalAddr) {
        let len = self.table.record(addr).encoded_len;
        self.log.push((addr.to_raw(), len));
        self.check_accounting();
    }

    /// A plain insert of an absent key.
    fn insert(&mut self, key: &[u8], value: &[u8]) -> LogicalAddr {
        let hash = KeyHasher::default().hash(key);
        let addr = self.table.insert(key, value, hash).expect("fits");
        self.note(addr);
        addr
    }

    /// The synchronous overwrite of a RAM-resident key (the pre-S37
    /// shape for a RAM hit): `update` — in place or copy-to-tail.
    fn update_ram(&mut self, key: &[u8], value: &[u8]) -> LogicalAddr {
        let hash = KeyHasher::default().hash(key);
        let TieredLookup::Ram(old) = self.table.lookup(key, hash, &[]) else {
            panic!("update_ram on a key that is not RAM-resident");
        };
        let (len, version) = {
            let parts = self.table.record(old);
            (parts.encoded_len, parts.version)
        };
        let addr = self.table.update(key, value, hash, old, len, version).expect("fits");
        if addr != old {
            self.note(addr);
        }
        self.check_accounting();
        addr
    }

    /// The shadow write (ADR-0093 D2) over the key's one exact cold
    /// candidate: probe → admit → insert → register. Returns the ticket's
    /// `(cold, winner)`.
    fn shadow_set(&mut self, key: &[u8], value: &[u8]) -> (LogicalAddr, LogicalAddr) {
        let hash = KeyHasher::default().hash(key);
        let ShadowProbe::One(cold) = self.table.shadow_probe(key, hash) else {
            panic!("shadow_set needs exactly one exact cold candidate");
        };
        let record_len = TieredTable::RECORD_HEADER_LEN + key.len() + value.len();
        self.table.shadow_admit(hash, cold, record_len).expect("admitted");
        let winner = self.table.insert(key, value, hash).expect("fits");
        self.table.register_shadow(hash, cold, winner);
        self.note(winner);
        (cold, winner)
    }

    /// The reconciler's next read, served from the simulated tier, and
    /// its verdict.
    fn reconcile_one(&mut self) -> Option<ShadowVerdict> {
        let read = self.table.shadow_work(1).into_iter().next()?;
        let image = self.tier.get(&read.ticket.cold.to_raw()).expect("cold implies captured");
        let image = image.clone();
        let t = read.ticket;
        Some(self.table.resolve_shadow(t.hash, t.cold, &image))
    }

    fn reconcile_all(&mut self) {
        while self.table.shadow_pending() > 0 {
            self.reconcile_one().expect("work while pending");
        }
    }

    /// Advances `flushed` to `to`, capturing newly-covered record bytes
    /// into the simulated tier first (S11's read-then-advance order).
    fn flush_to(&mut self, to: u64) {
        while self.flush_cursor < self.log.len() && self.log[self.flush_cursor].0 < to {
            let (addr, len) = self.log[self.flush_cursor];
            let bytes =
                self.table.record_bytes(LogicalAddr::from_raw(addr).expect("fits"), len).to_vec();
            self.tier.insert(addr, bytes);
            self.flush_cursor += 1;
        }
        self.table.space_mut().advance_flushed(LogicalAddr::from_raw(to).expect("fits"));
    }

    /// Seals and flushes everything, then releases up to the ceiling —
    /// every record goes cold unless a pin holds it.
    fn drain_to_cold(&mut self) {
        let tail = self.table.space().tail();
        self.table.space_mut().advance_ro_boundary(tail);
        self.flush_to(tail.to_raw());
        let ceiling = self.table.space().release_ceiling();
        self.table.space_mut().advance_head(LogicalAddr::from_raw(ceiling).expect("fits"));
        self.check_accounting();
    }

    fn value_of(&self, key: &[u8]) -> Option<Vec<u8>> {
        let hash = KeyHasher::default().hash(key);
        let mut exclude: Vec<LogicalAddr> = Vec::new();
        loop {
            match self.table.lookup(key, hash, &exclude) {
                TieredLookup::Ram(addr) => return Some(self.table.record(addr).value.to_vec()),
                TieredLookup::Cold(addr) => {
                    let bytes = self.tier.get(&addr.to_raw()).expect("cold implies captured");
                    let parts = TieredTable::decode_record(bytes);
                    if parts.key == key {
                        return Some(parts.value.to_vec());
                    }
                    exclude.push(addr);
                }
                TieredLookup::Miss => return None,
            }
        }
    }

    /// The S06 identity, held across every transition (ADR-0093 I4).
    fn check_accounting(&self) {
        let report = self.table.space().report();
        assert_eq!(
            self.table.live_bytes() + report.dead_bytes,
            report.allocated_bytes,
            "live + dead != allocated"
        );
    }
}

/// A cold record for `key` under a fresh table: insert, drain cold.
fn cold_key(h: &mut Harness, key: &[u8], value: &[u8]) -> LogicalAddr {
    let addr = h.insert(key, value);
    h.drain_to_cold();
    assert_eq!(h.table.space().resolve(addr), AddrClass::Cold);
    addr
}

/// ADR-0093 D2/D3/D4: the eligible write appends the winner over the
/// cold twin, the winner serves immediately, `len()` counts the key
/// once, and the reconciler's same-key verdict removes exactly the twin
/// with an exact death and chains it as the winner's origin — the
/// marker the next displacement stages.
#[test]
fn same_key_shadow_serves_the_winner_and_resolves_exactly() {
    let mut h = Harness::new();
    let a = cold_key(&mut h, b"k", b"v1");
    let dead_before = h.table.space().report().dead_bytes;
    let (cold, b) = h.shadow_set(b"k", b"v2");
    assert_eq!(cold, a);
    assert_eq!(h.value_of(b"k").as_deref(), Some(&b"v2"[..]), "the winner serves");
    assert_eq!(h.table.len(), 1, "one key, two slots");
    assert_eq!(h.table.shadow_pending(), 1);
    assert_eq!(h.table.space().record_pin(), Some(b), "the pin is the winner");
    assert!(h.table.is_shadow_cold(a));
    assert_eq!(h.table.space().report().dead_bytes, dead_before, "nothing died yet");
    assert_eq!(h.reconcile_one(), Some(ShadowVerdict::SameKey));
    assert_eq!(h.table.shadow_pending(), 0);
    assert_eq!(h.table.space().record_pin(), None);
    assert!(!h.table.is_shadow_cold(a));
    let hash = KeyHasher::default().hash(b"k");
    assert!(!h.table.contains_pair(hash, a), "the twin's slot is gone");
    let a_len = h.tier[&a.to_raw()].len() as u64;
    assert_eq!(h.table.space().report().dead_bytes, dead_before + a_len, "an exact death");
    h.check_accounting();
    assert_eq!(h.value_of(b"k").as_deref(), Some(&b"v2"[..]));
    let origins = h.table.take_displacement_origins(hash, b);
    assert_eq!(origins.len(), 1, "the twin is the winner's origin");
    assert_eq!(origins[0].0, a.to_raw());
    let counters = h.table.shadow_counters();
    assert_eq!((counters.created, counters.resolved_same_key), (1, 1));
}

/// ADR-0093 D4 (the collision verdict) and I3 (no removal on hash
/// evidence): a reconciler handed a record whose key differs from the
/// winner's ends the ticket and removes nothing. A genuine 64-bit
/// collision cannot be built from real keys (`lookup` asserts the hash
/// is the key's own), so the verdict is exercised by feeding the
/// reconciler a foreign record's image — the comparison it makes is
/// the same; the probe order a real collision relies on is pinned at
/// the index level in `ram_verified_slot_outranks_a_cold_twin`.
#[test]
fn a_foreign_image_is_a_collision_and_removes_nothing() {
    let mut h = Harness::new();
    let a = cold_key(&mut h, b"k", b"v1");
    let other = h.insert(b"other", b"o1");
    h.drain_to_cold();
    let (_, b) = h.shadow_set(b"k", b"v2");
    let hash = KeyHasher::default().hash(b"k");
    let foreign = h.tier[&other.to_raw()].clone();
    let dead_before = h.table.space().report().dead_bytes;
    assert_eq!(h.table.resolve_shadow(hash, a, &foreign), ShadowVerdict::Collision);
    let _ = b;
    assert_eq!(h.table.shadow_pending(), 0);
    assert!(h.table.contains_pair(hash, a), "both records stay");
    assert!(h.table.contains_pair(hash, b));
    assert_eq!(h.table.space().report().dead_bytes, dead_before, "nothing died");
    assert_eq!(h.table.len(), 3, "a collision is two keys plus `other`");
    assert_eq!(h.table.shadow_counters().resolved_collision, 1);
    assert_eq!(h.value_of(b"k").as_deref(), Some(&b"v2"[..]), "the winner still serves");
}

/// ADR-0093 D3 (I2): a RAM-resident, key-verified slot outranks a cold
/// slot with the same 64-bit hash in either probe order — the property
/// the whole design stands on, pinned at the index with a forced
/// collision (no key hashing involved).
#[test]
fn ram_verified_slot_outranks_a_cold_twin() {
    let hash = 0x9E37_79B9_7F4A_7C15u64;
    let cold = LogicalAddr::from_raw(100).expect("small");
    let ram = LogicalAddr::from_raw(200).expect("small");
    for order in [[cold, ram], [ram, cold]] {
        let mut index: Index<TieredMode> = Index::with_capacity(16, InstanceIssuer::new().mint());
        for addr in order {
            index.insert(hash, addr);
        }
        // The verify closure is the store's: RAM slots key-verify, cold
        // slots never verify (they are candidates, not answers).
        let hit = index.find(hash, |addr| addr == ram);
        assert_eq!(hit, Some(ram), "order {order:?}");
        let mut exact = Vec::new();
        index.each_exact(hash, |addr| exact.push(addr));
        assert_eq!(exact.len(), 2, "both slots carry the full hash");
        assert!(index.contains_pair(hash, cold) && index.contains_pair(hash, ram));
    }
}

/// ADR-0093 D3: a later overwrite of the key moves the ticket to the
/// new winner (the pin follows, never retreats); a same-length in-place
/// rewrite leaves both alone; the eventual verdict is the same key.
#[test]
fn the_ticket_follows_the_winner_across_overwrites() {
    let mut h = Harness::new();
    let a = cold_key(&mut h, b"k", b"v1");
    let (_, b) = h.shadow_set(b"k", b"v2");
    let c = h.update_ram(b"k", b"a longer value that must copy to the tail");
    assert_ne!(c, b);
    let ticket = h.table.shadow_of_winner(c).expect("the ticket followed");
    assert_eq!((ticket.cold, ticket.winner), (a, c));
    assert!(h.table.shadow_of_winner(b).is_none());
    assert_eq!(h.table.space().record_pin(), Some(c), "the pin followed");
    assert_eq!(h.table.shadow_counters().retargeted, 1);
    // Same length, still mutable: in place.
    let d = h.update_ram(b"k", b"a longer value that must copy to the tail");
    assert_eq!(d, c, "exact fit rewrites in place");
    assert_eq!(h.table.shadow_of_winner(c).map(|t| t.cold), Some(a));
    assert_eq!(h.reconcile_one(), Some(ShadowVerdict::SameKey));
    assert_eq!(
        h.value_of(b"k").as_deref(),
        Some(&b"a longer value that must copy to the tail"[..])
    );
    assert_eq!(h.table.len(), 1);
    h.check_accounting();
}

/// ADR-0093 D4 as amended (A1/A3): a completion whose ticket moved
/// under an overwrite is verified against the ticket's **current**
/// winner — the relation is the twin versus the key's current record,
/// and the image is the twin's immutable bytes — so it resolves; a
/// completion for a ticket that no longer exists is `Stale` and changes
/// nothing.
#[test]
fn a_completion_after_the_winner_moved_resolves_against_the_current_winner() {
    let mut h = Harness::new();
    let a = cold_key(&mut h, b"k", b"v1");
    let (_, b) = h.shadow_set(b"k", b"v2");
    let read = h.table.shadow_work(1).into_iter().next().expect("one ticket");
    assert_eq!(read.ticket.winner, b);
    // The key is overwritten while the read is in flight.
    let c = h.update_ram(b"k", b"a longer value that must copy to the tail");
    let image = h.tier[&a.to_raw()].clone();
    let hash = KeyHasher::default().hash(b"k");
    assert_eq!(h.table.resolve_shadow(hash, a, &image), ShadowVerdict::SameKey);
    assert_eq!(h.table.shadow_pending(), 0, "resolved against the moved winner");
    assert_eq!(h.table.shadow_counters().stale, 0);
    let origins = h.table.take_displacement_origins(hash, c);
    assert_eq!(origins.iter().map(|(o, _)| *o).collect::<Vec<_>>(), vec![a.to_raw()]);
    // The same completion again: the ticket is gone — stale, nothing.
    let dead_before = h.table.space().report().dead_bytes;
    assert_eq!(h.table.resolve_shadow(hash, a, &image), ShadowVerdict::Stale);
    assert_eq!(h.table.space().report().dead_bytes, dead_before);
    assert_eq!(h.table.shadow_counters().stale, 1);
    h.check_accounting();
}

/// ADR-0093 D3 (I7): deleting a winner with an open ticket is a
/// violated invariant — the plane resolves first.
#[test]
#[should_panic(expected = "delete of a shadow winner before its ticket resolved")]
fn deleting_a_winner_with_an_open_ticket_panics() {
    let mut h = Harness::new();
    cold_key(&mut h, b"k", b"v1");
    let (_, b) = h.shadow_set(b"k", b"v2");
    let len = h.table.record(b).encoded_len;
    h.table.delete(KeyHasher::default().hash(b"k"), b, len);
}

/// ADR-0093 D3: after the forced resolution the delete proceeds, and the
/// twin's address is among the origins the delete's markers cover.
#[test]
fn delete_after_a_forced_resolution_covers_the_twin() {
    let mut h = Harness::new();
    let a = cold_key(&mut h, b"k", b"v1");
    let (_, b) = h.shadow_set(b"k", b"v2");
    let hash = KeyHasher::default().hash(b"k");
    let image = h.tier[&a.to_raw()].clone();
    assert_eq!(h.table.resolve_shadow(hash, a, &image), ShadowVerdict::SameKey);
    let len = h.table.record(b).encoded_len;
    let origins = h.table.take_displacement_origins(hash, b);
    assert_eq!(origins.iter().map(|(addr, _)| *addr).collect::<Vec<_>>(), vec![a.to_raw()]);
    h.table.delete(hash, b, len);
    assert_eq!(h.value_of(b"k"), None);
    assert_eq!(h.table.len(), 0);
    h.check_accounting();
}

/// ADR-0093 D3 (I1): the release ceiling clamps at the oldest winner
/// while a ticket is open — sealing and flushing pass it, the head does
/// not — and lifts at resolution.
#[test]
fn the_record_pin_clamps_release_until_resolution() {
    let mut h = Harness::new();
    cold_key(&mut h, b"k", b"v1");
    let (_, b) = h.shadow_set(b"k", b"v2");
    h.insert(b"after", b"x");
    let tail = h.table.space().tail();
    h.table.space_mut().advance_ro_boundary(tail);
    h.flush_to(tail.to_raw());
    assert_eq!(h.table.space().flushed(), tail, "flush passes the winner");
    assert_eq!(h.table.space().release_ceiling(), b.to_raw(), "release does not");
    assert_eq!(h.table.shadow_pinned_bytes(), tail.to_raw() - b.to_raw());
    h.table.space_mut().advance_head(b);
    assert_eq!(h.table.space().resolve(b), AddrClass::ReadOnly, "the winner stays RAM");
    h.reconcile_all();
    assert_eq!(h.table.space().release_ceiling(), tail.to_raw(), "the pin lifted");
    h.table.space_mut().advance_head(tail);
    assert_eq!(h.value_of(b"k").as_deref(), Some(&b"v2"[..]), "served cold now, once");
}

/// ADR-0093 D3 (I1): a winner never demotes while its ticket is open —
/// the drain that would make it cold stops at the pin.
#[test]
fn a_shadowed_winner_never_goes_cold() {
    let mut h = Harness::new();
    cold_key(&mut h, b"k", b"v1");
    let (_, b) = h.shadow_set(b"k", b"v2");
    for i in 0..8u32 {
        h.insert(format!("fill:{i}").as_bytes(), &[0x11; 700]);
    }
    h.drain_to_cold();
    assert_ne!(h.table.space().resolve(b), AddrClass::Cold);
    assert_eq!(h.table.space().head(), b, "the head stopped at the winner");
}

/// ADR-0093 D2 (I9): every admission bound refuses typed and counts —
/// the knob, the pinned-suffix cap, the ticket cap — and a refused
/// write mutates nothing.
#[test]
fn admission_refuses_at_every_bound_and_counts() {
    // Knob off.
    let mut h = Harness::new();
    let a = cold_key(&mut h, b"k", b"v1");
    h.table.set_shadow_enabled(false);
    let hash = KeyHasher::default().hash(b"k");
    assert_eq!(h.table.shadow_admit(hash, a, 64), Err(ShadowRefusal::Off));
    assert_eq!(h.table.shadow_counters().fallback_off, 1);
    h.table.set_shadow_enabled(true);
    assert_eq!(h.table.shadow_admit(hash, a, 64), Ok(()));
    // The pinned-suffix cap: a 64 KiB budget caps the suffix at four
    // commit pages (16 KiB); the third 6 KiB winner would exceed it.
    let small =
        DemotionConfig { mem_budget_bytes: 1 << 16, mutable_permille: 500, slice_bytes: PAGE };
    let mut h = Harness::with_demote(small, 1 << 17);
    h.table.set_shadow_enabled(true);
    assert_eq!(h.table.shadow_pin_cap_bytes(), 4 * PAGE);
    for i in 0..3u32 {
        h.insert(format!("p:{i}").as_bytes(), &[0x22; 6000]);
    }
    h.drain_to_cold();
    h.shadow_set(b"p:0", &[0x33; 6000]);
    h.shadow_set(b"p:1", &[0x33; 6000]);
    let hash = KeyHasher::default().hash(b"p:2");
    let ShadowProbe::One(cold) = h.table.shadow_probe(b"p:2", hash) else { panic!("one") };
    assert_eq!(h.table.shadow_admit(hash, cold, 6000 + 8 + 3), Err(ShadowRefusal::Pin));
    assert_eq!(h.table.shadow_counters().fallback_pin, 1);
    assert_eq!(h.table.shadow_pending(), 2, "a refusal registers nothing");
    // The ticket cap.
    let mut h = Harness::new();
    h.table.set_shadow_enabled(true);
    let cap = inf_store::SHADOW_TICKETS_CAP;
    for i in 0..=cap {
        h.insert(format!("t:{i}").as_bytes(), b"v");
    }
    h.drain_to_cold();
    for i in 0..cap {
        h.shadow_set(format!("t:{i}").as_bytes(), b"w");
    }
    let key = format!("t:{cap}");
    let hash = KeyHasher::default().hash(key.as_bytes());
    let ShadowProbe::One(cold) = h.table.shadow_probe(key.as_bytes(), hash) else { panic!("one") };
    assert_eq!(h.table.shadow_admit(hash, cold, 16), Err(ShadowRefusal::Tickets));
    assert_eq!(h.table.shadow_counters().fallback_tickets, 1);
    assert_eq!(h.table.shadow_pending(), cap);
    assert_eq!(h.table.len(), cap + 1);
    h.reconcile_all();
    assert_eq!(h.table.len(), cap + 1);
    h.check_accounting();
}

/// ADR-0093 D2 step 5: a candidate whose origin list is full refuses —
/// at resolution the candidate itself would join the winner's list and
/// the list may not exceed the ADR-0059 cap. Promotion chains origins
/// like compaction (ADR-0085 D4), so three promotions fill the cap.
#[test]
fn a_candidate_at_the_origin_cap_refuses() {
    let mut h = Harness::new();
    h.table.set_promote_enabled(true);
    let mut addr = cold_key(&mut h, b"k", b"v1");
    let hash = KeyHasher::default().hash(b"k");
    for _ in 0..3 {
        let image = h.tier[&addr.to_raw()].clone();
        // Second touch promotes (ADR-0085 D2).
        assert!(!h.table.try_promote(hash, addr, &image));
        assert!(h.table.try_promote(hash, addr, &image), "promoted");
        let TieredLookup::Ram(promoted) = h.table.lookup(b"k", hash, &[]) else { panic!("ram") };
        h.note(promoted);
        h.drain_to_cold();
        addr = promoted;
    }
    assert_eq!(h.table.shadow_admit(hash, addr, 64), Err(ShadowRefusal::Origin));
    assert_eq!(h.table.shadow_counters().fallback_origin, 1);
}

/// ADR-0093 A8 (review of 2026-08-28): a paused reconciler hands the
/// plane nothing and settles nothing — the ticket stays open exactly as
/// it is (the lever the node-level open-ticket rows stand on) — while
/// the reads other commands own (`DEL`'s, `DBSIZE`'s drain) still
/// verify; resuming hands the work back.
#[test]
fn a_paused_reconciler_holds_tickets_open_and_resumes() {
    let mut h = Harness::new();
    let _cold = cold_key(&mut h, b"k", b"v1");
    let (cold, _winner) = h.shadow_set(b"k", b"v2");
    h.table.set_shadow_reconcile(false);
    assert!(h.table.shadow_reconcile_paused());
    assert_eq!(h.table.shadow_counters().reconcile_paused, 1);
    assert!(h.table.shadow_work(4).is_empty(), "paused: no reads");
    assert_eq!(h.table.shadow_counters().reads_issued, 0);
    assert_eq!(h.table.shadow_pending(), 1, "the ticket stays open");
    // The `DBSIZE` drain's read is its own: verify still works, and the
    // verified ticket still does not settle while paused.
    let image = h.tier[&cold.to_raw()].clone();
    let hash = KeyHasher::default().hash(b"k");
    assert_eq!(h.table.verify_shadow(hash, cold, &image), ShadowVerdict::SameKey);
    assert_eq!(h.table.shadow_unverified(), 0);
    assert!(h.table.shadow_work(4).is_empty(), "paused: no settle either");
    assert_eq!(h.table.shadow_pending(), 1);
    assert_eq!(h.table.len(), 1, "exact — the ticket is verified");
    // Resume: the verified ticket settles at the next round without a read.
    h.table.set_shadow_reconcile(true);
    assert!(h.table.shadow_work(4).is_empty(), "nothing to read — it settled");
    assert_eq!(h.table.shadow_pending(), 0);
    assert_eq!(h.table.shadow_counters().settled_without_read, 1);
    assert!(!h.table.contains_pair(hash, cold));
}

/// ADR-0093 D2 step 2: two exact-hash cold slots are the synchronous
/// path's business (`Many`); zero exact slots behind a fingerprint-only
/// candidate is an insert without a read (`NoCandidate`) — the sidecar
/// is 64-bit evidence.
#[test]
fn the_probe_distinguishes_exact_from_fingerprint_candidates() {
    // NoCandidate / One on real keys.
    let mut h = Harness::new();
    let hash = KeyHasher::default().hash(b"k");
    assert_eq!(h.table.shadow_probe(b"k", hash), ShadowProbe::Miss);
    let a = cold_key(&mut h, b"k", b"v1");
    assert_eq!(h.table.shadow_probe(b"k", hash), ShadowProbe::One(a));
    let (_, b) = h.shadow_set(b"k", b"v2");
    assert_eq!(h.table.shadow_probe(b"k", hash), ShadowProbe::RamHit(b));
    // Many: two exact-hash cold slots — forced at the index level (the
    // probe's classifier is what is under test).
    let forced = 0x1234_5678_9ABC_DEF0u64;
    let mut index: Index<TieredMode> = Index::with_capacity(16, InstanceIssuer::new().mint());
    index.insert(forced, LogicalAddr::from_raw(10).expect("small"));
    index.insert(forced, LogicalAddr::from_raw(20).expect("small"));
    let mut n = 0;
    index.each_exact(forced, |_| n += 1);
    assert_eq!(n, 2);
    // A fingerprint-only neighbour (same tag, fingerprint and home group,
    // a different middle bit) is invisible to `each_exact`.
    index.insert(forced ^ (1 << 20), LogicalAddr::from_raw(30).expect("small"));
    let mut n = 0;
    index.each_exact(forced, |_| n += 1);
    assert_eq!(n, 2, "the fingerprint-only slot is not an exact candidate");
    assert!(index.find(forced, |_| true).is_some(), "but `find` reports it as a candidate");
}

/// ADR-0093 D4/D7: at most `SHADOW_READS_IN_FLIGHT` reads are out at
/// once; a failed read returns its ticket to the work list.
#[test]
fn reads_in_flight_are_bounded_and_failures_retry() {
    let mut h = Harness::new();
    for i in 0..6u32 {
        h.insert(format!("k:{i}").as_bytes(), b"v");
    }
    h.drain_to_cold();
    for i in 0..6u32 {
        h.shadow_set(format!("k:{i}").as_bytes(), b"w");
    }
    let first = h.table.shadow_work(16);
    assert_eq!(first.len(), SHADOW_READS_IN_FLIGHT);
    assert!(h.table.shadow_work(16).is_empty(), "the bound holds");
    let winners: Vec<u64> = first.iter().map(|r| r.ticket.winner.to_raw()).collect();
    assert!(winners.windows(2).all(|w| w[0] < w[1]), "oldest winner first");
    h.table.shadow_read_failed(first[0].ticket.cold);
    let again = h.table.shadow_work(16);
    assert_eq!(again.len(), 1);
    assert_eq!(again[0].ticket, first[0].ticket, "the failed read is re-offered");
    assert_eq!(h.table.shadow_counters().read_errors, 1);
    assert_eq!(h.table.shadow_pending(), 6);
}

/// ADR-0093 D8 (I10): turning the knob off orphans nothing — open
/// tickets keep reconciling.
#[test]
fn the_knob_off_keeps_reconciling_open_tickets() {
    let mut h = Harness::new();
    cold_key(&mut h, b"k", b"v1");
    h.shadow_set(b"k", b"v2");
    h.table.set_shadow_enabled(false);
    assert_eq!(h.table.shadow_work(1).len(), 1);
    assert_eq!(h.reconcile_one(), None, "the read was marked in flight above");
    let read = h.table.shadow_tickets().next().expect("open");
    let image = h.tier[&read.cold.to_raw()].clone();
    assert_eq!(h.table.resolve_shadow(read.hash, read.cold, &image), ShadowVerdict::SameKey);
}

/// ADR-0093 A3: enumeration names a ticket's cold slot like any cold
/// slot — the key twice (legal) or the collision key (required); the
/// twin is counted.
#[test]
fn scan_names_a_tickets_cold_slot() {
    let mut h = Harness::new();
    let a = cold_key(&mut h, b"k", b"v1");
    let (_, b) = h.shadow_set(b"k", b"v2");
    let mut seen = Vec::new();
    let mut cursor = 0;
    loop {
        cursor = h.table.scan_slots(cursor, 64, |_, addr| seen.push(addr));
        if cursor == 0 {
            break;
        }
    }
    seen.sort_unstable();
    let mut want = vec![a, b];
    want.sort_unstable();
    assert_eq!(seen, want, "both slots, the twin included");
    assert_eq!(h.table.shadow_counters().scan_twins_emitted, 1);
}

/// ADR-0093 D6: promotion never relocates a ticket's cold slot.
#[test]
fn promotion_skips_a_tickets_cold_slot() {
    let mut h = Harness::new();
    h.table.set_promote_enabled(true);
    let a = cold_key(&mut h, b"k", b"v1");
    h.shadow_set(b"k", b"v2");
    let hash = KeyHasher::default().hash(b"k");
    let image = h.tier[&a.to_raw()].clone();
    assert!(!h.table.try_promote(hash, a, &image), "first touch");
    assert!(!h.table.try_promote(hash, a, &image), "second touch: skipped");
    assert_eq!(h.table.shadow_counters().promote_skip, 1);
    assert!(h.table.is_shadow_cold(a), "still the ticket's cold slot");
    assert_eq!(h.table.shadow_pending(), 1);
}

/// ADR-0093 D5 (I8): the recovery appliers re-form a pair in either
/// order — ref then image, image then ref — and a displacement marker
/// for the cold slot ends the ticket.
#[test]
fn recovery_appliers_reform_pairs_in_both_orders() {
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    let origin = LogicalAddr::from_raw(1 << 20).expect("fits");
    let pre_life = LogicalAddr::from_raw(4096).expect("fits");
    let make = || {
        TieredTable::new(
            AddressSpaceConfig {
                reserve_bytes: RING as usize,
                page_bytes: PAGE as usize,
                life_origin: origin,
            },
            DemotionConfig::for_budget(RING, PAGE),
            64,
            KeyHasher::default(),
            &census,
            &mut InstanceIssuer::new(),
        )
        .expect("reservation")
    };
    let hash = KeyHasher::default().hash(b"k");
    // The recovered catalog: one manifested file covering the pre-life
    // address (refs count into their file — ADR-0058 D4).
    let seed = |t: &mut TieredTable| {
        t.seed_recovered_files(
            &[inf_log::TierFileMeta {
                id: 0,
                base: LogicalAddr::ZERO,
                data_len: 1 << 16,
                reason: inf_log::tier::SealReason::Recovered,
                path: Path::new("shard-0/cold/tier-000000.itier").to_path_buf(),
            }],
            7,
        );
    };
    // The appliers do not track tickets incrementally (a winner's address
    // moves under the ticket as replay overwrites it); the set is rebuilt
    // from the finished index once, at recovery-complete. Ref then image,
    // image then ref, a duplicate ref — every order lands on the same
    // finished index (one RAM winner, one cold twin), so one ticket.
    for order in 0..3 {
        let mut t = make();
        seed(&mut t);
        let b = match order {
            0 => {
                t.replay_ref(hash, pre_life);
                image(&mut t, b"k", b"v2", hash)
            }
            1 => {
                let b = image(&mut t, b"k", b"v2", hash);
                t.replay_ref(hash, pre_life);
                b
            }
            _ => {
                let b = image(&mut t, b"k", b"v2", hash);
                t.replay_ref(hash, pre_life);
                t.replay_ref(hash, pre_life); // the walker's at-least-once
                b
            }
        };
        assert_eq!(t.shadow_pending(), 0, "no ticket before the rebuild");
        t.rebuild_shadow_tickets(no_settle).expect("one RAM sibling: nothing to settle");
        assert_eq!(t.shadow_pending(), 1, "order {order}");
        let ticket = t.shadow_of_winner(b).expect("pair");
        assert_eq!((ticket.cold, ticket.winner), (pre_life, b));
        assert_eq!(t.len(), 1);
        assert_eq!(t.space().record_pin(), Some(b));
    }
    // A ColdDisplace for the twin (a resolution the crashed life made
    // durable through a later displacement) removes the cold slot: the
    // rebuild then finds no pair.
    let mut t = make();
    seed(&mut t);
    let b = image(&mut t, b"k", b"v2", hash);
    t.replay_ref(hash, pre_life);
    assert_eq!(t.replay_displace(hash, pre_life), Displaced::Removed);
    t.rebuild_shadow_tickets(no_settle).expect("no pair");
    assert_eq!(t.shadow_pending(), 0, "the twin's slot is gone");
    assert_eq!(t.space().record_pin(), None);
    let _ = b;
    // Replay's delete of the winner: the key is gone, so the rebuild
    // finds a lone cold twin with no RAM winner — no ticket (a twin the
    // crashed life told apart as a collision key stays slotted, unpaired).
    let mut t = make();
    seed(&mut t);
    let _b = image(&mut t, b"k", b"v2", hash);
    t.replay_ref(hash, pre_life);
    assert!(t.replay_delete(&[], b"k", hash).expect("no cold reads"));
    t.rebuild_shadow_tickets(no_settle).expect("no pair");
    assert_eq!(t.shadow_pending(), 0);
    assert!(t.contains_pair(hash, pre_life), "the twin stays slotted, unpaired");
    assert_eq!(t.len(), 1, "one slot, counted as one key (no open ticket)");
}

// ---- forced 64-bit collisions (ADR-0093 A7) ------------------------------

/// A crafted pair: two distinct keys with one `hash_key` (the oracle).
fn collision_pair(tag: u64) -> (Vec<u8>, Vec<u8>) {
    let (k1, k2) = forced_collision_pair(tag);
    assert_ne!(k1, k2);
    assert_eq!(KeyHasher::default().hash(&k1), KeyHasher::default().hash(&k2));
    (k1.to_vec(), k2.to_vec())
}

/// The plane's synchronous insert of an absent key whose cold candidate
/// is another key: read, compare, exclude, retry, insert.
fn sync_insert_absent(h: &mut Harness, key: &[u8], value: &[u8]) -> LogicalAddr {
    assert_eq!(h.value_of(key), None, "the key is absent (its candidates are other keys)");
    h.insert(key, value)
}

/// ADR-0093 A2: a second key colliding with a ticketed slot is
/// `Ticketed` — synchronous, never a second ticket on one cold address
/// — and the first ticket resolves as the same key it always was.
#[test]
fn a_colliding_write_over_a_ticketed_slot_is_synchronous() {
    let (k1, k2) = collision_pair(1);
    let mut h = Harness::new();
    let a = cold_key(&mut h, &k1, b"one");
    let (cold, b1) = h.shadow_set(&k1, b"one-v2");
    assert_eq!(cold, a);
    let hash = KeyHasher::default().hash(&k2);
    assert_eq!(h.table.shadow_probe(&k2, hash), ShadowProbe::Ticketed(a));
    h.table.note_shadow_ticketed();
    assert_eq!(h.table.shadow_counters().fallback_ticketed, 1);
    let b2 = sync_insert_absent(&mut h, &k2, b"two");
    assert_eq!(h.value_of(&k1).as_deref(), Some(&b"one-v2"[..]));
    assert_eq!(h.value_of(&k2).as_deref(), Some(&b"two"[..]));
    assert_eq!(h.table.shadow_pending(), 1, "still the one ticket");
    assert_eq!(h.reconcile_one(), Some(ShadowVerdict::SameKey));
    assert!(!h.table.contains_pair(hash, a));
    assert!(h.table.contains_pair(hash, b1) && h.table.contains_pair(hash, b2));
    assert_eq!(h.table.len(), 2);
    h.check_accounting();
}

/// ADR-0093 A2: the duplicate is unrepresentable — a release assert.
#[test]
#[should_panic(expected = "a cold address carries one ticket")]
fn registering_a_second_ticket_on_one_cold_address_panics() {
    let (k1, k2) = collision_pair(2);
    let mut h = Harness::new();
    let a = cold_key(&mut h, &k1, b"one");
    h.shadow_set(&k1, b"one-v2");
    let b2 = sync_insert_absent(&mut h, &k2, b"two");
    h.table.register_shadow(KeyHasher::default().hash(&k2), a, b2);
}

/// ADR-0093 A1/A3: a real collision ticket — the second key's write
/// over the first key's cold record — serves both keys exactly while
/// open, is ambiguous in `len()` until read, and the `DBSIZE` drain
/// (verify without settle) makes the count exact: the verdict is
/// `Collision`, both slots stay, nothing dies.
#[test]
fn a_collision_ticket_keeps_both_keys_and_the_drain_makes_the_count_exact() {
    let (k1, k2) = collision_pair(3);
    let mut h = Harness::new();
    let a = cold_key(&mut h, &k1, b"one");
    let hash = KeyHasher::default().hash(&k2);
    assert_eq!(h.table.shadow_probe(&k2, hash), ShadowProbe::One(a), "k1's slot is exact");
    let (cold, b2) = h.shadow_set(&k2, b"two");
    assert_eq!(cold, a);
    assert_eq!(h.value_of(&k1).as_deref(), Some(&b"one"[..]), "k1 serves from its record");
    assert_eq!(h.value_of(&k2).as_deref(), Some(&b"two"[..]), "k2 is the winner");
    assert_eq!(h.table.shadow_unverified(), 1, "ambiguous until read");
    assert_eq!(h.table.len(), 1, "the arithmetic assumes same-key — not yet a fact");
    // The DBSIZE drain: verify every unverified ticket, then count.
    let dead_before = h.table.space().report().dead_bytes;
    let pending = h.table.shadow_unverified_tickets();
    assert_eq!(pending.len(), 1);
    for t in pending {
        let image = h.tier[&t.cold.to_raw()].clone();
        assert_eq!(h.table.verify_shadow(t.hash, t.cold, &image), ShadowVerdict::Collision);
    }
    assert_eq!(h.table.shadow_unverified(), 0);
    assert_eq!(h.table.len(), 2, "exact: two keys");
    assert!(h.table.contains_pair(hash, a) && h.table.contains_pair(hash, b2));
    assert_eq!(h.table.space().report().dead_bytes, dead_before, "nothing died");
    assert_eq!(h.table.shadow_counters().resolved_collision, 1);
    assert_eq!(h.value_of(&k1).as_deref(), Some(&b"one"[..]));
    assert_eq!(h.value_of(&k2).as_deref(), Some(&b"two"[..]));
}

/// ADR-0093 A3: the fence refuses a new ticket while a drain runs (the
/// unverified set only shrinks), and lifts after it.
#[test]
fn the_dbsize_fence_refuses_new_tickets_while_raised() {
    let mut h = Harness::new();
    let a = cold_key(&mut h, b"k", b"v1");
    let hash = KeyHasher::default().hash(b"k");
    h.table.shadow_fence(true);
    assert_eq!(h.table.shadow_admit(hash, a, 64), Err(ShadowRefusal::Fence));
    assert_eq!(h.table.shadow_counters().fallback_fence, 1);
    assert_eq!(h.table.shadow_counters().dbsize_drains, 1);
    h.table.shadow_fence(false);
    assert_eq!(h.table.shadow_admit(hash, a, 64), Ok(()));
}

/// ADR-0093 A3: enumeration names a collision key while its slot is a
/// ticket's cold address.
#[test]
fn scan_names_a_collision_key() {
    let (k1, k2) = collision_pair(4);
    let mut h = Harness::new();
    let a = cold_key(&mut h, &k1, b"one");
    let (_, b2) = h.shadow_set(&k2, b"two");
    let mut seen = Vec::new();
    let mut cursor = 0;
    loop {
        cursor = h.table.scan_slots(cursor, 64, |_, addr| seen.push(addr));
        if cursor == 0 {
            break;
        }
    }
    assert!(seen.contains(&a), "k1's slot is named");
    assert!(seen.contains(&b2));
    let named: Vec<Vec<u8>> = seen
        .iter()
        .map(|addr| match h.table.space().resolve(*addr) {
            AddrClass::Cold => TieredTable::decode_record(&h.tier[&addr.to_raw()]).key.to_vec(),
            _ => h.table.record(*addr).key.to_vec(),
        })
        .collect();
    assert!(named.contains(&k1) && named.contains(&k2), "both keys by name");
}

/// ADR-0093 D3/A1: `DEL` of a winner whose twin is a collision key
/// verifies first — the verdict ends the ticket and the other key
/// stays; a verified same-key ticket lets `DEL` skip the read.
#[test]
fn delete_of_a_winner_whose_twin_is_a_collision_key_leaves_the_key() {
    let (k1, k2) = collision_pair(5);
    let mut h = Harness::new();
    let a = cold_key(&mut h, &k1, b"one");
    let (_, b2) = h.shadow_set(&k2, b"two");
    let ticket = h.table.shadow_of_winner(b2).expect("open");
    assert_eq!(ticket.verified_len, None);
    let image = h.tier[&a.to_raw()].clone();
    assert_eq!(h.table.verify_shadow(ticket.hash, ticket.cold, &image), ShadowVerdict::Collision);
    assert!(h.table.shadow_of_winner(b2).is_none(), "the ticket ended");
    let len = h.table.record(b2).encoded_len;
    h.table.delete(ticket.hash, b2, len);
    assert_eq!(h.value_of(&k2), None);
    assert_eq!(h.value_of(&k1).as_deref(), Some(&b"one"[..]), "k1 untouched");
    assert_eq!(h.table.len(), 1);
    h.check_accounting();
    // The same-key shape: verified, then DEL needs no read.
    let (_, b1) = h.shadow_set(&k1, b"one-v2");
    let t = h.table.shadow_of_winner(b1).expect("open");
    assert_eq!(h.table.verify_shadow(t.hash, t.cold, &image), ShadowVerdict::SameKey);
    let t = h.table.shadow_of_winner(b1).expect("still open, verified");
    assert_eq!(t.verified_len, Some(image.len() as u32));
    assert_eq!(h.table.shadow_unverified(), 0);
    assert_eq!(h.table.len(), 1, "exact with the verified ticket open");
}

/// A recovered-life table (pre-life addresses below `origin`) with the
/// manifested file the refs count into.
fn recovered_table() -> TieredTable {
    recovered_table_sized(64)
}

/// [`recovered_table`] pre-sized for `initial_keys` (a test that crafts
/// home-group collisions needs the final group mask up front — growth
/// would re-home half of them).
fn recovered_table_sized(initial_keys: usize) -> TieredTable {
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    let origin = LogicalAddr::from_raw(1 << 20).expect("fits");
    let mut t = TieredTable::new(
        AddressSpaceConfig {
            reserve_bytes: RING as usize,
            page_bytes: PAGE as usize,
            life_origin: origin,
        },
        DemotionConfig::for_budget(RING, PAGE),
        initial_keys,
        KeyHasher::default(),
        &census,
        &mut InstanceIssuer::new(),
    )
    .expect("reservation");
    t.seed_recovered_files(
        &[inf_log::TierFileMeta {
            id: 0,
            base: LogicalAddr::ZERO,
            data_len: 1 << 19,
            reason: inf_log::tier::SealReason::Recovered,
            path: Path::new("shard-0/cold/tier-000000.itier").to_path_buf(),
        }],
        7,
    );
    t
}

/// A record image for `key` (the bytes a tier file would hold), built
/// in a scratch table — the address is irrelevant to the image.
fn record_image(key: &[u8], value: &[u8]) -> Vec<u8> {
    let mut scratch = Harness::new();
    let addr = scratch.insert(key, value);
    let len = scratch.table.record(addr).encoded_len;
    scratch.table.record_bytes(addr, len).to_vec()
}

/// ADR-0093 A4/A4′ (the review's mis-pair, reconstructed): two RAM
/// keys with one hash beside a cold twin — the rebuild forms no ticket
/// and hands the slot back as `Ambiguous`; the settle reads it and pairs
/// it with its **true** owner by full key, whichever of the two it is,
/// without ever registering a ticket; a third key's record is
/// `Distinct` and stays.
#[test]
fn rebuild_settles_an_ambiguous_twin_against_its_true_owner() {
    let (k1, k2) = collision_pair(6);
    let hash = KeyHasher::default().hash(&k1);
    let pre_life = LogicalAddr::from_raw(4096).expect("fits");
    for (twin_key, twin_value) in [(&k1, &b"one-old"[..]), (&k2, &b"two-old"[..])] {
        let mut t = recovered_table();
        t.replay_ref(hash, pre_life);
        let b1 = image(&mut t, &k1, b"one", hash);
        let b2 = image(&mut t, &k2, b"two", hash);
        let mut handed: Vec<SettleSlot> = Vec::new();
        let image = record_image(twin_key, twin_value);
        t.rebuild_shadow_tickets(|slot| -> Result<KeyWindow, String> {
            handed.push(*slot);
            Ok(window_of(&image))
        })
        .expect("settles");
        assert_eq!(t.shadow_pending(), 0, "no guess, no ticket");
        assert_eq!(handed.len(), 1);
        assert_eq!(
            (handed[0].hash, handed[0].cold, handed[0].reason),
            (hash, pre_life, SettleReason::Ambiguous)
        );
        assert!(!t.contains_pair(hash, pre_life), "the twin settled");
        assert_eq!(t.len(), 2);
        let owner = if twin_key == &k1 { b1 } else { b2 };
        let other = if twin_key == &k1 { b2 } else { b1 };
        assert_eq!(
            t.take_displacement_origins(hash, owner).iter().map(|(o, _)| *o).collect::<Vec<_>>(),
            vec![pre_life.to_raw()],
            "chained into the true owner"
        );
        assert!(t.take_displacement_origins(hash, other).is_empty());
        let c = t.shadow_counters();
        assert_eq!(
            (c.rebuild_reads, c.rebuild_settled_same_key, c.rebuild_settled_distinct),
            (1, 1, 0)
        );
    }
    // A third key's record under the same hash: distinct, untouched.
    let mut t = recovered_table();
    t.replay_ref(hash, pre_life);
    image(&mut t, &k1, b"one", hash);
    image(&mut t, &k2, b"two", hash);
    let [_, _, k3] = forced_collision_triple(6);
    assert_eq!(KeyHasher::default().hash(&k3), hash, "a third key with the same hash");
    let image = record_image(&k3, b"three");
    let mut handed = 0usize;
    t.rebuild_shadow_tickets(|_| -> Result<KeyWindow, String> {
        handed += 1;
        Ok(window_of(&image))
    })
    .expect("settles");
    assert_eq!(handed, 1);
    assert!(t.contains_pair(hash, pre_life));
    assert_eq!(t.shadow_pending(), 0);
    assert_eq!(t.len(), 3, "three slots, three keys, no ticket");
    assert_eq!(t.shadow_counters().rebuild_settled_distinct, 1);
}

/// ADR-0093 A4′/D7 (the review's "more than 4 096 candidates"): the
/// rebuild forms at most `SHADOW_TICKETS_CAP` tickets and hands every
/// excess pair back `OverCap`, one at a time — the maps never exceed the
/// cap **at any step** (asserted between every slot through the cursor
/// API), every excess pair settles at boot without a ticket, and the
/// finished table counts every key once.
#[test]
fn rebuild_sends_pairs_beyond_the_cap_to_the_boot_settle_one_at_a_time() {
    const EXCESS: usize = 50;
    let mut t = recovered_table_sized(2 * (SHADOW_TICKETS_CAP + EXCESS));
    let mut images: HashMap<u64, Vec<u8>> = HashMap::new();
    let mut addr = 64u64;
    for i in 0..SHADOW_TICKETS_CAP + EXCESS {
        let key = format!("cap:{i}").into_bytes();
        let hash = KeyHasher::default().hash(&key);
        let pre = LogicalAddr::from_raw(addr).expect("fits");
        t.replay_ref(hash, pre);
        images.insert(addr, record_image(&key, b"old"));
        image(&mut t, &key, b"new", hash);
        addr += 64;
    }
    let mut rebuild = t.begin_shadow_rebuild();
    let mut handed = 0usize;
    while let Some(slot) = t.shadow_rebuild_next(&mut rebuild) {
        assert!(t.shadow_pending() <= SHADOW_TICKETS_CAP, "the cap holds at every step");
        assert_eq!(slot.reason, SettleReason::OverCap);
        handed += 1;
        let image = &images[&slot.cold.to_raw()];
        let key = inf_store::ColdKey::from_window(image, image.len() as u64, slot.hash, |k| {
            KeyHasher::default().hash(k)
        })
        .expect("a verified record of the slot's hash");
        let outcome = t.settle_rebuilt_slot(slot.cold, key);
        assert_eq!(outcome, Ok(SettleOutcome::SameKey));
        assert!(!t.contains_pair(slot.hash, slot.cold), "the excess pair settled at boot");
        assert_eq!(t.shadow_pending(), SHADOW_TICKETS_CAP, "never registered");
    }
    assert_eq!(handed, EXCESS);
    assert_eq!(t.shadow_pending(), SHADOW_TICKETS_CAP);
    assert_eq!(t.shadow_counters().rebuild_over_cap, EXCESS as u64);
    assert_eq!(t.shadow_counters().rebuild_settled_same_key, EXCESS as u64);
    assert_eq!(t.len(), SHADOW_TICKETS_CAP + EXCESS, "every key once");
}

/// The rebuild a bounded number of probe groups a call (ADR-0174 A1.3):
/// driven at one and at three groups a call, no call scans more than its
/// bound, every call but a returned slot's or the last one scans exactly
/// it, the groups scanned cover every probe group of the index, and the
/// table ends where the whole rebuild leaves it — the same tickets, the same
/// slots handed back in the same order, the same settles.
#[test]
fn a_rebuild_stepped_a_few_groups_a_call_ends_where_the_whole_rebuild_does() {
    const EXCESS: usize = 50;
    let build = || {
        let mut t = recovered_table_sized(2 * (SHADOW_TICKETS_CAP + EXCESS));
        let mut images: HashMap<u64, Vec<u8>> = HashMap::new();
        let mut addr = 64u64;
        for i in 0..SHADOW_TICKETS_CAP + EXCESS {
            let key = format!("cap:{i}").into_bytes();
            let hash = KeyHasher::default().hash(&key);
            t.replay_ref(hash, LogicalAddr::from_raw(addr).expect("fits"));
            images.insert(addr, record_image(&key, b"old"));
            image(&mut t, &key, b"new", hash);
            addr += 64;
        }
        (t, images)
    };
    let (mut whole, images) = build();
    let mut handed_whole = Vec::new();
    whole
        .rebuild_shadow_tickets(|slot| -> Result<KeyWindow, String> {
            handed_whole.push(slot.cold);
            Ok(window_of(&images[&slot.cold.to_raw()]))
        })
        .expect("the whole rebuild");
    for max in [1usize, 3] {
        let (mut t, images) = build();
        let mut rebuild = t.begin_shadow_rebuild();
        let (mut handed, mut groups) = (Vec::new(), 0usize);
        // Bound: every call scans a group or hands back a slot.
        loop {
            let step = t.shadow_rebuild_step(&mut rebuild, max);
            let (RebuildStep::Settle { groups: scanned, .. }
            | RebuildStep::More { groups: scanned }
            | RebuildStep::Done { groups: scanned }) = step;
            assert!(scanned <= max, "a call scanned {scanned} groups over its bound {max}");
            groups += scanned;
            match step {
                RebuildStep::Settle { slot, .. } => {
                    handed.push(slot.cold);
                    let window = Ok::<_, String>(window_of(&images[&slot.cold.to_raw()]));
                    let outcome = t.settle_rebuilt_window(slot, window).expect("a settle");
                    assert_eq!(outcome, SettleOutcome::SameKey);
                }
                RebuildStep::More { groups: scanned } => {
                    assert_eq!(scanned, max, "More at its bound")
                }
                RebuildStep::Done { .. } => break,
            }
        }
        assert!(
            groups >= t.index_group_count(),
            "{groups} groups scanned, every one at least once"
        );
        assert_eq!(handed, handed_whole, "the slots handed back, in the whole rebuild's order");
        assert_eq!(t.shadow_pending(), whole.shadow_pending(), "the same tickets");
        assert_eq!(t.shadow_counters(), whole.shadow_counters(), "the same counters at {max}");
        assert_eq!(t.len(), whole.len(), "every key once");
    }
    assert_eq!(handed_whole.len(), EXCESS, "VACUOUS: the pairs past the cap");
}

/// Keys whose home group under the default hasher is `home` at `mask`
/// (brute force — the keyed hash gives no shortcut, which is the point
/// of ADR-0232; a test may spend the trials).
fn keys_in_home_group(mask: usize, home: usize, count: usize, salt: &str) -> Vec<Vec<u8>> {
    let mut out = Vec::with_capacity(count);
    let mut i = 0u64;
    while out.len() < count {
        let key = format!("{salt}:{i}").into_bytes();
        if (KeyHasher::default().hash(&key) as usize) & mask == home {
            out.push(key);
        }
        i += 1;
    }
    out
}

/// ADR-0093 A4′ (the review's "more than one probe group"): a home
/// group whose chain spans several 16-slot probe groups — 24 same-key
/// pairs (48 entries) and one ambiguous triple all homed on one group —
/// is walked one probe group at a time, the ambiguous slot settles
/// **mid-chain** (a mutation between steps), and every pair on the
/// chain is still found: 24 tickets, one settle, no slot missed.
#[test]
fn rebuild_walks_a_displaced_chain_and_settles_mid_chain() {
    const PAIRS: usize = 24;
    let mut t = recovered_table_sized(4096);
    let mask = t.index_group_count() - 1;
    assert!(mask >= 255, "the table must not grow under this test (mask {mask})");
    let home = 5usize;
    let keys = keys_in_home_group(mask, home, PAIRS, "chain");
    // An ambiguous triple homed on the same group: two RAM keys with one
    // hash beside a cold twin of the first.
    let mut tag = 0u64;
    let (k1, k2) = loop {
        let (k1, k2) = forced_collision_pair(tag);
        if (KeyHasher::default().hash(&k1) as usize) & mask == home {
            break (k1, k2);
        }
        tag += 1;
    };
    let mut images: HashMap<u64, Vec<u8>> = HashMap::new();
    let mut addr = 64u64;
    let mut place = |t: &mut TieredTable, key: &[u8], old: &[u8], new: &[u8]| {
        let hash = KeyHasher::default().hash(key);
        let pre = LogicalAddr::from_raw(addr).expect("fits");
        t.replay_ref(hash, pre);
        images.insert(addr, record_image(key, old));
        image(t, key, new, hash);
        addr += 64;
    };
    // Interleave the triple among the pairs so its settle lands mid-walk.
    for (i, key) in keys.iter().enumerate() {
        place(&mut t, key, b"old", b"new");
        if i == PAIRS / 2 {
            place(&mut t, &k1, b"one-old", b"one");
            let hash = KeyHasher::default().hash(&k2);
            image(&mut t, &k2, b"two", hash);
        }
    }
    assert_eq!(t.index_group_count() - 1, mask, "no growth");
    let mut handed: Vec<SettleSlot> = Vec::new();
    t.rebuild_shadow_tickets(|slot| -> Result<KeyWindow, String> {
        handed.push(*slot);
        Ok(window_of(&images[&slot.cold.to_raw()]))
    })
    .expect("settles");
    assert_eq!(handed.len(), 1, "exactly the ambiguous slot was read");
    assert_eq!(handed[0].reason, SettleReason::Ambiguous);
    assert_eq!(t.shadow_pending(), PAIRS, "every pair on the displaced chain ticketed");
    for key in &keys {
        let hash = KeyHasher::default().hash(key);
        let TieredLookup::Ram(winner) = t.lookup(key, hash, &[]) else { panic!("ram") };
        assert!(t.shadow_of_winner(winner).is_some(), "{}", String::from_utf8_lossy(key));
    }
    let c = t.shadow_counters();
    assert_eq!((c.rebuild_reads, c.rebuild_settled_same_key), (1, 1));
    assert_eq!(t.len(), PAIRS + 2, "24 keys + the two colliding keys");
}

/// ADR-0174 D3 (the settle read's identity): a
/// rebuilt slot whose bytes are another key's record, carry a type tag
/// of 0, or claim a length past the file's end is a **typed** refusal
/// naming the check — never "distinct", never a settle; a record shorter
/// than the key window at its file's end settles (the window is clamped
/// to the file). Red under `inf_canary_replay_settle_unchecked`, where
/// the constructor checks nothing and each refusal arm settles or stays.
#[test]
fn a_rebuilt_slot_settles_only_on_a_verified_record_of_its_hash() {
    use inf_store::ColdKeyError;
    let pre_life = LogicalAddr::from_raw(4096).expect("fits");
    let mut misplaced = record_image(b"k", b"old");
    misplaced[0] &= 0x0F; // a type tag of 0
    let own = record_image(b"k", b"old");
    type Expected = fn(&ColdKeyError) -> bool;
    let arms: [(&str, KeyWindow, Expected); 3] = [
        ("another key's record", window_of(&record_image(b"other", b"x")), |e| {
            matches!(e, ColdKeyError::HashMismatch { .. })
        }),
        ("a type tag of 0", window_of(&misplaced), |e| {
            matches!(e, ColdKeyError::TypeTag { bits: 0 })
        }),
        (
            "a length past the file",
            KeyWindow { bytes: own.clone(), left: own.len() as u64 - 1 },
            |e| matches!(e, ColdKeyError::LengthPastFile { .. }),
        ),
    ];
    for (name, window, is_expected) in arms {
        let (k1, k2) = collision_pair(6);
        let hash = KeyHasher::default().hash(&k1);
        let mut t = recovered_table();
        t.replay_ref(hash, pre_life);
        image(&mut t, &k1, b"one", hash);
        image(&mut t, &k2, b"two", hash);
        let err = t
            .rebuild_shadow_tickets(|_| -> Result<KeyWindow, String> { Ok(window.clone()) })
            .expect_err(name);
        match err {
            ShadowRebuildError::Identity { slot, cause } => {
                assert_eq!(slot.cold, pre_life, "{name}");
                assert!(is_expected(&cause), "{name}: {cause}");
            }
            other => panic!("{name}: {other}"),
        }
        assert!(t.contains_pair(hash, pre_life), "{name}: the slot stays, unsettled");
        assert_eq!(t.shadow_counters().rebuild_settled_distinct, 0, "{name}: never distinct");
        assert_eq!(t.shadow_counters().rebuild_settled_same_key, 0, "{name}: never settled");
    }
    // The legal short window: a record shorter than the key window at
    // its file's end, the window clamped to the file — read because two
    // RAM siblings share its hash, settled against its true owner.
    let (k1, k2) = collision_pair(6);
    let hash = KeyHasher::default().hash(&k1);
    let mut t = recovered_table();
    t.replay_ref(hash, pre_life);
    let b1 = image(&mut t, &k1, b"one", hash);
    image(&mut t, &k2, b"two", hash);
    let short = record_image(&k1, b"v");
    assert!(short.len() < TieredTable::KEY_PREFIX_LEN, "shorter than the key window");
    let mut handed = 0usize;
    t.rebuild_shadow_tickets(|_| -> Result<KeyWindow, String> {
        handed += 1;
        Ok(window_of(&short))
    })
    .expect("a verified short record settles");
    assert_eq!(handed, 1);
    assert!(!t.contains_pair(hash, pre_life), "settled");
    assert_eq!(t.take_displacement_origins(hash, b1).len(), 1, "chained into its owner");
    assert_eq!(t.shadow_counters().rebuild_settled_same_key, 1);
}

/// ADR-0093 A4′ (the review's "full origin lists"): at boot the origin
/// lists are empty and a checkpoint names one cold record per key, so a
/// fourth same-key twin of one winner is input no engine wrote — the
/// settle answers a **typed** `OriginRoom` error (the recovery's
/// fail-stop class), never a panic and never a ticket past the cap; the
/// first three settled exactly.
#[test]
fn a_fourth_same_key_twin_at_boot_is_a_typed_settle_error() {
    let (k1, k2) = collision_pair(8);
    let hash = KeyHasher::default().hash(&k1);
    let mut t = recovered_table();
    let twins: Vec<LogicalAddr> =
        (1..=4u64).map(|i| LogicalAddr::from_raw(i * 4096).expect("fits")).collect();
    for twin in &twins {
        t.replay_ref(hash, *twin);
    }
    let b1 = image(&mut t, &k1, b"one", hash);
    image(&mut t, &k2, b"two", hash);
    let image = record_image(&k1, b"one-old");
    let err = t
        .rebuild_shadow_tickets(|_| -> Result<KeyWindow, String> { Ok(window_of(&image)) })
        .expect_err("the fourth twin has no origin room");
    match err {
        ShadowRebuildError::Settle { slot, cause: SettleError::OriginRoom { winner, cold } } => {
            assert_eq!(slot.reason, SettleReason::Ambiguous);
            assert_eq!((winner, cold), (b1, slot.cold));
            assert!(twins.contains(&cold));
        }
        other => panic!("{other}"),
    }
    assert_eq!(t.shadow_pending(), 0, "no ticket was registered by the boot");
    assert_eq!(t.shadow_counters().rebuild_settled_same_key, 3);
    assert_eq!(t.take_displacement_origins(hash, b1).len(), 3, "three settled, exactly");
    assert_eq!(twins.iter().filter(|a| t.contains_pair(hash, **a)).count(), 1, "one left");
}

/// ADR-0093 D7 as amended (A4′): the ticket cap is mechanical — a
/// registration at the cap is a violated invariant (every producer
/// checks first), asserted in release.
#[test]
#[should_panic(expected = "SHADOW_TICKETS_CAP")]
fn registering_at_the_cap_panics() {
    let mut t = recovered_table_sized(2 * SHADOW_TICKETS_CAP + 8);
    let mut addr = 64u64;
    for i in 0..=SHADOW_TICKETS_CAP {
        let key = format!("cap:{i}").into_bytes();
        let hash = KeyHasher::default().hash(&key);
        let pre = LogicalAddr::from_raw(addr).expect("fits");
        t.replay_ref(hash, pre);
        let winner = image(&mut t, &key, b"new", hash);
        t.register_shadow(hash, pre, winner);
        addr += 64;
    }
}

/// A ticket settles under a checkpoint's walk (ADR-0260 D9): the twin's slot
/// goes, its address chains and the winner's pin lifts, so no ticket holds the
/// head as long as a walk, and the space's account is exact throughout. The
/// file's own bytes are `tiered_replay`'s
/// `a_ticket_settled_under_a_walk_is_counted_dead_once_over_a_boot`.
#[test]
fn a_ticket_settles_under_a_walk_and_lets_the_head_go() {
    let mut h = Harness::new();
    let a = cold_key(&mut h, b"k", b"v1");
    let (_, b) = h.shadow_set(b"k", b"v2");
    let watermark = h.table.begin_ckpt_walk(1);
    assert!(h.table.shadow_pinned_bytes() > 0 && a < watermark, "VACUOUS: no pin, or no twin");
    assert_eq!(h.table.shadow_work(4).len(), 1, "the read is legal under a walk");
    let hash = KeyHasher::default().hash(b"k");
    let image = h.tier[&a.to_raw()].clone();
    let verdict = h.table.resolve_shadow(hash, a, &image);
    assert_eq!(verdict, ShadowVerdict::SameKey, "a ticket waits for the walk");
    assert_eq!((h.table.shadow_pending(), h.table.shadow_pinned_bytes()), (0, 0));
    assert!(!h.table.contains_pair(hash, a) && h.table.contains_pair(hash, b));
    h.check_accounting();
    h.table.end_ckpt_walk();
    let c = h.table.shadow_counters();
    assert_eq!((c.resolved_same_key, c.verified, c.deferred_walk), (1, 1, 1));
    assert_eq!(h.table.take_displacement_origins(hash, b), vec![(a.to_raw(), 1)]);
    h.check_accounting();
}

/// ADR-0093 A1 (verify/settle split): a ticket that `DBSIZE`'s drain verified
/// settles at the next round **without a read**, under a walk too, and `len()`
/// was exact throughout.
#[test]
fn a_verified_ticket_settles_without_a_read() {
    for walked in [false, true] {
        let mut h = Harness::new();
        let a = cold_key(&mut h, b"k", b"v1");
        let (_, b) = h.shadow_set(b"k", b"v2");
        let hash = KeyHasher::default().hash(b"k");
        let image = h.tier[&a.to_raw()].clone();
        assert_eq!(h.table.verify_shadow(hash, a, &image), ShadowVerdict::SameKey);
        let t = h.table.shadow_of_winner(b).expect("open");
        assert_eq!(t.verified_len, Some(image.len() as u32));
        assert_eq!((h.table.shadow_unverified(), h.table.len()), (0, 1), "exact: verified");
        if walked {
            h.table.begin_ckpt_walk(1);
        }
        assert!(h.table.shadow_work(4).is_empty(), "settled, nothing to read");
        assert_eq!((h.table.shadow_pending(), h.table.len()), (0, 1), "walk {walked}");
        assert!(!h.table.contains_pair(hash, a));
        let c = h.table.shadow_counters();
        assert_eq!((c.settled_without_read, c.resolved_same_key, c.verified), (1, 1, 1));
        h.check_accounting();
    }
}

/// ADR-0093 A6: the pinned-suffix peak folds on every tail advance
/// while a ticket is open — an unrelated write after registration moves
/// the peak, which the registration-time sample missed.
#[test]
fn the_pinned_peak_folds_on_unrelated_writes() {
    let mut h = Harness::new();
    cold_key(&mut h, b"k", b"v1");
    let (_, b) = h.shadow_set(b"k", b"v2");
    let at_registration = h.table.shadow_counters().pinned_bytes_peak;
    assert_eq!(at_registration, h.table.space().tail().to_raw() - b.to_raw());
    for i in 0..4u32 {
        h.insert(format!("unrelated:{i}").as_bytes(), &[0x5A; 900]);
    }
    let now = h.table.space().tail().to_raw() - b.to_raw();
    assert!(now > at_registration);
    assert_eq!(h.table.shadow_counters().pinned_bytes_peak, now, "the peak is the real peak");
    assert_eq!(h.table.shadow_pinned_bytes(), now);
}

/// ADR-0093 A5: a settle whose winner has no origin room is deferred
/// (verified, pinned) — never a panic — and settles once the winner's
/// next displacement drains its list.
#[test]
fn a_full_origin_list_defers_the_settle_until_the_winner_moves() {
    let key = b"k".to_vec();
    let hash = KeyHasher::default().hash(&key);
    let mut t = recovered_table();
    let twins: Vec<LogicalAddr> =
        (1..=4u64).map(|i| LogicalAddr::from_raw(i * 4096).expect("fits")).collect();
    for twin in &twins {
        t.replay_ref(hash, *twin);
    }
    let winner = image(&mut t, &key, b"new", hash);
    t.rebuild_shadow_tickets(no_settle).expect("one RAM sibling: four tickets");
    assert_eq!(t.shadow_pending(), 4);
    let image = record_image(&key, b"old");
    let mut verdicts = Vec::new();
    for twin in &twins {
        verdicts.push(t.resolve_shadow(hash, *twin, &image));
    }
    assert_eq!(
        verdicts,
        [
            ShadowVerdict::SameKey,
            ShadowVerdict::SameKey,
            ShadowVerdict::SameKey,
            ShadowVerdict::Deferred
        ]
    );
    assert_eq!(t.shadow_counters().deferred_origin, 1);
    assert_eq!(t.shadow_pending(), 1);
    assert_eq!(t.shadow_unverified(), 0);
    assert_eq!(t.len(), 1, "exact throughout");
    // The winner's displacement takes its origins; the settle proceeds.
    assert_eq!(t.take_displacement_origins(hash, winner).len(), 3);
    assert_eq!(t.shadow_settle_verified(), 1);
    assert_eq!(t.shadow_pending(), 0);
    assert!(!t.contains_pair(hash, twins[3]));
    assert_eq!(t.take_displacement_origins(hash, winner).len(), 1);
}

/// F-L07-02 (full-codebase review, lane L07): verified tickets settle in
/// the registry's order — oldest winner, then ascending cold address —
/// never in a hash map's per-process order. Four same-key twins on one
/// rebuilt winner, all verified and none settled, then one round against
/// `RELOC_ORIGIN_CAP` (3): the **highest** cold address is the one that
/// meets the cap and the winner's origins chain ascending. Sixteen fresh
/// tables = sixteen hash seeds; pre-fix the survivor varied across them.
#[test]
fn deferred_settles_run_in_registry_order_not_hash_order() {
    let key = b"k".to_vec();
    let hash = KeyHasher::default().hash(&key);
    for round in 0..16u32 {
        let mut t = recovered_table();
        let twins: Vec<LogicalAddr> =
            (1..=4u64).map(|i| LogicalAddr::from_raw(i * 4096).expect("fits")).collect();
        for twin in &twins {
            t.replay_ref(hash, *twin);
        }
        let winner = image(&mut t, &key, b"new", hash);
        t.rebuild_shadow_tickets(no_settle).expect("one RAM sibling: four tickets");
        assert_eq!(t.shadow_pending(), 4);
        let image = record_image(&key, b"old");
        for twin in &twins {
            assert_eq!(t.verify_shadow(hash, *twin, &image), ShadowVerdict::SameKey, "{round}");
        }
        assert_eq!((t.shadow_unverified(), t.shadow_pending()), (0, 4));
        assert_eq!(t.shadow_settle_verified(), 3, "round {round}: three fit the origin cap");
        assert!(
            t.contains_pair(hash, twins[3]),
            "round {round}: the highest cold address is the deferred one"
        );
        for twin in &twins[..3] {
            assert!(!t.contains_pair(hash, *twin), "round {round}: settled in order");
        }
        let origins: Vec<u64> =
            t.take_displacement_origins(hash, winner).iter().map(|(o, _)| *o).collect();
        let want: Vec<u64> = twins[..3].iter().map(|a| a.to_raw()).collect();
        assert_eq!(origins, want, "round {round}: the origins chain in cold order");
    }
}

// ---- compaction over the real pipeline (MemFs) --------------------------

const NS: NsId = NsId(37);
const FILE_CAPACITY: u64 = 4 << 10;

struct Rig {
    table: TieredTable,
    fs: MemFs,
    flush: TierFlush<MemFs>,
}

impl Rig {
    fn new() -> Rig {
        let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
        // A zero mutable target: every page but the tail's seals, so the
        // first file fills, overflows and seals under a small corpus.
        let demote =
            DemotionConfig { mem_budget_bytes: 1 << 20, mutable_permille: 0, slice_bytes: PAGE };
        let fs = MemFs::new();
        let table = TieredTable::new(
            AddressSpaceConfig {
                reserve_bytes: demote.ring_reserve_bytes().expect("valid budget"),
                page_bytes: PAGE as usize,
                life_origin: LogicalAddr::ZERO,
            },
            demote,
            2048,
            KeyHasher::default(),
            &census,
            &mut InstanceIssuer::new(),
        )
        .expect("ring");
        let flush = TierFlush::new(
            fs.clone(),
            TierFlushConfig {
                shard_dir: Path::new("shard-0").to_path_buf(),
                cell: 0,
                ns: NS,
                mode: TierIoMode::Buffered,
                file_capacity: FILE_CAPACITY,
                slice_bytes: PAGE,
                record_len_max: 16 << 20,
            },
            0,
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        Rig { table, fs, flush }
    }

    fn maintain(&mut self) {
        loop {
            let sealed = self.table.seal_slice();
            let f = self.table.flush_slice(&mut self.flush).expect("flush slice");
            let released = self.table.release_slice();
            if sealed + released + f.appended_bytes + u64::from(f.gaps_crossed) == 0 {
                break;
            }
        }
    }

    fn read_cold(&self, addr: u64, len: usize) -> Option<Vec<u8>> {
        let contains = |base: u64, flen: u64| addr >= base && addr + len as u64 <= base + flen;
        let (base, path) = self
            .flush
            .sealed()
            .iter()
            .find(|m| contains(m.base.to_raw(), m.data_len))
            .map(|m| (m.base.to_raw(), m.path.clone()))
            .or_else(|| {
                let (_, base, _, durable_len, path) = self.flush.active()?;
                contains(base.to_raw(), durable_len).then(|| (base.to_raw(), path.to_path_buf()))
            })?;
        let image = self.fs.contents(&path)?;
        let (first, count, skip) = tier_frame_span(addr - base, len);
        let from = tier_frame_offset(first) as usize;
        let to = from + count as usize * TIER_FRAME_BYTES;
        let mut out = Vec::new();
        tier_extract(image.get(from..to)?, skip, len, &mut out).ok()?;
        Some(out)
    }

    /// The synchronous overwrite of a cold key (the pre-S37 shape).
    fn sync_overwrite_cold(&mut self, key: &[u8], value: &[u8]) {
        let hash = KeyHasher::default().hash(key);
        let TieredLookup::Cold(addr) = self.table.lookup(key, hash, &[]) else { panic!("cold") };
        let head = self.read_cold(addr.to_raw(), TieredTable::RECORD_HEADER_LEN).expect("head");
        let len = TieredTable::record_len_from_header(&head);
        let image = self.read_cold(addr.to_raw(), len).expect("record");
        let parts = TieredTable::decode_record(&image);
        assert_eq!(parts.key, key);
        self.table
            .overwrite(key, value, hash, addr, parts.encoded_len, parts.version)
            .expect("fits");
    }
}

/// ADR-0093 D6 (I6): copy-forward defers a ticket's cold slot — counted,
/// the file not finalized — and reads the file again after the ticket ends,
/// not before: the slot of another key that shares the hash is relocated,
/// and the one key's own older slot is dead, with nothing left to read.
#[test]
fn compaction_defers_a_tickets_cold_slot_until_resolution() {
    let (k1, k2) = collision_pair(7);
    a_tickets_slot_waits_for_its_end(&k1, &k1, ShadowVerdict::SameKey);
    a_tickets_slot_waits_for_its_end(&k1, &k2, ShadowVerdict::Collision);
}

/// `winner` is written over the cold `twin` by a ticket that ends in `verdict`.
fn a_tickets_slot_waits_for_its_end(twin: &[u8], winner: &[u8], verdict: ShadowVerdict) {
    let mut rig = Rig::new();
    rig.table.set_shadow_enabled(true);
    rig.table.set_compaction_config(CompactionConfig { dead_ratio_pct: 50, slice_bytes: 1 << 20 });
    let hash = KeyHasher::default().hash(twin);
    for i in 0..8u32 {
        let key = if i == 1 { twin.to_vec() } else { format!("c:{i}").into_bytes() };
        rig.table.insert(&key, &[0x44; 900], KeyHasher::default().hash(&key)).expect("fits");
    }
    // Filler past the third commit page: the seal lands on page marks,
    // so the first file (c:0..c:3, 4 × 911 B) fills, overflows and seals.
    for i in 0..6u32 {
        let key = format!("f:{i}");
        rig.table
            .insert(key.as_bytes(), &[0x77; 900], KeyHasher::default().hash(key.as_bytes()))
            .expect("fits");
    }
    rig.maintain();
    assert!(!rig.flush.sealed().is_empty(), "the first file sealed");
    assert!(
        matches!(rig.table.lookup(twin, hash, &[]), TieredLookup::Cold(_)),
        "the twin went cold"
    );
    let ShadowProbe::One(a) = rig.table.shadow_probe(twin, hash) else { panic!("cold") };
    rig.table.shadow_admit(hash, a, 920).expect("admitted");
    let b = rig.table.insert(winner, &[0x55; 900], hash).expect("fits");
    rig.table.register_shadow(hash, a, b);
    // Kill the ticket's file-mates synchronously so the file crosses the
    // dead-ratio trigger with the ticket's slot still live in it.
    for key in [b"c:0".as_slice(), b"c:2", b"c:3"] {
        rig.sync_overwrite_cold(key, &[0x66; 900]);
    }
    rig.maintain();
    let CompactionWork::Read { file_id, addr, len } =
        rig.table.compaction_work(&rig.flush, false, 1 << 20)
    else {
        panic!("a candidate file exists");
    };
    let chunk = rig.read_cold(addr.to_raw(), usize::try_from(len).expect("fits")).expect("chunk");
    let applied = rig.table.compaction_apply(file_id, addr, &chunk);
    assert!(applied.deferred >= 1, "the ticket's slot deferred: {applied:?}");
    assert!(!applied.file_scanned, "a deferred record blocks finalization");
    assert!(rig.table.is_shadow_cold(a), "still slotted, still the ticket's");
    for _ in 0..100 {
        let work = rig.table.compaction_work(&rig.flush, false, 1 << 20);
        let again = matches!(work, CompactionWork::Read { file_id: read, .. } if read == file_id);
        assert!(!again, "the file is read again with its ticket still open");
    }
    assert_eq!(rig.table.shadow_counters().compaction_deferred, 1);
    let TieredLookup::Ram(w) = rig.table.lookup(winner, hash, &[]) else { panic!("winner") };
    assert_eq!(w, b, "the winner serves throughout");
    // Resolve: the one key's slot is gone and its death exact.
    let head = rig.read_cold(a.to_raw(), TieredTable::RECORD_HEADER_LEN).expect("head");
    let len = TieredTable::record_len_from_header(&head);
    let image = rig.read_cold(a.to_raw(), len).expect("exact");
    assert_eq!(rig.table.resolve_shadow(hash, a, &image), verdict);
    let live = verdict == ShadowVerdict::Collision;
    assert_eq!(rig.table.contains_pair(hash, a), live);
    if live {
        let CompactionWork::Read { file_id: read, addr, len } =
            rig.table.compaction_work(&rig.flush, false, 1 << 20)
        else {
            panic!("the ticket ended and its file is offered no more");
        };
        assert_eq!(read, file_id);
        let chunk =
            rig.read_cold(addr.to_raw(), usize::try_from(len).expect("fits")).expect("chunk");
        let applied = rig.table.compaction_apply(file_id, addr, &chunk);
        assert_eq!((applied.relocated, applied.deferred, applied.file_scanned), (1, 0, true));
        assert!(!rig.table.contains_pair(hash, a), "the record moved");
    }
    let report = rig.table.space().report();
    assert_eq!(rig.table.live_bytes() + report.dead_bytes, report.allocated_bytes);
}

/// ADR-0093 A10 (review of 2026-08-30, F-L07-01; batch 23): a winner
/// lists **every** ticket naming it, ascending by cold address — the
/// `DEL` path's snapshot; `shadow_of_winner` (the delete assert's probe)
/// is its first. Resolving one leaves the rest listed — the state the
/// plane's single-ticket `DEL` used to delete into — and `delete`
/// proceeds only once every one has ended through its own removal.
#[test]
fn a_winner_lists_every_ticket_naming_it_in_cold_order() {
    let key = b"k".to_vec();
    let hash = KeyHasher::default().hash(&key);
    let mut t = recovered_table();
    let twins: Vec<LogicalAddr> =
        (1..=3u64).map(|i| LogicalAddr::from_raw(i * 4096).expect("fits")).collect();
    for twin in &twins {
        t.replay_ref(hash, *twin);
    }
    let winner = image(&mut t, &key, b"new", hash);
    t.rebuild_shadow_tickets(no_settle).expect("one RAM sibling: three tickets");
    let listed = t.shadow_tickets_of_winner(winner);
    assert_eq!(listed.iter().map(|t| t.cold).collect::<Vec<_>>(), twins, "every twin, in order");
    assert!(
        listed.iter().all(|t| t.winner == winner && t.hash == hash && t.verified_len.is_none())
    );
    assert_eq!(t.shadow_of_winner(winner).map(|t| t.cold), Some(twins[0]));
    assert!(t.shadow_tickets_of_winner(twins[0]).is_empty(), "a cold address names no winner");
    let image = record_image(&key, b"old");
    assert_eq!(t.resolve_shadow(hash, twins[1], &image), ShadowVerdict::SameKey);
    assert_eq!(
        t.shadow_tickets_of_winner(winner).iter().map(|t| t.cold).collect::<Vec<_>>(),
        vec![twins[0], twins[2]],
        "the settled one is gone, the others stay listed"
    );
    // The DEL rule per remaining twin: verify, its origins (none here),
    // its own removal — the ticket ends with the slot.
    for twin in [twins[0], twins[2]] {
        assert_eq!(t.verify_shadow(hash, twin, &image), ShadowVerdict::SameKey);
        assert!(t.take_displacement_origins(hash, twin).is_empty());
        t.delete(hash, twin, image.len());
    }
    assert!(t.shadow_tickets_of_winner(winner).is_empty(), "every ticket ended");
    let origins = t.take_displacement_origins(hash, winner);
    assert_eq!(origins.iter().map(|(a, _)| *a).collect::<Vec<_>>(), vec![twins[1].to_raw()]);
    let len = t.record(winner).encoded_len;
    t.delete(hash, winner, len);
    assert!(matches!(t.lookup(&key, hash, &[]), TieredLookup::Miss));
    assert_eq!(t.len(), 0);
}

/// ADR-0093 A13 (B23-R10): the `DEL` path walks a winner's tickets by
/// a cold-address cursor — one probe per step, ascending, `None` past
/// the last — instead of snapshotting them; a ticket ended between two
/// steps is skipped, one still open below the cursor is never revisited,
/// and the borrowed iterator lists the same set the cursor visits.
#[test]
fn the_delete_cursor_visits_every_ticket_of_a_winner_in_cold_order() {
    let key = b"k".to_vec();
    let hash = KeyHasher::default().hash(&key);
    let mut t = recovered_table();
    let twins: Vec<LogicalAddr> =
        (1..=3u64).map(|i| LogicalAddr::from_raw(i * 4096).expect("fits")).collect();
    for twin in &twins {
        t.replay_ref(hash, *twin);
    }
    let winner = image(&mut t, &key, b"new", hash);
    t.rebuild_shadow_tickets(no_settle).expect("one RAM sibling: three tickets");
    let mut walked = Vec::new();
    let mut cursor = None;
    while let Some(ticket) = t.shadow_ticket_of_winner_after(winner, cursor) {
        assert_eq!(ticket.winner, winner);
        cursor = Some(ticket.cold);
        walked.push(ticket.cold);
    }
    assert_eq!(walked, twins, "the cursor walks every ticket, ascending");
    assert_eq!(
        t.shadow_winner_tickets(winner).map(|t| t.cold).collect::<Vec<_>>(),
        twins,
        "the borrowed iterator lists the same set"
    );
    assert!(
        t.shadow_ticket_of_winner_after(twins[0], None).is_none(),
        "a cold address names no winner"
    );
    assert!(t.shadow_ticket_of_winner_after(winner, Some(twins[2])).is_none(), "past the last");
    // A ticket ended between two steps is not visited; the cursor
    // resumes above the last cold address it saw.
    let image = record_image(&key, b"old");
    let first = t.shadow_ticket_of_winner_after(winner, None).expect("first");
    assert_eq!(t.resolve_shadow(hash, twins[1], &image), ShadowVerdict::SameKey);
    let next = t.shadow_ticket_of_winner_after(winner, Some(first.cold)).expect("third");
    assert_eq!(next.cold, twins[2], "the settled middle ticket is skipped");
    assert!(t.shadow_ticket_of_winner_after(winner, Some(next.cold)).is_none());
    assert_eq!(t.shadow_tickets_of_winner(winner).len(), 2);
}

/// ADR-0093 A11 (review of 2026-08-30, F-L07-01's neighbour; batch 23):
/// a ticket's cold twin can carry relocation origins — compaction moved
/// it before the overwrite opened the ticket (admission allows up to
/// `RELOC_ORIGIN_CAP − 1`) — and the `DEL` rule takes them ahead of the
/// twin's own marker. Pre-fix the plane dropped them and the deleted key
/// resurfaced from the origin slot at the next boot (seven of 64
/// `m4-recovery` seeds).
#[test]
fn a_ticketed_twin_carries_its_relocation_origins_for_the_delete() {
    let mut rig = Rig::new();
    rig.table.set_shadow_enabled(true);
    rig.table.set_compaction_config(CompactionConfig { dead_ratio_pct: 50, slice_bytes: 1 << 20 });
    let hash = KeyHasher::default().hash(b"c:1");
    for i in 0..8u32 {
        let key = format!("c:{i}");
        rig.table
            .insert(key.as_bytes(), &[0x44; 900], KeyHasher::default().hash(key.as_bytes()))
            .expect("fits");
    }
    for i in 0..6u32 {
        let key = format!("f:{i}");
        rig.table
            .insert(key.as_bytes(), &[0x77; 900], KeyHasher::default().hash(key.as_bytes()))
            .expect("fits");
    }
    rig.maintain();
    let TieredLookup::Cold(old) = rig.table.lookup(b"c:1", hash, &[]) else { panic!("c:1 cold") };
    // Kill c:1's file-mates so the file crosses the dead-ratio trigger,
    // then relocate c:1 — its origin chains onto the copy (ADR-0059 D9).
    for key in [b"c:0".as_slice(), b"c:2", b"c:3"] {
        rig.sync_overwrite_cold(key, &[0x66; 900]);
    }
    rig.maintain();
    let CompactionWork::Read { file_id, addr, len } =
        rig.table.compaction_work(&rig.flush, false, 1 << 20)
    else {
        panic!("a candidate file exists");
    };
    let chunk = rig.read_cold(addr.to_raw(), usize::try_from(len).expect("fits")).expect("chunk");
    let applied = rig.table.compaction_apply(file_id, addr, &chunk);
    assert!(applied.relocated >= 1, "c:1 relocated: {applied:?}");
    let TieredLookup::Ram(moved) = rig.table.lookup(b"c:1", hash, &[]) else {
        panic!("the copy lands in the tail")
    };
    assert_ne!(moved, old);
    assert_eq!(rig.table.displacement_origins_len(hash, moved), 1, "the origin chained");
    // Push the copy cold again; it is now the key's one exact cold
    // candidate, origins and all.
    for i in 6..14u32 {
        let key = format!("f:{i}");
        rig.table
            .insert(key.as_bytes(), &[0x77; 900], KeyHasher::default().hash(key.as_bytes()))
            .expect("fits");
    }
    rig.maintain();
    assert_eq!(rig.table.space().resolve(moved), AddrClass::Cold, "the copy went cold");
    let ShadowProbe::One(twin) = rig.table.shadow_probe(b"c:1", hash) else {
        panic!("one exact cold candidate")
    };
    assert_eq!(twin, moved);
    rig.table.shadow_admit(hash, twin, 920).expect("one origin: room under the cap");
    let winner = rig.table.insert(b"c:1", &[0x55; 900], hash).expect("fits");
    rig.table.register_shadow(hash, twin, winner);
    assert_eq!(rig.table.displacement_origins_len(hash, twin), 1, "the ticketed twin keeps it");
    // The DEL rule (ADR-0093 D3/A11): verify by full key, then the twin's
    // origins ride the markers ahead of the twin's own.
    let head = rig.read_cold(twin.to_raw(), TieredTable::RECORD_HEADER_LEN).expect("head");
    let twin_len = TieredTable::record_len_from_header(&head);
    let image = rig.read_cold(twin.to_raw(), twin_len).expect("record");
    assert_eq!(rig.table.verify_shadow(hash, twin, &image), ShadowVerdict::SameKey);
    let origins = rig.table.take_displacement_origins(hash, twin);
    assert_eq!(
        origins.iter().map(|(a, _)| *a).collect::<Vec<_>>(),
        vec![old.to_raw()],
        "the marker run names the origin before the twin"
    );
    rig.table.delete(hash, twin, image.len());
    assert!(rig.table.shadow_tickets_of_winner(winner).is_empty(), "the ticket ended");
    assert_eq!(
        rig.table.displacement_origins_len(hash, twin),
        0,
        "nothing left keyed by a dead address"
    );
    let wlen = rig.table.record(winner).encoded_len;
    rig.table.delete(hash, winner, wlen);
    assert!(matches!(rig.table.lookup(b"c:1", hash, &[]), TieredLookup::Miss));
    let report = rig.table.space().report();
    assert_eq!(rig.table.live_bytes() + report.dead_bytes, report.allocated_bytes);
}

/// ADR-0093 A12 (batch 23 — found by phase 7c's vacuous row, N13): a
/// ticketed winner that sealing and flushing passed (D3 lets them; only
/// release is pinned) sits **below** the flushed watermark when a
/// checkpoint walk begins. D5 assumed "an image for `B` (RAM)"; the walk
/// emitted by watermark alone — refs for both, so recovery restored two
/// cold slots of one key with no RAM sibling: a stale read (`m4-tiered`
/// `GET s0 … STALE READ`) and a phantom key. Pre-fix: `refs
/// [LogicalAddr(0x0), LogicalAddr(0xb)], images []`.
#[test]
fn a_flushed_winner_is_imaged_by_the_walk_not_referenced() {
    let mut h = Harness::new();
    let a = cold_key(&mut h, b"k", b"v1");
    let (_, w) = h.shadow_set(b"k", b"v2");
    // Seal + flush everything; release stops at the pinned winner.
    let tail = h.table.space().tail();
    h.table.space_mut().advance_ro_boundary(tail);
    h.flush_to(tail.to_raw());
    let ceiling = h.table.space().release_ceiling();
    h.table.space_mut().advance_head(LogicalAddr::from_raw(ceiling).expect("fits"));
    assert!(h.table.space().flushed() > w, "the winner was flushed");
    assert_ne!(h.table.space().resolve(w), AddrClass::Cold, "…but the pin keeps it RAM-resident");
    assert_eq!(h.table.space().resolve(a), AddrClass::Cold);
    let _ = h.table.begin_ckpt_walk(1);
    let mut refs: Vec<LogicalAddr> = Vec::new();
    let mut images: Vec<Vec<u8>> = Vec::new();
    let mut cursor = 0u64;
    loop {
        cursor = h.table.ckpt_walk_slice(
            cursor,
            48,
            |_, addr| refs.push(addr),
            |parts| images.push(parts.key.to_vec()),
        );
        if cursor == 0 {
            break;
        }
    }
    h.table.end_ckpt_walk();
    assert!(refs.contains(&a), "the twin is referenced: {refs:?}");
    assert!(
        images.iter().any(|k| k == b"k") && !refs.contains(&w),
        "the ticketed winner is imaged even below the flushed watermark (D5) — refs {refs:?}, \
         images {images:?}"
    );
}

/// ADR-0177 D2's shadow crossing reads `shadow_read_owed`: whether the
/// reconciler would hand one more read now. The O(1) predicate is false at
/// four reads in flight and with every unverified ticket in flight, true
/// below four with one unissued; over a seeded history of reads, failed
/// reads, verifications without a settle, resolutions (each a ticket's
/// drop) and new tickets it equals the walk of the offered tickets, and the
/// test's own in-flight reads stay within the unverified tickets.
#[test]
fn the_owe_bit_equals_the_walk_of_the_offered_tickets() {
    let mut h = Harness::new();
    for i in 0..6u32 {
        h.insert(format!("k:{i}").as_bytes(), b"v");
    }
    h.drain_to_cold();
    for i in 0..2u32 {
        h.shadow_set(format!("k:{i}").as_bytes(), b"w");
    }
    assert_eq!(h.table.shadow_work(16).len(), 2, "both tickets read");
    assert!(!h.table.shadow_read_owed(), "every unverified ticket is in flight");
    for i in 2..6u32 {
        h.shadow_set(format!("k:{i}").as_bytes(), b"w");
    }
    assert!(h.table.shadow_read_owed(), "below four in flight, four unissued");
    assert_eq!(h.table.shadow_work(16).len(), 2, "up to the in-flight bound");
    assert!(!h.table.shadow_read_owed(), "four in flight, two unissued");
    assert!(!h.table.shadow_read_owed_by_walk(), "the walk agrees at four in flight");

    let mut h = Harness::new();
    let keys: Vec<Vec<u8>> = (0..24u32).map(|i| format!("h:{i}").into_bytes()).collect();
    for key in &keys {
        h.insert(key, b"v");
    }
    h.drain_to_cold();
    let mut open = 0usize;
    let mut in_flight: Vec<(u64, LogicalAddr)> = Vec::new();
    let mut state = 0x5EED_0B1Eu64;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let (mut issued, mut failed, mut resolved, mut verified) = (0, 0, 0, 0);
    for step in 0..2_000u32 {
        match next() % 6 {
            0 if open < keys.len() => {
                h.shadow_set(&keys[open], b"w");
                open += 1;
            }
            1 => {
                let reads = h.table.shadow_work((next() % 6) as usize);
                issued += reads.len();
                in_flight.extend(reads.iter().map(|r| (r.ticket.hash, r.ticket.cold)));
            }
            2 if !in_flight.is_empty() => {
                let (_, cold) = in_flight.swap_remove((next() as usize) % in_flight.len());
                h.table.shadow_read_failed(cold);
                failed += 1;
            }
            3 | 4 if !in_flight.is_empty() => {
                let (hash, cold) = in_flight.swap_remove((next() as usize) % in_flight.len());
                let image = h.tier[&cold.to_raw()].clone();
                if next() % 2 == 0 {
                    h.table.resolve_shadow(hash, cold, &image);
                    resolved += 1;
                } else {
                    h.table.verify_shadow(hash, cold, &image);
                    verified += 1;
                }
            }
            _ => {}
        }
        assert!(
            in_flight.len() <= h.table.shadow_unverified(),
            "step {step}: in flight ≤ unverified"
        );
        assert_eq!(
            h.table.shadow_read_owed(),
            h.table.shadow_read_owed_by_walk(),
            "step {step}: the owe bit against the walk"
        );
    }
    assert!(
        issued > 0 && failed > 0 && resolved > 0 && verified > 0 && open == keys.len(),
        "VACUOUS: issued {issued}, failed {failed}, resolved {resolved}, verified {verified}, \
         tickets {open}"
    );
}
