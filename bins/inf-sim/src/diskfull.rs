//! `m4-diskfull` (M4-S21, ADR-0063): the disk-budget admission scenario —
//! fail writes, never corrupt, never silently drop, and recover
//! automatically when space frees.
//!
//! A seeded churn (fresh inserts interleaved with overwrites — ADR-0062
//! D9: survivors stay interleaved or the compaction leg is vacuous) runs
//! against a tiered table with a small `DISK-BUDGET` over the simulated
//! disk, sequencing the MAINTAIN steps itself: demote legs → flush → release →
//! **admission refresh** → compaction under the composed pressure signal →
//! retirement → unlink. It does not run the server's round, and it retires
//! with no MANIFEST published. A file that compaction emptied gives its bytes
//! back at a landing alone, so the legs of a seed differ in when one lands: at
//! each round; at each `n`th, `n` from the seed, so that files wait; and where
//! the table says that a landing is owed (ADR-0236 A2.1), with no pace between
//! two, over small files and over one open file that takes them all. Three
//! phases per leg:
//!
//! 1. **Fill** — churn until the first typed `DISKFULL` refusal. Oracle:
//!    the composed pressure input is active at that moment (ADR-0063 D3).
//! 2. **At-cap churn** — writes keep arriving: refused ones must mutate
//!    **nothing** (tail, live bytes, user-byte accounting — snapshot
//!    compared per refusal); deletes still apply; compaction relocates
//!    into the D3 reserve and retirement returns space, so admission
//!    oscillates and some writes land.
//! 3. **Relief** — a seeded mass delete, then MAINTAIN rounds only:
//!    the write that was refused last, and never asks again, must fit within
//!    a bounded number of rounds (recovery is automatic — no operator step is
//!    even representable here).
//!
//! Standing oracles: at every round's observation point the tier files on the
//! simulated disk, by their own sizes, hold at most the budget, or the admission
//! limit and one file's live bytes where that is more (ADR-0063 D3);
//! a landing that is owed gives a file back, or leaves compaction one to take;
//! and the final audit reads **every** surviving key back
//! byte-exact — RAM-resident from the table, cold from the simulated
//! device's actual CRC-checked bytes. Every event folds into
//! `trace_hash`; `--verify-determinism` requires two-run identity (L7).
//! (Power-cut interplay stays with `m4-recovery` — this scenario owns
//! admission behavior; the device-ENOSPC latch legs live in the
//! crash-matrix rows, where the fault points are.)

use crate::driver::{Clause, Violations};
use std::collections::BTreeMap;
use std::path::PathBuf;

use inf_foundation::hash64;
use inf_foundation::rng::{Entropy, SplitMix64};
use inf_log::flush::unlink_tier_file;
use inf_log::fs::sim::SimDisk;
use inf_log::{
    TIER_FRAME_BYTES, TierFlush, TierFlushConfig, TierIoMode, tier_extract, tier_frame_offset,
    tier_frame_span,
};
use inf_store::{
    AddressSpaceConfig, CompactionConfig, CompactionWork, DemotionConfig, DiskFullCause, KeyHasher,
    Keyspace, LogicalAddr, NsId, OpError, StoreConfig, TierFileBytes, TieredLookup, TieredTable,
};

const NS: NsId = NsId(63);
const PAGE: u64 = 4 << 10;
const MEM_BUDGET: u64 = 256 << 10;
const MUTABLE_PERMILLE: u32 = 250;
const FILE_CAPACITY: u64 = 16 * PAGE;
/// Rounds a landing of the withheld leg is away from the last: at the one page
/// copied a round, enough that compaction which asks the budget nothing passes
/// the bound on every seed.
const WITHHELD: std::ops::Range<u64> = 200..300;
/// Fresh-key weight in the churn (1-in-4; the rest overwrite — D9).
const FRESH_ONE_IN: u64 = 4;
const AT_CAP_OPS: u64 = 1_500;
const RELIEF_ROUND_LIMIT: u64 = 512;
const FILL_OP_LIMIT: u64 = 100_000;

/// Scenario knobs (the DSL v0 shape).
#[derive(Debug)]
pub struct DiskfullScenario {
    pub seed: u64,
}

impl DiskfullScenario {
    #[must_use]
    pub fn m4_diskfull(seed: u64) -> DiskfullScenario {
        DiskfullScenario { seed }
    }
}

/// What the legs of a seed differ in.
#[derive(Copy, Clone, Debug)]
struct Leg {
    mem_budget: u64,
    disk_budget: u64,
    /// A file is sealed at this, or at one lap of the ring that `mem_budget`
    /// gives, whichever is less.
    file_capacity: u64,
    lands: Lands,
}

/// When a leg lands a checkpoint.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Lands {
    /// At each so many compaction rounds.
    Every(u64),
    /// Where the table is owed one.
    WhereOwed,
}

impl Leg {
    /// The most the tier files may hold, with the bytes that none holds yet
    /// (ADR-0266 D3): the budget and the larger of the rewrite room and one file's
    /// live bytes, `one_file`.
    fn disk_bound(self, one_file: u64) -> u64 {
        let room =
            (self.mem_budget / 1_000 * u64::from(MUTABLE_PERMILLE)).min(self.disk_budget / 8);
        let above = room.max(one_file);
        // The frames of what is still to be filed, with one file's header, footer
        // and last frame cut short.
        self.disk_budget + above + (above + self.mem_budget) / 1_000 + 3 * PAGE
    }
}

/// (value bytes, encoded record len) — one modeled record.
type ModelEntry = (Vec<u8>, usize);

#[derive(Debug, Default)]
pub struct DiskfullReport {
    pub violations: Violations,
    pub refusals: u64,
    pub reopens: u64,
    pub relocated_bytes: u64,
    pub retired_files: u64,
    pub peak_disk_used: u64,
    /// Rounds that found bytes of emptied files waiting for a landing.
    pub waiting_rounds: u64,
    /// Landings made where the table was owed one, and those of them for reach
    /// alone.
    pub owed_landings: u64,
    pub reach_landings: u64,
    pub keys_verified: u64,
    pub trace_hash: u64,
    pub state_hash: u64,
    state: crate::state::StateHash,
}

impl DiskfullReport {
    #[must_use]
    pub fn ok(&self) -> bool {
        self.violations.is_empty()
    }
}

struct World {
    ks: Keyspace,
    flush: TierFlush<SimDisk>,
    disk: SimDisk,
    /// key → (value bytes, encoded record len) — the content model.
    model: BTreeMap<Vec<u8>, ModelEntry>,
    rng: SplitMix64,
    ckpt_id: u64,
    leg: Leg,
    /// Compaction rounds since the last landing.
    since_landing: u64,
    /// The files compaction took that still stand, each with what was live in it.
    taken: BTreeMap<u32, u64>,
    /// A landing was owed for reach alone: compaction finds a file next.
    reach_owed: bool,
    report: DiskfullReport,
}

/// A tier file, by its name on the simulated disk.
fn is_tier_file(path: &std::path::Path) -> bool {
    path.extension().is_some_and(|kind| kind == "itier")
}

impl World {
    fn new(seed: u64, leg: Leg, report: DiskfullReport) -> World {
        let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
        let mut ks = Keyspace::new(
            StoreConfig { hasher: KeyHasher::from_seed(seed), ..Default::default() },
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let demote = DemotionConfig {
            mem_budget_bytes: leg.mem_budget,
            mutable_permille: MUTABLE_PERMILLE,
            slice_bytes: PAGE,
        };
        ks.materialize_tiered(
            NS,
            AddressSpaceConfig {
                reserve_bytes: demote.ring_reserve_bytes().expect("valid budget"),
                page_bytes: PAGE as usize,
                life_origin: LogicalAddr::ZERO,
            },
            demote,
            1024,
            &census,
        )
        .expect("materialize");
        let table = ks.tiered_store_mut(NS).expect("materialized");
        table.set_compaction_config(CompactionConfig { dead_ratio_pct: 50, slice_bytes: PAGE });
        table.set_disk_budget(leg.disk_budget);
        let disk = SimDisk::new();
        let flush = TierFlush::new(
            disk.clone(),
            TierFlushConfig {
                shard_dir: PathBuf::from("node/shard-0"),
                cell: 0,
                ns: NS,
                mode: TierIoMode::Buffered,
                file_capacity: leg.file_capacity,
                slice_bytes: PAGE,
                record_len_max: 16 << 20,
            },
            0,
            &census,
        );
        World {
            ks,
            flush,
            disk,
            model: BTreeMap::new(),
            rng: SplitMix64::new(seed ^ 0xD15C_F011),
            ckpt_id: 0,
            leg,
            since_landing: 0,
            taken: BTreeMap::new(),
            reach_owed: false,
            report,
        }
    }

    fn table(&mut self) -> &mut TieredTable {
        self.ks.tiered_store_mut(NS).expect("materialized")
    }

    fn fold(&mut self, tag: u64, value: u64) {
        self.report.trace_hash = hash64(&value.to_le_bytes(), self.report.trace_hash ^ tag);
        self.report.state.number(b"event", tag);
        self.report.state.number(b"value", value);
    }

    #[track_caller]
    fn violation(&mut self, clause: Clause, text: String) {
        if self.report.violations.len() < 16 {
            self.report.violations.push(clause, text);
        }
    }

    fn value_for(key_id: u64, generation: u64) -> Vec<u8> {
        let len = 1024 + ((key_id.wrapping_mul(31) ^ generation) % 512) as usize;
        (0..len).map(|i| (i as u64 ^ key_id.wrapping_mul(7) ^ generation) as u8).collect()
    }

    /// One MAINTAIN round in the ADR-0063 D2 shape: demote legs run to
    /// their due-target, then the admission refresh where both usage
    /// halves are fresh, then the cap oracle.
    fn maintain_round(&mut self) -> u64 {
        let mut total = 0u64;
        for _ in 0..64 {
            let table = self.ks.tiered_store_mut(NS).expect("materialized");
            let sealed = table.seal_slice();
            let outcome = {
                let flush = &mut self.flush;
                table.flush_slice(flush).expect("sim flush slice")
            };
            let released = table.release_if_due(self.flush.disk_bytes());
            let step = sealed + released + outcome.appended_bytes + u64::from(outcome.gaps_crossed);
            total += step;
            if step == 0 || !table.demote_due() {
                break;
            }
        }
        let tier_bytes = self.flush.disk_bytes();
        let table = self.ks.tiered_store_mut(NS).expect("materialized");
        table.refresh_disk_admission(TierFileBytes::standing(tier_bytes));
        self.report.waiting_rounds += u64::from(table.disk_waiting_bytes() > 0);
        self.cap_oracle("a round");
        total
    }

    /// The disk's own count of the tier files, with what no file holds yet, against
    /// the bound: behind each round, copy and landing.
    fn cap_oracle(&mut self, behind: &str) {
        let table = self.ks.tiered_store(NS).expect("materialized");
        let files = table.live_set().files();
        let unfiled = table.space().tail().to_raw() - table.live_set().filed_end();
        self.taken.retain(|id, _| files.iter().any(|file| file.id == *id));
        let bound = self.leg.disk_bound(self.taken.values().max().copied().unwrap_or(0));
        let used = self.disk.bytes_where(is_tier_file);
        self.report.peak_disk_used = self.report.peak_disk_used.max(used);
        if used + unfiled > bound {
            let text = format!(
                "CAP-ORACLE: {used} bytes of tier files and {unfiled} to file > {bound} \
                 behind {behind}"
            );
            self.violation(Clause::here(), text);
        }
    }

    /// One compaction slice under the composed pressure input, then a landing
    /// where the leg makes one at this round.
    fn compact_and_retire(&mut self) {
        let pressure = {
            let tier_bytes = self.flush.disk_bytes();
            self.table().compaction_pressure(tier_bytes)
        };
        let reach_landed = core::mem::take(&mut self.reach_owed);
        let nothing_left = self.table().compact_idle_pressure();
        let mut spent = 0u64;
        while spent < PAGE {
            let work = {
                let flush = &self.flush;
                self.ks.tiered_store_mut(NS).expect("materialized").compaction_work(
                    flush,
                    pressure,
                    PAGE - spent,
                )
            };
            let CompactionWork::Read { file_id, addr, len } = work else { break };
            let Some(bytes) = self.read_span(file_id, addr.to_raw(), len as usize) else { break };
            let files = self.table().live_set().files();
            let live = files.iter().find(|file| file.id == file_id).expect("the picker's own");
            let live = live.data_len - live.dead_bytes;
            self.taken.entry(file_id).or_insert(live);
            let applied = self.table().compaction_apply(file_id, addr, &bytes);
            self.cap_oracle("a copy");
            spent += applied.consumed.max(applied.need).max(1);
            self.report.relocated_bytes += applied.relocated_bytes;
            if applied.stalled {
                break;
            }
        }
        if reach_landed && self.table().compact_idle_pressure() > nothing_left {
            let text = "FOR NOTHING: a landing for reach left compaction nothing to take";
            self.violation(Clause::here(), text.into());
        }
        self.since_landing += 1;
        match self.leg.lands {
            Lands::Every(rounds) if self.since_landing >= rounds => {
                self.since_landing = 0;
                self.land();
            }
            Lands::Every(_) => {}
            Lands::WhereOwed => {
                let Some(owed) = self.table().landing_owed() else { return };
                self.report.owed_landings += 1;
                self.report.reach_landings += u64::from(owed.reach_alone());
                self.reach_owed = owed.reach_alone();
                if self.land() == 0 && !owed.reach_alone() {
                    let text = "FOR NOTHING: a landing that was owed gave no file back";
                    self.violation(Clause::here(), text.into());
                }
            }
        }
    }

    /// The retirement pipeline: walk stamp → commit's seal → retire scan →
    /// manifest exclusion → commit + detach + unlink. Returns the files that
    /// left the disk.
    fn land(&mut self) -> usize {
        self.ckpt_id += 1;
        let ckpt = self.ckpt_id;
        let table = self.ks.tiered_store_mut(NS).expect("materialized");
        table.begin_ckpt_walk(ckpt);
        table.end_ckpt_walk();
        table.flush_commit_seal(&mut self.flush).expect("the commit's seal");
        {
            let flush = &self.flush;
            table.retire_scan(ckpt, flush);
            let _section = table.tier_manifest(NS.0, flush);
        }
        let ids = table.commit_retirement();
        for &id in &ids {
            let meta = self.flush.detach_sealed(id).expect("retired files are sealed");
            unlink_tier_file(&self.disk, &meta).expect("sim unlink");
            self.report.retired_files += 1;
        }
        self.cap_oracle("a landing");
        ids.len()
    }

    /// One churn op. `Ok(true)` = landed, `Ok(false)` = typed `DISKFULL`
    /// (purity-checked), `Err` = the memory window needs a round.
    fn churn_op(&mut self, next_fresh: &mut u64) -> Result<bool, ()> {
        let fresh = *next_fresh < 8 || self.rng.next_below(FRESH_ONE_IN) == 0;
        let key_id = if fresh { *next_fresh } else { self.rng.next_below(*next_fresh) };
        let generation = self.rng.next_below(1 << 20) + 1;
        let placed = self.write(key_id, generation)?;
        *next_fresh += u64::from(placed && fresh);
        Ok(placed)
    }

    /// A `SET` of the key, with the value of that generation: whether the disk
    /// budget let it in, or `Err` where the RAM window has no room yet.
    fn write(&mut self, key_id: u64, generation: u64) -> Result<bool, ()> {
        let key = format!("k:{key_id:06}").into_bytes();
        let value = Self::value_for(key_id, generation);
        let hash = self.table().hash_key(&key);
        let found = match self.find(&key, hash) {
            TieredLookup::Ram(addr) => {
                let parts = self.table().record(addr);
                Some((addr, parts.encoded_len, parts.version))
            }
            TieredLookup::Cold(addr) => {
                let len = self.model.get(&key).expect("cold key is modeled").1;
                let _ = self.table().take_displacement_origins(hash, addr);
                Some((addr, len, 0))
            }
            TieredLookup::Miss => None,
        };
        // The refusal-purity snapshot (ADR-0063 D1: refusal mutates
        // nothing).
        let (tail0, live0, user0) = {
            let table = self.table();
            (table.space().tail().to_raw(), table.live_bytes(), table.write_accounting().user_bytes)
        };
        let result = match found {
            Some((addr, len, version)) => {
                self.table().update(&key, &value, hash, addr, len, version)
            }
            None => self.table().insert(&key, &value, hash),
        };
        match result {
            Ok(placed) => {
                let encoded = self.table().record(placed).encoded_len;
                self.model.insert(key, (value, encoded));
                self.fold(0x0B, placed.to_raw());
                Ok(true)
            }
            Err(OpError::DiskFull(cause)) => {
                let table = self.table();
                if table.space().tail().to_raw() != tail0
                    || table.live_bytes() != live0
                    || table.write_accounting().user_bytes != user0
                {
                    self.violation(
                        Clause::here(),
                        "refusal purity: a DISKFULL refusal mutated state".into(),
                    );
                }
                self.report.refusals += 1;
                self.fold(0xDF, matches!(cause, DiskFullCause::Device) as u64);
                Ok(false)
            }
            Err(OpError::OutOfMemory) => Err(()),
            Err(e) => {
                self.violation(Clause::here(), format!("unexpected refusal {e:?}"));
                Ok(false)
            }
        }
    }

    /// [`write`](Self::write), after the rounds that its place in RAM takes.
    fn write_once_ram_has_room(&mut self, key_id: u64, generation: u64) -> bool {
        loop {
            if let Ok(placed) = self.write(key_id, generation) {
                return placed;
            }
            if self.maintain_round() == 0 {
                self.violation(Clause::here(), "the memory window never drained".into());
                return false;
            }
        }
    }

    /// Where the key lives. The index knows a cold record by bits of its hash, which
    /// another key may share: the key is read from the device and another's refuted,
    /// as the server does.
    fn find(&mut self, key: &[u8], hash: u64) -> TieredLookup {
        let mut refuted = Vec::new();
        // Bound: the candidates of one hash, each refuted once.
        loop {
            let found = self.table().lookup(key, hash, &refuted);
            if let TieredLookup::Cold(addr) = found
                && self.holds_another_key(addr.to_raw(), key)
            {
                refuted.push(addr);
                continue;
            }
            return found;
        }
    }

    /// Whether the record at `addr` of a sealed file is another key's. One in the
    /// open file is taken by its hash.
    fn holds_another_key(&self, addr: u64, key: &[u8]) -> bool {
        let mut spans = self.flush.sealed().iter().map(|m| (m.base.to_raw(), m.data_len));
        let Some((base, len)) = spans.find(|&(base, len)| (base..base + len).contains(&addr))
        else {
            return false;
        };
        let window = (base + len - addr).min(TieredTable::KEY_PREFIX_LEN as u64);
        let head = self.read_cold_by_containment(addr, window as usize).expect("a sealed file");
        TieredTable::key_from_prefix(&head).expect("the window holds the key") != key
    }

    fn delete_key(&mut self, key: Vec<u8>) {
        let Some((_, len)) = self.model.remove(&key) else { return };
        let hash = self.table().hash_key(&key);
        let addr = match self.find(&key, hash) {
            TieredLookup::Ram(addr) | TieredLookup::Cold(addr) => addr,
            TieredLookup::Miss => {
                self.violation(Clause::here(), "model key missing from the table".into());
                return;
            }
        };
        let _ = self.table().take_displacement_origins(hash, addr);
        self.table().delete(hash, addr, len);
        self.fold(0xDE, addr.to_raw());
    }

    /// Reads `len` bytes at `addr` out of the simulated device's actual
    /// bytes (CRC-verified) — the compaction feed and the final audit's
    /// cold path.
    fn read_span(&self, file_id: u32, addr: u64, len: usize) -> Option<Vec<u8>> {
        let meta = self.flush.sealed().iter().find(|m| m.id == file_id)?;
        let image = self.disk.contents(&meta.path)?;
        let (first, count, skip) = tier_frame_span(addr - meta.base.to_raw(), len);
        let from = tier_frame_offset(first) as usize;
        let to = from + count as usize * TIER_FRAME_BYTES;
        let mut out = Vec::new();
        tier_extract(image.get(from..to)?, skip, len, &mut out).ok()?;
        Some(out)
    }

    fn read_cold_by_containment(&self, addr: u64, len: usize) -> Option<Vec<u8>> {
        let meta = self.flush.sealed().iter().find(|m| {
            addr >= m.base.to_raw() && addr + len as u64 <= m.base.to_raw() + m.data_len
        })?;
        self.read_span(meta.id, addr, len)
    }

    /// The final audit: every surviving key reads back byte-exact.
    fn verify_content(&mut self) {
        {
            let flush = &mut self.flush;
            let table = self.ks.tiered_store_mut(NS).expect("materialized");
            table.flush_drain(flush).expect("final drain");
        }
        let model: Vec<(Vec<u8>, ModelEntry)> =
            self.model.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        for (key, (value, len)) in model {
            let hash = self.table().hash_key(&key);
            let ok = match self.find(&key, hash) {
                TieredLookup::Ram(addr) => {
                    let parts = self.table().record(addr);
                    parts.key == &key[..] && parts.value == &value[..]
                }
                TieredLookup::Cold(addr) => {
                    match self.read_cold_by_containment(addr.to_raw(), len) {
                        Some(bytes) => {
                            let parts = TieredTable::decode_record(&bytes);
                            parts.key == &key[..] && parts.value == &value[..]
                        }
                        None => false,
                    }
                }
                TieredLookup::Miss => false,
            };
            if ok {
                self.report.keys_verified += 1;
                self.fold(0xC0, hash);
            } else {
                self.violation(
                    Clause::here(),
                    format!(
                        "content oracle: key {:?} lost or corrupt",
                        String::from_utf8_lossy(&key)
                    ),
                );
            }
        }
    }
}

/// Runs the legs of the scenario to one report (deterministic per seed — L7).
#[must_use]
pub fn run_diskfull_scenario(scenario: &DiskfullScenario) -> DiskfullReport {
    let span = WITHHELD.end - WITHHELD.start;
    let withheld = WITHHELD.start + SplitMix64::new(scenario.seed ^ 0x1A4D).next_below(span);
    let mut report = DiskfullReport::default();
    // At 1 MiB the reserve is smaller than a file's live bytes may be, so that
    // one is taken past the budget.
    let small = |disk_budget, lands| Leg {
        mem_budget: MEM_BUDGET,
        disk_budget,
        file_capacity: FILE_CAPACITY,
        lands,
    };
    // The ring and a file of it are above the budget.
    let one_open_file = Leg {
        mem_budget: 2 << 20,
        disk_budget: 1 << 20,
        file_capacity: 2 << 20,
        lands: Lands::WhereOwed,
    };
    let legs = [
        small(2 << 20, Lands::Every(1)),
        small(1 << 20, Lands::Every(withheld)),
        small(1 << 20, Lands::WhereOwed),
        one_open_file,
    ];
    for leg in legs {
        report = run_leg(scenario.seed, leg, report);
    }
    // The budget below the region, and one that holds it.
    for (mem_budget, disk_budget) in [(2 << 20, 256 << 10), (1 << 20, 2 << 20)] {
        let leg = Leg { mem_budget, disk_budget, ..one_open_file };
        report = run_region_leg(scenario.seed, leg, report);
    }
    report
}

/// A table filled by new keys until one is refused, then every key of its mutable
/// region deleted: what they held is let in again by the cell's own rounds, the
/// first write among them, and no older key has to die for it (ADR-0266 D6).
fn run_region_leg(seed: u64, leg: Leg, report: DiskfullReport) -> DiskfullReport {
    let mut w = World::new(seed ^ 0x2E60, leg, report);
    let mut key = 0;
    while w.write_once_ram_has_room(key, seed & 0xFFFF) {
        key += 1;
        let _ = w.maintain_round();
    }
    for _ in 0..64 {
        w.compact_and_retire();
        let _ = w.maintain_round();
    }
    let edge = w.table().space().ro_boundary();
    let held: Vec<Vec<u8>> = w.model.keys().cloned().collect();
    let mut owed = 0;
    for key in held {
        let hash = w.table().hash_key(&key);
        if matches!(w.find(&key, hash), TieredLookup::Ram(at) if at >= edge) {
            owed += w.model[&key].1 as u64;
            w.delete_key(key);
        }
    }
    // One file more than before takes its header, footer and last frame, and each
    // write asks for its whole length.
    // A round copies a page, and one file may hold the whole budget.
    let limit = leg.disk_budget / PAGE + RELIEF_ROUND_LIMIT;
    let mut back = 0;
    while back + 6 * PAGE < owed {
        let rounds = (0..limit).find(|_| {
            w.compact_and_retire();
            let _ = w.maintain_round();
            w.write_once_ram_has_room(key, seed & 0xFFFF)
        });
        if rounds.is_none() {
            let text = format!("REGION-ORACLE: {back} of {owed} deleted bytes were let in again");
            w.violation(Clause::here(), text);
            break;
        }
        back += w.model.last_key_value().map_or(0, |(_, (_, len))| *len as u64);
        key += 1;
    }
    if owed < leg.disk_budget / 16 {
        w.violation(Clause::here(), format!("vacuous run: {owed} bytes died in the region"));
    }
    w.verify_content();
    w.fold(0xF3, back);
    w.report
}

fn run_leg(seed: u64, leg: Leg, report: DiskfullReport) -> DiskfullReport {
    let before = (report.refusals, report.waiting_rounds, report.reach_landings);
    let mut w = World::new(seed, leg, report);
    let mut next_fresh = 0u64;

    // Phase 1 — fill to the first refusal.
    let mut ops = 0u64;
    loop {
        match w.churn_op(&mut next_fresh) {
            Ok(true) => {}
            Ok(false) => break,
            Err(()) => {
                if w.maintain_round() == 0 {
                    w.violation(
                        Clause::here(),
                        "fill wedged: the memory window never drained".into(),
                    );
                    break;
                }
            }
        }
        ops += 1;
        // A ring above the budget takes more than it before one round is asked
        // for room; a node's rounds come whatever the ring holds.
        if ops.is_multiple_of(4) {
            let _ = w.maintain_round();
        }
        if ops > FILL_OP_LIMIT {
            w.violation(Clause::here(), "fill never reached the budget".into());
            break;
        }
    }
    let tier_bytes = w.flush.disk_bytes();
    if !w.table().compaction_pressure(tier_bytes) {
        w.violation(
            Clause::here(),
            "composed pressure inactive at the first refusal (ADR-0063 D3)".into(),
        );
    }

    // Phase 2 — churn at the cap: refusals stay pure, deletes apply,
    // compaction + retirement oscillate admission.
    let mut was_closed = w.table().disk_full().is_some();
    for i in 0..AT_CAP_OPS {
        match w.churn_op(&mut next_fresh) {
            Ok(_) => {}
            Err(()) => {
                let _ = w.maintain_round();
            }
        }
        if i.is_multiple_of(8) {
            let keys: Vec<Vec<u8>> = w.model.keys().cloned().collect();
            if !keys.is_empty() {
                let pick = w.rng.next_below(keys.len() as u64) as usize;
                w.delete_key(keys[pick].clone());
            }
        }
        if i.is_multiple_of(4) {
            w.compact_and_retire();
            let _ = w.maintain_round();
        }
        let closed = w.table().disk_full().is_some();
        if was_closed && !closed {
            w.report.reopens += 1;
            w.fold(0x40, i);
        }
        was_closed = closed;
    }

    // Phase 3 — relief: a seeded mass delete, then MAINTAIN only;
    // admission must reopen with no operator step.
    let keys: Vec<Vec<u8>> = w.model.keys().cloned().collect();
    for key in keys {
        if w.rng.next_below(2) == 0 {
            w.delete_key(key);
        }
    }
    // The last write that comes is a new key at the longest length. Where it is
    // refused nobody asks again: MAINTAIN alone makes its room, and a table that
    // is open for less than its bytes has made none.
    let longest = next_fresh.wrapping_mul(31) ^ 511;
    let mut placed = w.write_once_ram_has_room(next_fresh, longest);
    if !placed {
        for _ in 0..RELIEF_ROUND_LIMIT {
            w.compact_and_retire();
            let _ = w.maintain_round();
        }
        placed = w.write_once_ram_has_room(next_fresh, longest);
    }
    if placed {
        w.report.reopens += 1;
    } else {
        w.violation(
            Clause::here(),
            format!(
                "RELIEF-ORACLE: the refused write has no room after {RELIEF_ROUND_LIMIT} rounds"
            ),
        );
    }

    // Final audit.
    w.verify_content();
    let refusals = w.report.refusals;
    if refusals == before.0 {
        w.violation(Clause::here(), "vacuous run: the budget never refused".into());
    }
    if leg.lands != Lands::Every(1) && w.report.waiting_rounds == before.1 {
        w.violation(Clause::here(), "vacuous run: no emptied file waited for a landing".into());
    }
    let one_open_file = leg.file_capacity > leg.disk_budget;
    if one_open_file && w.report.reach_landings == before.2 {
        w.violation(Clause::here(), "vacuous run: no landing was owed for the open file".into());
    }
    w.fold(0xF1, refusals);
    let keys = w.report.keys_verified;
    w.fold(0xF2, keys);
    w.report.state.keyspace(&w.ks, inf_foundation::time::Nanos(0));
    w.report.state.disk(&w.disk);
    w.report.state_hash = w.report.state.value();
    w.report
}
