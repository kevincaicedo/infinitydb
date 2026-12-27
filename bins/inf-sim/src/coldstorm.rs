//! `m4-cold` (M4-S08): the hardened cold-read DST — randomized region
//! placement, cold reads racing copy-to-tail and relocation, chunked
//! staging for oversized records, cancellation mid-flight, and the
//! compaction-under-flood unlink discipline (§3.3 pins) — all through
//! the **real** custody machinery (`ColdReads` + `IoGate` + executor
//! suspension) over the simulated disk.
//!
//! Per round: new GET futures spawn (some targeting cold records, some
//! RAM, some absent keys; a seeded fraction abandons its read mid-flight
//! — the client-disconnect leg the M0 custody rule exists for), the
//! driver pumps, mutations churn the same keys (relocations, deletes,
//! inserts — **never a cold read on the write/delete path**, asserted
//! per round via the issue counter), a relocation wave empties the
//! oldest file and unlinks it **only after its in-flight pins drain**
//! (deferrals must be observed under flood), and the demotion +
//! per-round flush leg keeps minting new cold files.
//!
//! The oracle is single-key linearizability over a per-key op-sequence
//! history (content + version, never addresses — §3.1): a GET's answer
//! must match some state the key held between the GET's first and last
//! observation points. Custody reconciles to zero at the end. Every
//! event folds into `trace_hash`; `--verify-determinism` requires
//! two-run identity (L7).
//!
//! Every round records the values the harness received, the members
//! orphaned at delivery (their waiter gone), the values the host delivered,
//! and the device reads the drains issued, with the most one drain call
//! issued: the delivery and preparation work the round did. A round is one
//! host turn, so it visits at most a turn's allowance of members
//! (`cold-delivery-work-over`, ADR-0181 R1): the values the harness saw
//! delivered, by its own count, plus the members orphaned.
//!
//! That is the `storm` leg, the default. `--cold-leg` names the others
//! (`legs.rs`): fixed shapes over files of known contents, each with the
//! same per-round counts.

use crate::driver::{Clause, Violations};
use core::cell::RefCell;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::rc::Rc;

use inf_alloc::BufferPool;
use inf_foundation::hash64;
use inf_foundation::rng::{Entropy, SplitMix64};
use inf_log::fs::SegmentFs;
use inf_log::fs::sim::SimDisk;
use inf_log::{
    TIER_FRAME_BYTES, TIER_FRAME_DATA, TierIoMode, TierWriter, tier_extract, tier_frame_offset,
    tier_frame_span,
};
use inf_runtime::limits::COLD_DELIVERIES_PER_TURN;
use inf_runtime::{
    BackendDriver, ColdReads, ColdReceipt, ColdTurn, Completion, CompletionResult, LifetimeId,
    PinKey, RawFd, TierFileId, TokenClass, Wait,
};
use inf_store::{
    AddressSpaceConfig, DemotionConfig, KeyHasher, Keyspace, LogicalAddr, NsId, StoreConfig,
    TieredLookup, TieredTable,
};

use crate::net::{CellNet, Plant, SimDriver, drain_violations};

mod legs;

const NS: NsId = NsId(99);
const PAGE: u64 = 4 << 10;
const BUDGET: u64 = 512 << 10;
/// Pool: 4 buffers × 4 frames — oversized records (~20–40 KiB) stage
/// through 2–3 chunks, and the flood can drain the pool (PoolDry is
/// backpressure, retried next round).
const POOL_BUFFERS: usize = 4;
const POOL_FRAMES: usize = 4;
/// S10 shaping under test: the cap sits BELOW the pool (3 < 4) so the
/// policy limit binds before the sizing limit — the storm proves the cap
/// holds and the overflow FIFO drains, and merging is on (ADR-0055).
const QD_CAP: usize = 3;
/// Virtual time per round (µs) — the injected-clock source for the
/// latency histogram (L7: no ambient clocks).
const ROUND_US: u64 = 1000;
const KEYS: u64 = 512;
const GETS_PER_ROUND: usize = 4;
const MUTATIONS_PER_ROUND: usize = 8;
/// Relocation ("compaction") wave cadence, rounds.
const WAVE_EVERY: u64 = 32;
/// Abandon (client-disconnect) probability, per GET, in permille.
const CANCEL_PERMILLE: u64 = 30;

/// The `m4-cold` legs, the one table `--cold-leg` is parsed against.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ColdLeg {
    /// The randomized storm (the module doc), the default.
    #[default]
    Storm,
    /// 65 members of one read, every wait dropped after issue: all
    /// orphaned at delivery, with no task and no I/O after.
    CancelAll,
    /// More reads than the pool's buffers, consumers polling late: every
    /// buffer leased before a value drops, then no traffic.
    Held,
    /// One more request than a class queue holds, offered in one round:
    /// the last refused and offered again.
    DeepQueue,
    /// A class queue of requests on one file, no two of which can join.
    Stride,
    /// Rounds of 31-member cohorts of adjacent requests.
    Dense,
    /// Reads under the sim disk's read fault, singletons and cohorts.
    Errors,
    /// Reads across the point where the issuer's identities run out,
    /// `--cold-identity-start` placing it inside the run.
    Identity,
    /// A stop's shape: values held, reads in flight, both classes queued,
    /// and an offer of each class after the barrier.
    Stop,
}

impl ColdLeg {
    /// Every leg with its `--cold-leg` name.
    pub const ALL: [(ColdLeg, &'static str); 9] = [
        (ColdLeg::Storm, "storm"),
        (ColdLeg::CancelAll, "cancel-all"),
        (ColdLeg::Held, "held"),
        (ColdLeg::DeepQueue, "deep-queue"),
        (ColdLeg::Stride, "stride"),
        (ColdLeg::Dense, "dense"),
        (ColdLeg::Errors, "errors"),
        (ColdLeg::Identity, "identity"),
        (ColdLeg::Stop, "stop"),
    ];

    /// The leg a `--cold-leg` name names.
    #[must_use]
    pub fn parse(name: &str) -> Option<ColdLeg> {
        ColdLeg::ALL.iter().find(|(_, leg_name)| *leg_name == name).map(|(leg, _)| *leg)
    }

    /// The leg's `--cold-leg` name.
    #[must_use]
    pub fn name(self) -> &'static str {
        ColdLeg::ALL.iter().find(|(leg, _)| *leg == self).map_or("storm", |(_, name)| *name)
    }
}

/// Scenario knobs. `ops` counts every GET + mutation (the AC's 10⁶-op
/// run sets it explicitly; sim-smoke runs a lighter default) and sizes the
/// storm alone: every other leg's shape is fixed.
#[derive(Debug)]
pub struct ColdStormScenario {
    pub seed: u64,
    pub ops: u64,
    pub leg: ColdLeg,
    /// The `identity` leg's issuer position, a pair index below
    /// [`COLD_IDENTITY_PAIRS_MAX`](inf_runtime::limits::COLD_IDENTITY_PAIRS_MAX);
    /// no other leg takes one.
    pub identity_start: Option<u64>,
}

impl ColdStormScenario {
    #[must_use]
    pub fn m4_cold(seed: u64) -> ColdStormScenario {
        ColdStormScenario { seed, ops: 20_000, leg: ColdLeg::Storm, identity_start: None }
    }
}

/// One round's delivery and preparation work, read by the harness: the
/// values it received (its own count, each one polled to `Ready`), the
/// members the host orphaned at delivery (the round's `unclaimed`), the
/// values the host delivered (the sum of its delivery calls' progress), and
/// the device reads the round's drains issued, with the most one call
/// issued.
///
/// `woken` is the legs' count of their waits woken by a delivery, which the
/// harness reads on its own waker: a leg's consumer may poll rounds after
/// its value was delivered, so its `received` is no delivery count. The
/// storm polls every woken task within its round, so its `received` is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RoundCounts {
    pub received: u32,
    pub woken: u32,
    pub orphaned: u32,
    pub delivered: u32,
    pub issued: u32,
    pub issued_drain_max: u32,
}

impl RoundCounts {
    /// The counts as one word, for a run's hash.
    fn fold(self) -> u64 {
        let words = [
            self.received,
            self.woken,
            self.orphaned,
            self.delivered,
            self.issued,
            self.issued_drain_max,
        ];
        words.iter().fold(0u64, |acc, &word| acc.rotate_left(13) ^ u64::from(word))
    }
}

/// A round is one host turn (ADR-0181 R1), which visits at most
/// `COLD_DELIVERIES_PER_TURN` members, live, cancelled or orphaned. A
/// round's visits are the values the harness saw delivered (`seen`, its own
/// count) plus the members the round's delivery calls orphaned; a round
/// above the allowance is `cold-delivery-work-over`, as is a host whose own
/// turn maximum is. Returns the most one round visited.
fn judge_delivery_work(
    report: &mut ColdStormReport,
    cold: &ColdReads,
    seen: impl Fn(&RoundCounts) -> u32,
) -> u32 {
    let mut most = 0;
    let mut over: Vec<(usize, u32)> = Vec::new();
    for (index, counts) in report.rounds.iter().enumerate() {
        let visited = seen(counts) + counts.orphaned;
        most = most.max(visited);
        if visited > COLD_DELIVERIES_PER_TURN && over.len() < 4 {
            over.push((index + 1, visited));
        }
    }
    for (round, visited) in over {
        report.violations.push(Clause::here(), format!(
            "cold-delivery-work-over: round {round} visited {visited} members; a turn visits at \
             most {COLD_DELIVERIES_PER_TURN}"
        ));
    }
    let turn_max = cold.counters().delivery_work_turn_max;
    if turn_max > COLD_DELIVERIES_PER_TURN {
        report.violations.push(
            Clause::here(),
            format!("cold-delivery-work-over: the host spent {turn_max} visits in one turn"),
        );
    }
    let (members, windows) = cold.delivery_pending();
    if (members, windows) != (0, 0) {
        report.violations.push(Clause::here(), format!(
            "cold-delivery-pending: {members} member(s) of {windows} window(s) undelivered at rest"
        ));
    }
    most
}

#[derive(Debug, Default)]
pub struct ColdStormReport {
    /// The leg the run drove.
    pub leg: ColdLeg,
    pub violations: Violations,
    /// Every round's delivery and preparation work, in order.
    pub rounds: Vec<RoundCounts>,
    /// Values received carrying a device error (the `errors` leg's).
    pub errored_values: u64,
    pub gets: u64,
    pub cold_served: u64,
    pub chunked_reads: u64,
    pub restarts: u64,
    pub cancelled: u64,
    /// Cancelled while still queued (the drain skipped the intent).
    pub cancelled_early: u64,
    /// Cancelled after delivery (the parked `ColdDone` dropped).
    pub cancelled_late: u64,
    /// Waiters that rode a merged device read (coalescing observed).
    pub merged_waiters: u64,
    pub queue_high_water: u32,
    pub unlink_deferrals: u64,
    pub unlinks: u64,
    pub trace_hash: u64,
    pub state_hash: u64,
    state: crate::state::StateHash,
}

impl ColdStormReport {
    #[must_use]
    pub fn ok(&self) -> bool {
        self.violations.is_empty()
    }

    /// The largest of one count over the run's rounds.
    #[must_use]
    pub fn round_max(&self, count: impl Fn(&RoundCounts) -> u32) -> u32 {
        self.rounds.iter().map(count).max().unwrap_or(0)
    }
}

/// One key's model: monotone per-key op sequence → observable state.
/// `None` = absent (deleted). History is full-fidelity — the oracle
/// checks answers against every state the key held in the GET's window.
#[derive(Default)]
struct KeyHistory {
    seq: u64,
    states: Vec<(u64, Option<(u32, u64)>)>, // (seq, Some((version, value_hash))) | None
}

impl KeyHistory {
    fn push(&mut self, state: Option<(u32, u64)>) {
        self.seq += 1;
        self.states.push((self.seq, state));
    }

    /// Is `answer` a state this key held in `[from_seq, to_seq]`?
    fn accepts(&self, from_seq: u64, to_seq: u64, answer: Option<(u32, u64)>) -> bool {
        // The state at `from_seq` is the last entry ≤ from_seq; every
        // entry inside the window is also legal (the read may linearize
        // anywhere within it).
        let mut current: Option<(u32, u64)> = None;
        let mut legal = false;
        for &(seq, state) in &self.states {
            if seq > to_seq {
                break;
            }
            current = state;
            if seq >= from_seq && state == answer {
                legal = true;
            }
        }
        legal || current == answer || (self.states.is_empty() && answer.is_none())
    }
}

/// One sealed tier file (a per-round flush unit) and its live set.
struct FleetFile {
    file: PinKey,
    base: u64,
    len: u64,
    frames: u64,
    fd: RawFd,
    /// The open handle behind `fd` — held until the unlink, as the
    /// plane's file table holds a sealed file (the sim disk closes an fd
    /// whose handle drops and answers `EBADF`; batch 20, F-L01-02).
    handle: Option<TierWriter<SimDisk>>,
    path: PathBuf,
    /// Keys whose current record lives in this file (repoints remove).
    live: Vec<Vec<u8>>,
    unlinked: bool,
}

struct World {
    ks: Keyspace,
    cold: ColdReads,
    driver: SimDriver,
    disk: SimDisk,
    shard_dir: PathBuf,
    files: Vec<FleetFile>,
    next_file_id: u32,
    /// Allocation log in address order (addr, len, key) — flush source +
    /// per-file live-set input.
    log: Vec<(u64, usize, Vec<u8>)>,
    flush_cursor: usize,
    model: BTreeMap<Vec<u8>, KeyHistory>,
    /// Current live value bytes per key (mutation input; the history
    /// stores hashes).
    values: BTreeMap<Vec<u8>, Vec<u8>>,
    /// Injected virtual clock (µs), advanced once per round (L7).
    now_us: u64,
    /// The round's delivery and preparation work so far.
    counts: RoundCounts,
    report: ColdStormReport,
}

impl World {
    fn table(&mut self) -> &mut TieredTable {
        self.ks.tiered_store_mut(NS).expect("materialized")
    }

    fn find_file(&self, addr: u64) -> Option<&FleetFile> {
        self.files.iter().find(|f| addr >= f.base && addr < f.base + f.len)
    }

    #[track_caller]
    fn violation(&mut self, clause: Clause, message: String) {
        self.report.violations.push(clause, message);
    }
}

/// A GET's terminal answer, oracle-checked by the harness.
struct GetAnswer {
    key: Vec<u8>,
    answer: Option<(u32, u64)>, // (version, value_hash)
    from_seq: u64,
    to_seq: u64,
    served_cold: bool,
    chunks: u32,
    cancelled: bool,
}

/// What one lookup+issue planning borrow produced.
enum Plan {
    Ram(Option<(u32, u64)>),
    Fetch {
        addr: LogicalAddr,
        wait: inf_runtime::ColdWait,
        window_frames: u64,
        skip: usize,
    },
    /// Pool dry — backpressure; retry next poll round.
    Dry,
    /// A corruption the storm reports, with the clause of the planner line
    /// that decided it: one GET's attempt stops at it, the storm does not,
    /// so each planner's text keys its own clause (ADR-0234 D9).
    Corrupt(Clause, String),
}

/// Plans one read attempt under a single short borrow: resolve, map the
/// address to its pinned file, lease + issue the aligned window.
fn plan_read(world: &Rc<RefCell<World>>, key: &[u8], hash: u64, exclude: &[LogicalAddr]) -> Plan {
    let world = &mut *world.borrow_mut();
    match world.table().lookup(key, hash, exclude) {
        TieredLookup::Ram(addr) => {
            let parts = world.table().record(addr);
            Plan::Ram(Some((parts.version, hash64(parts.value, 0))))
        }
        TieredLookup::Miss => Plan::Ram(None),
        TieredLookup::Cold(addr) => {
            let Some((fd, file, frames, base)) =
                world.find_file(addr.to_raw()).map(|f| (f.fd, f.file, f.frames, f.base))
            else {
                let text = format!("cold addr {} maps to no file", addr.to_raw());
                return Plan::Corrupt(Clause::here(), text);
            };
            let (first, _, skip) =
                tier_frame_span(addr.to_raw() - base, TieredTable::RECORD_HEADER_LEN);
            let window_frames = (POOL_FRAMES as u64).min(frames - first);
            let len = (window_frames as usize) * TIER_FRAME_BYTES;
            let now_us = world.now_us;
            match world.cold.enqueue(
                fd,
                file,
                tier_frame_offset(first),
                len,
                inf_runtime::ReadClass::Foreground,
                now_us,
            ) {
                Ok(wait) => Plan::Fetch { addr, wait, window_frames, skip },
                Err(refused) => refused_plan(refused),
            }
        }
    }
}

/// Continuation-chunk issue (skip is zero by frame arithmetic — asserted
/// at the call site).
fn plan_chunk(world: &Rc<RefCell<World>>, addr: u64, done: usize, remaining: usize) -> Plan {
    let world = &mut *world.borrow_mut();
    let Some((fd, file, frames, base)) =
        world.find_file(addr).map(|f| (f.fd, f.file, f.frames, f.base))
    else {
        return Plan::Corrupt(Clause::here(), format!("staging addr {addr} maps to no file"));
    };
    let (first, _, skip) = tier_frame_span(addr - base + done as u64, remaining);
    assert_eq!(skip, 0, "continuation chunks start frame-aligned");
    let window_frames = (POOL_FRAMES as u64).min(frames - first);
    let len = (window_frames as usize) * TIER_FRAME_BYTES;
    let now_us = world.now_us;
    match world.cold.enqueue(
        fd,
        file,
        tier_frame_offset(first),
        len,
        inf_runtime::ReadClass::Foreground,
        now_us,
    ) {
        Ok(wait) => Plan::Fetch {
            addr: LogicalAddr::from_raw(addr).expect("fits"),
            wait,
            window_frames,
            skip,
        },
        Err(refused) => refused_plan(refused),
    }
}

/// A refused enqueue's plan: a full queue is backpressure (retry next
/// round); an unrepresentable read is permanent, and no generator here
/// plans a position above 2^49, so it is a corruption the storm reports
/// (ADR-0167 D3); and the storm's issuer starts at pair 0, so a spent
/// identity space is one too.
fn refused_plan(refused: inf_runtime::ColdRefused) -> Plan {
    match refused {
        inf_runtime::ColdRefused::QueueFull => Plan::Dry,
        inf_runtime::ColdRefused::Unrepresentable(read) => {
            let text = format!("enqueue refused an unrepresentable read: {read:?}");
            Plan::Corrupt(Clause::here(), text)
        }
        inf_runtime::ColdRefused::IdentityExhausted => {
            let text = "enqueue refused a spent identity space from pair 0".to_owned();
            Plan::Corrupt(Clause::here(), text)
        }
    }
}

/// The hardened GET: fetch-verify-retry with re-resolution after every
/// resume, bounded chunked staging for oversized records, and bounded
/// restarts when relocation moves the record mid-read.
/// One storm `GET` as a task, its key and its cancel roll: its answer kept for the round's
/// check.
async fn storm_get(
    world: Rc<RefCell<World>>,
    (key, cancel_roll): (Vec<u8>, u64),
    sink: Rc<RefCell<Vec<GetAnswer>>>,
) {
    let answer = cold_get(world, key, cancel_roll).await;
    sink.borrow_mut().push(answer);
}

async fn cold_get(world: Rc<RefCell<World>>, key: Vec<u8>, cancel_roll: u64) -> GetAnswer {
    let hash = world.borrow().ks.hasher().hash(&key);
    let from_seq = world.borrow().model.get(&key).map_or(0, |h| h.seq);
    let mut answer = GetAnswer {
        key: key.clone(),
        answer: None,
        from_seq,
        to_seq: 0,
        served_cold: false,
        chunks: 0,
        cancelled: false,
    };
    let mut exclude: Vec<LogicalAddr> = Vec::new();
    let mut restarts = 0u32;
    'attempt: loop {
        if restarts > 32 {
            world.borrow_mut().violation(
                Clause::here(),
                format!("GET livelock (>32 restarts) for {}", String::from_utf8_lossy(&key)),
            );
            break;
        }
        let plan = plan_read(&world, &key, hash, &exclude);
        let (addr, wait, window_frames, skip) = match plan {
            Plan::Ram(state) => {
                answer.answer = state;
                break;
            }
            Plan::Fetch { addr, wait, window_frames, skip } => (addr, wait, window_frames, skip),
            Plan::Dry => {
                // Pool backpressure (S10 shapes it properly): retry after
                // the round turns — never counted against the relocation
                // restart cap.
                YieldOnce::default().await;
                continue;
            }
            Plan::Corrupt(clause, message) => {
                world.borrow_mut().violation(clause, message);
                break;
            }
        };
        // The client-disconnect legs (both cancellation interleavings the
        // S10 queue model exposes; custody is the end-of-run reconcile's
        // job either way):
        //   early — dropped while still queued: the drain must skip it
        //   and spend no device read (`cancelled_queued` counts it);
        //   late  — dropped after the round's drain+completion delivered
        //   the value: the parked `ColdDone` releases on drop.
        if cancel_roll < CANCEL_PERMILLE {
            let early = cancel_roll < CANCEL_PERMILLE / 2;
            if !early {
                YieldOnce::default().await; // let the round drain + deliver
            }
            drop(wait);
            answer.cancelled = true;
            let world = &mut *world.borrow_mut();
            world.report.cancelled += 1;
            if early {
                world.report.cancelled_early += 1;
            } else {
                world.report.cancelled_late += 1;
            }
            break;
        }
        let done = wait.await; // ← suspension: plain data only
        world.borrow_mut().counts.received += 1;
        if let Err(errno) = done.outcome() {
            world.borrow_mut().violation(
                Clause::here(),
                format!("cold read errno {errno} (pin discipline broken?)"),
            );
            break;
        }
        // Re-resolve before trusting anything (the M0 custody rule).
        enum After {
            Serve(Option<(u32, u64)>),
            Stage { total: usize, assembled: Vec<u8> },
            Retry,
            Restart,
        }
        let after = {
            let w = &mut *world.borrow_mut();
            match w.table().lookup(&key, hash, &exclude) {
                TieredLookup::Ram(promoted) => {
                    let parts = w.table().record(promoted);
                    After::Serve(Some((parts.version, hash64(parts.value, 0))))
                }
                TieredLookup::Miss => After::Serve(None),
                TieredLookup::Cold(now) if now == addr => done.bytes(|window| {
                    let mut head = Vec::new();
                    if tier_extract(window, skip, TieredTable::RECORD_HEADER_LEN, &mut head)
                        .is_err()
                    {
                        w.report.violations.push(Clause::here(), "tier frame CRC failed".into());
                        return After::Serve(None);
                    }
                    let total = TieredTable::record_len_from_header(&head);
                    let window_data = window_frames as usize * TIER_FRAME_DATA;
                    if skip + total <= window_data {
                        let mut record = Vec::new();
                        tier_extract(window, skip, total, &mut record).expect("verified above");
                        let parts = TieredTable::decode_record(&record);
                        if parts.key == key {
                            After::Serve(Some((parts.version, hash64(parts.value, 0))))
                        } else {
                            After::Retry // 2⁻²² fingerprint false positive
                        }
                    } else {
                        // Oversized: keep the first window's payload and
                        // stage the rest chunk by chunk.
                        let take = window_data - skip;
                        let mut assembled = Vec::with_capacity(total);
                        tier_extract(window, skip, take, &mut assembled).expect("verified above");
                        After::Stage { total, assembled }
                    }
                }),
                TieredLookup::Cold(_) => After::Restart,
            }
        };
        drop(done); // custody back before any further await
        match after {
            After::Serve(state) => {
                answer.answer = state;
                answer.served_cold = true;
                break;
            }
            After::Retry => {
                exclude.push(addr);
                continue;
            }
            After::Restart => {
                restarts += 1;
                continue;
            }
            After::Stage { total, mut assembled } => {
                world.borrow_mut().report.chunked_reads += 1;
                while assembled.len() < total {
                    answer.chunks += 1;
                    let remaining = total - assembled.len();
                    let plan = plan_chunk(&world, addr.to_raw(), assembled.len(), remaining);
                    let (wait, window_frames) = match plan {
                        Plan::Fetch { wait, window_frames, .. } => (wait, window_frames),
                        Plan::Dry => {
                            YieldOnce::default().await;
                            continue;
                        }
                        Plan::Corrupt(clause, message) => {
                            world.borrow_mut().violation(clause, message);
                            break 'attempt;
                        }
                        Plan::Ram(_) => unreachable!("plan_chunk never resolves"),
                    };
                    let done = wait.await;
                    world.borrow_mut().counts.received += 1;
                    if let Err(errno) = done.outcome() {
                        world
                            .borrow_mut()
                            .violation(Clause::here(), format!("staging read errno {errno}"));
                        break 'attempt;
                    }
                    let w = &mut *world.borrow_mut();
                    match w.table().lookup(&key, hash, &exclude) {
                        TieredLookup::Cold(now) if now == addr => {
                            let ok = done.bytes(|window| {
                                let take = remaining.min(window_frames as usize * TIER_FRAME_DATA);
                                let mut piece = Vec::new();
                                if tier_extract(window, 0, take, &mut piece).is_err() {
                                    return false;
                                }
                                assembled.extend_from_slice(&piece);
                                true
                            });
                            if !ok {
                                w.report
                                    .violations
                                    .push(Clause::here(), "staging frame CRC failed".into());
                                break 'attempt;
                            }
                        }
                        TieredLookup::Ram(promoted) => {
                            // Promoted mid-staging: abandon the stale
                            // prefix, serve RAM (fresher; both legal).
                            let parts = w.table().record(promoted);
                            answer.answer = Some((parts.version, hash64(parts.value, 0)));
                            drop(done);
                            break 'attempt;
                        }
                        TieredLookup::Miss => {
                            answer.answer = None;
                            drop(done);
                            break 'attempt;
                        }
                        TieredLookup::Cold(_) => {
                            drop(done);
                            restarts += 1;
                            continue 'attempt;
                        }
                    }
                }
                let parts = TieredTable::decode_record(&assembled);
                if parts.key == key {
                    answer.answer = Some((parts.version, hash64(parts.value, 0)));
                    answer.served_cold = true;
                    break;
                }
                exclude.push(addr);
            }
        }
    }
    {
        let world = &mut *world.borrow_mut();
        world.report.restarts += u64::from(restarts);
        answer.to_seq = world.model.get(&key).map_or(0, |h| h.seq);
    }
    answer
}

/// One cooperative yield (retry-next-round pacing for PoolDry).
#[derive(Default)]
struct YieldOnce {
    parked: bool,
}

impl core::future::Future for YieldOnce {
    type Output = ();

    fn poll(
        self: core::pin::Pin<&mut Self>,
        cx: &mut core::task::Context<'_>,
    ) -> core::task::Poll<()> {
        let this = core::pin::Pin::into_inner(self);
        if this.parked {
            return core::task::Poll::Ready(());
        }
        this.parked = true;
        cx.waker().wake_by_ref();
        core::task::Poll::Pending
    }
}

// ---- harness legs (synchronous, between executor slices) ------------------

/// Seeded mutations — relocations, deletes, inserts, exact-fit updates —
/// with the §3.3 assert: the write/delete path never issues a cold read.
fn mutate_round(world: &mut World, rng: &mut SplitMix64, ops: &mut u64, budget: u64) {
    let issued_before = world.cold.counters().issued;
    for _ in 0..MUTATIONS_PER_ROUND.min(budget as usize) {
        *ops += 1;
        let key = format!("k:{:04}", rng.next_u64() % KEYS).into_bytes();
        let roll = rng.next_u64() % 100;
        let hash = world.ks.hasher().hash(&key);
        let current = world.values.get(&key).cloned();
        match (roll, current) {
            // Delete: index + accounting only, even when cold.
            (0..=14, Some(value)) => {
                let found = lookup_addr(world, &key, hash);
                if let Some(addr) = found {
                    let len = TieredTable::RECORD_HEADER_LEN + key.len() + value.len();
                    world.table().delete(hash, addr, len);
                    note_repoint(world, &key, addr);
                    world.values.remove(&key);
                    world.model.entry(key).or_default().push(None);
                }
            }
            // Exact-fit update (in-place when mutable), else relocation.
            (15.., Some(value)) => {
                let same_len = roll < 25;
                let new_value = if same_len {
                    vec![(rng.next_u64() % 251) as u8; value.len()]
                } else {
                    seeded_value(rng)
                };
                upsert(world, &key, &new_value, hash);
            }
            (_, None) => {
                let value = seeded_value(rng);
                upsert(world, &key, &value, hash);
            }
        }
    }
    let issued_after = world.cold.counters().issued;
    if issued_after != issued_before {
        world.violation(
            Clause::here(),
            "mutation round issued a cold read: the write path reads the index only".into(),
        );
    }
}

/// Mostly small values; occasionally oversized (chunked-staging food).
fn seeded_value(rng: &mut SplitMix64) -> Vec<u8> {
    let oversized = rng.next_u64().is_multiple_of(200);
    let len = if oversized {
        (20 << 10) + (rng.next_u64() % (20 << 10)) as usize
    } else {
        24 + (rng.next_u64() % 240) as usize
    };
    vec![(rng.next_u64() % 251) as u8; len]
}

fn lookup_addr(world: &mut World, key: &[u8], hash: u64) -> Option<LogicalAddr> {
    match world.table().lookup(key, hash, &[]) {
        TieredLookup::Ram(addr) | TieredLookup::Cold(addr) => Some(addr),
        TieredLookup::Miss => None,
    }
}

fn upsert(world: &mut World, key: &[u8], value: &[u8], hash: u64) {
    let old = world.values.get(key).map(Vec::len);
    let found = lookup_addr(world, key, hash);
    let placed = match (found, old) {
        (Some(addr), Some(old_len)) => {
            let len = TieredTable::RECORD_HEADER_LEN + key.len() + old_len;
            let version = world
                .model
                .get(key)
                .and_then(|h| h.states.last())
                .map_or(0, |s| s.1.map_or(0, |(v, _)| v));
            let placed = write_with_backpressure(world, |w| {
                w.table().update(key, value, hash, addr, len, version)
            });
            if placed != addr {
                note_repoint(world, key, addr);
            }
            placed
        }
        _ => write_with_backpressure(world, |w| w.table().insert(key, value, hash)),
    };
    let parts_version = world.table().record(placed).version;
    let len = world.table().record(placed).encoded_len;
    world.log.push((placed.to_raw(), len, key.to_vec()));
    world.values.insert(key.to_vec(), value.to_vec());
    world.model.entry(key.to_vec()).or_default().push(Some((parts_version, hash64(value, 0))));
}

/// The harness's synchronous backpressure: a budget-window refusal
/// drains one MAINTAIN round and retries (the m4-pressure scenario owns
/// the suspended-writer shape; here the storm must simply never wedge).
fn write_with_backpressure(
    world: &mut World,
    mut write: impl FnMut(&mut World) -> Result<LogicalAddr, inf_store::OpError>,
) -> LogicalAddr {
    for _ in 0..64 {
        match write(world) {
            Ok(placed) => return placed,
            Err(_) => maintain_round(world),
        }
    }
    panic!("mutation could not fit after 64 drain rounds (budget wedge)");
}

/// A repoint/delete left `addr`'s bytes dead: drop the key from its
/// containing file's live set (the S14 shape, harness-tracked).
fn note_repoint(world: &mut World, key: &[u8], addr: LogicalAddr) {
    let raw = addr.to_raw();
    if let Some(file) = world.files.iter_mut().find(|f| raw >= f.base && raw < f.base + f.len) {
        file.live.retain(|k| k != key);
    }
}

/// Demotion + the per-round flush leg: everything sealed this round
/// lands in one (or more, across ring holes) fresh tier files — sealed,
/// fdatasync'd, fd kept for cold reads, live set recorded.
fn maintain_round(world: &mut World) {
    world.ks.demote_tick();
    flush_all_sealed(world);
    world.ks.demote_tick();
}

fn flush_all_sealed(world: &mut World) {
    let ro = world.table().space().ro_boundary().to_raw();
    let flushed = world.table().space().flushed().to_raw();
    if flushed == ro {
        return;
    }
    let mut writer: Option<(TierWriter<SimDisk>, Vec<Vec<u8>>)> = None;
    let mut confirmed = flushed;
    while world.flush_cursor < world.log.len() {
        let (addr, len, key) = world.log[world.flush_cursor].clone();
        if addr + len as u64 > ro {
            break;
        }
        if addr >= flushed {
            let contiguous =
                writer.as_ref().is_some_and(|(w, _)| w.base().to_raw() + w.data_len() == addr);
            if !contiguous {
                seal_file(world, writer.take());
                let base = LogicalAddr::from_raw(addr).expect("fits");
                let disk = world.disk.clone();
                let w = TierWriter::create(
                    &disk,
                    &world.shard_dir,
                    world.next_file_id,
                    0,
                    NS,
                    base,
                    TierIoMode::Buffered,
                )
                .expect("tier file");
                world.next_file_id += 1;
                writer = Some((w, Vec::new()));
            }
            let bytes = world
                .table()
                .record_bytes(LogicalAddr::from_raw(addr).expect("fits"), len)
                .to_vec();
            let (w, live) = writer.as_mut().expect("ensured above");
            w.append(LogicalAddr::from_raw(addr).expect("fits"), &bytes).expect("append");
            // Only records still pointed at by the index are live here;
            // dead copies flush as raw bytes (the contiguous-range rule).
            let hash = world.ks.hasher().hash(&key);
            if lookup_addr(world, &key, hash).map(LogicalAddr::to_raw) == Some(addr) {
                live.push(key);
            }
            confirmed = addr + len as u64;
        }
        world.flush_cursor += 1;
    }
    seal_file(world, writer.take());
    if confirmed > flushed {
        world.table().space_mut().advance_flushed(LogicalAddr::from_raw(confirmed).expect("fits"));
    }
}

fn seal_file(world: &mut World, writer: Option<(TierWriter<SimDisk>, Vec<Vec<u8>>)>) {
    let Some((mut w, live)) = writer else { return };
    w.sync().expect("sim fdatasync before the watermark advances");
    let id = PinKey::new(LifetimeId::new(NS.0), TierFileId::new(world.next_file_id - 1));
    world.files.push(FleetFile {
        file: id,
        base: w.base().to_raw(),
        len: w.data_len(),
        frames: w.data_len().div_ceil(TIER_FRAME_DATA as u64),
        fd: w.raw_fd().expect("sim files carry fake fds"),
        path: w.path().to_owned(),
        handle: Some(w),
        live,
        unlinked: false,
    });
}

/// The compaction-shaped wave: relocate every live record out of the
/// oldest populated file, then unlink it — **deferred while its
/// in-flight pin count is nonzero** (§3.3; the deferral must be
/// observed under flood for the AC).
fn relocation_wave(world: &mut World) {
    // Adversarial target choice (the DST's job): prefer a file the flood
    // is holding pins on right now — relocating its records under the
    // in-flight reads is the exact race the AC names, and its unlink
    // must then defer on the pins.
    let pinned = world
        .files
        .iter()
        .position(|f| !f.unlinked && !f.live.is_empty() && world.cold.inflight_on(f.file) > 0);
    let oldest = world.files.iter().position(|f| !f.unlinked && !f.live.is_empty());
    let Some(index) = pinned.or(oldest) else {
        unlink_drained(world);
        return;
    };
    let keys = world.files[index].live.clone();
    for key in keys {
        let hash = world.ks.hasher().hash(&key);
        let Some(value) = world.values.get(&key).cloned() else { continue };
        // Content-preserving relocation, modeled as an update (the real
        // S15 copy-forward preserves versions; this harness's oracle
        // tracks whatever version the mutation produces — content is
        // what must never be wrong).
        upsert(world, &key, &value, hash);
    }
    unlink_drained(world);
}

fn unlink_drained(world: &mut World) {
    let mut deferrals = 0u64;
    let mut unlinks = 0u64;
    for i in 0..world.files.len() {
        let (file, empty, path) = {
            let f = &world.files[i];
            (f.file, f.live.is_empty() && !f.unlinked, f.path.clone())
        };
        if !empty {
            continue;
        }
        if world.cold.inflight_on(file) > 0 {
            deferrals += 1; // pinned: the unlink waits for the drain.
            continue;
        }
        world.disk.remove_file(&path).expect("sim unlink");
        world.files[i].unlinked = true;
        world.files[i].handle = None; // close after the pins drained
        unlinks += 1;
    }
    world.report.unlink_deferrals += deferrals;
    world.report.unlinks += unlinks;
    world.report.trace_hash = hash64(&unlinks.to_le_bytes(), world.report.trace_hash ^ deferrals);
}

/// Pump the sim driver, record its TierRead receipts in the custody table
/// (the plane's completion-dispatch role) and serve the round's delivery
/// from its one turn, which both pumps share (ADR-0181 R2).
fn pump(world: &mut World, recv_pool: &mut BufferPool, turn: &mut ColdTurn) {
    // Canary: the harness begins a turn at each pump, not each round.
    #[cfg(inf_canary_cold_turn_budget_per_pump)]
    {
        *turn = ColdTurn::begin();
    }
    // S10: the drain admits queued intents (merge + QD cap + deficit)
    // into the same submit the eager path always rode.
    let cold = world.cold.clone();
    let issued = cold.drain(|op| world.driver.push(op));
    world.counts.issued += issued;
    world.counts.issued_drain_max = world.counts.issued_drain_max.max(issued);
    let mut out = Vec::new();
    world.driver.submit_and_reap(recv_pool, Wait::Poll, &mut out).expect("sim submit");
    for completion in out {
        if let ColdReceipt::Foreign = record_receipt(&world.cold, completion, world.now_us) {
            world.violation(Clause::here(), "a cold receipt named no issued read".into());
        }
    }
    deliver(world, turn);
}

/// The round's delivery service on its turn's allowance (the plane's
/// `before_execute` role): the values delivered and the members orphaned,
/// counted.
fn deliver(world: &mut World, turn: &mut ColdTurn) {
    let progress = world.cold.deliver_ready(turn.delivery(), world.now_us);
    world.counts.delivered += progress.delivered;
    world.counts.orphaned += progress.unclaimed;
}

/// Records one `TierRead` completion, its outcome as the dispatch decides
/// it: a full window, or the op's errno.
pub(crate) fn record_receipt(cold: &ColdReads, completion: Completion, now_us: u64) -> ColdReceipt {
    assert_eq!(completion.token.class(), TokenClass::TierRead);
    let outcome = match completion.result {
        CompletionResult::TierRead => Ok(()),
        CompletionResult::Error { errno, .. } => Err(errno),
        other @ (CompletionResult::Accepted { .. }
        | CompletionResult::Recv { .. }
        | CompletionResult::RecvDropped
        | CompletionResult::Sent { .. }
        | CompletionResult::LogWritten
        | CompletionResult::Synced
        | CompletionResult::TierOpened { .. }
        | CompletionResult::Closed) => panic!("a tier read completed as {other:?}"),
    };
    cold.record_completion(completion.token, outcome, now_us)
}

/// Opens the round's counts; returns the host's `unclaimed` so far.
fn begin_round(world: &mut World) -> u64 {
    world.counts = RoundCounts::default();
    world.cold.counters().unclaimed
}

/// Closes the round's counts: its orphaned members, the sum of its delivery
/// calls' `unclaimed`, must be the `unclaimed` the host counted since
/// `unclaimed_before` (a wiring check).
fn end_round(world: &mut World, unclaimed_before: u64) {
    let counted = world.cold.counters().unclaimed - unclaimed_before;
    if counted != u64::from(world.counts.orphaned) {
        let orphaned = world.counts.orphaned;
        world.violation(
            Clause::here(),
            format!("the round's {orphaned} orphaned members, the host counted {counted}"),
        );
    }
    let counts = world.counts;
    world.report.rounds.push(counts);
}

/// Runs the scenario once. Deterministic from the seed (L7).
#[must_use]
pub fn run_cold_storm_scenario(scenario: &ColdStormScenario) -> ColdStormReport {
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    if scenario.leg != ColdLeg::Storm {
        return legs::run_leg(scenario);
    }
    let mut rng = SplitMix64::new(scenario.seed ^ 0xC01D_5701);
    let demote = DemotionConfig {
        mem_budget_bytes: BUDGET,
        mutable_permille: 60, // small mutable window ⇒ records age cold fast
        slice_bytes: 16 << 10,
    };
    let ring = demote.ring_reserve_bytes().expect("valid budget");
    let mut ks = Keyspace::new(
        StoreConfig { hasher: KeyHasher::from_seed(scenario.seed), ..Default::default() },
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    assert!(
        ks.materialize_tiered(
            NS,
            AddressSpaceConfig {
                reserve_bytes: ring,
                page_bytes: PAGE as usize,
                life_origin: LogicalAddr::ZERO,
            },
            demote,
            KEYS as usize * 2,
            &census,
        )
        .is_ok()
    );
    let disk = SimDisk::new();
    let world = Rc::new(RefCell::new(World {
        ks,
        cold: ColdReads::with_config(
            inf_alloc::AlignedPool::new(POOL_BUFFERS, POOL_FRAMES * TIER_FRAME_BYTES),
            inf_runtime::ColdReadConfig { qd_cap: QD_CAP, ..Default::default() },
            &census,
        ),
        driver: SimDriver::with_disk(
            CellNet::new(0, scenario.seed ^ 0xD15C, Plant::None),
            disk.clone(),
        ),
        disk,
        shard_dir: PathBuf::from("node/shard-0"),
        files: Vec::new(),
        next_file_id: 0,
        log: Vec::new(),
        flush_cursor: 0,
        model: BTreeMap::new(),
        values: BTreeMap::new(),
        now_us: 0,
        counts: RoundCounts::default(),
        report: ColdStormReport::default(),
    }));
    let (census, _mark) = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0));
    let mut layout = inf_runtime::ExecutorLayout::new(&census);
    let gets = layout.class(&storm_get, crate::limits::COLDSTORM_GETS);
    let gets = gets.expect("the storm's one class");
    let mut ex = layout.build().expect("the storm's executor");
    let mut recv_pool = BufferPool::new(2, 4096);
    let answers: Rc<RefCell<Vec<GetAnswer>>> = Rc::new(RefCell::new(Vec::new()));

    let mut ops = 0u64;
    let mut round = 0u64;
    while ops < scenario.ops || ex.live_tasks() > 0 {
        round += 1;
        assert!(round < scenario.ops.max(1) * 4, "storm rounds exploded (liveness)");
        // One host turn a round: its delivery allowance serves the ready
        // work first, then both pumps share what is left (ADR-0181 R2).
        let mut turn = ColdTurn::begin();
        let unclaimed_before = {
            let mut world = world.borrow_mut();
            world.now_us = round * ROUND_US;
            let now = world.now_us;
            world.report.state.number(b"round-time-us", now);
            let unclaimed_before = begin_round(&mut world);
            deliver(&mut world, &mut turn);
            unclaimed_before
        };
        // Foreground: new GETs (cold-heavy once files exist).
        if ops < scenario.ops {
            for _ in 0..GETS_PER_ROUND {
                ops += 1;
                let absent = rng.next_u64().is_multiple_of(20);
                let key = if absent {
                    format!("absent:{:04}", rng.next_u64() % 64).into_bytes()
                } else {
                    format!("k:{:04}", rng.next_u64() % KEYS).into_bytes()
                };
                let cancel_roll = rng.next_u64() % 1000;
                let world_rc = Rc::clone(&world);
                let sink = Rc::clone(&answers);
                let inf_runtime::TaskAdmission::Granted(permit) = ex.reserve(gets) else {
                    panic!("the storm's class holds every GET in flight");
                };
                let _ = permit.poll_immediate(|| storm_get(world_rc, (key, cancel_roll), sink));
            }
        }
        ex.run_ready(512); // issue: cold reads go in flight, pins held.
        // Mutations + waves + demotion run WHILE reads are in flight —
        // the racing window the AC names: relocation repoints addresses
        // under suspended reads, and the wave's unlink must defer on the
        // §3.3 pins the flood is holding.
        {
            let world = &mut *world.borrow_mut();
            if ops < scenario.ops {
                let budget = scenario.ops - ops;
                mutate_round(world, &mut rng, &mut ops, budget);
            }
            if round.is_multiple_of(WAVE_EVERY) {
                relocation_wave(world);
            }
            maintain_round(world);
            pump(world, &mut recv_pool, &mut turn);
        }
        ex.run_ready(512); // resume: re-resolve, decode, or restart.
        {
            let world = &mut *world.borrow_mut();
            pump(world, &mut recv_pool, &mut turn); // chunk continuations
        }
        ex.run_ready(512);
        // Oracle: verify every completed GET against the history model.
        {
            let world = &mut *world.borrow_mut();
            for answer in answers.borrow_mut().drain(..) {
                verify_answer(world, answer);
            }
            end_round(world, unclaimed_before);
        }
    }

    // Custody reconciles: no lease, pin, or in-flight entry survives.
    let world = &mut *world.borrow_mut();
    if let Err(leak) = world.cold.reconcile() {
        world.report.violations.push(Clause::here(), format!("custody leak: {leak:?}"));
    }
    let cold = world.cold.clone();
    judge_delivery_work(&mut world.report, &cold, |counts| counts.received);
    let counters = world.cold.counters();
    world.report.merged_waiters = counters.merged_waiters;
    world.report.queue_high_water = counters.queue_depth_high_water;
    // Both cancellation interleavings the queue model exposes must be
    // exercised (the sim device completes inline, so the mid-flight
    // unclaimed class belongs to the real-backend test, not this DST).
    if world.report.cancelled_early > 0 && counters.cancelled_queued == 0 {
        world
            .report
            .violations
            .push(Clause::here(), "early cancel never skipped at the drain".into());
    }
    if world.report.cancelled > 0
        && (world.report.cancelled_early == 0 || world.report.cancelled_late == 0)
    {
        world
            .report
            .violations
            .push(Clause::here(), "a cancellation leg went unexercised (knobs drifted)".into());
    }
    // The S10 admission identity at quiesce, and the cap that must hold.
    if counters.enqueued != counters.issued + counters.merged_waiters + counters.cancelled_queued {
        world.report.violations.push(Clause::here(), format!(
            "admission identity broken: enqueued {} != issued {} + merged {} + cancelled_queued {}",
            counters.enqueued, counters.issued, counters.merged_waiters, counters.cancelled_queued
        ));
    }
    if world.cold.qd_percentile(100.0) > QD_CAP as u64 {
        world.report.violations.push(
            Clause::here(),
            format!(
                "device QD exceeded the cap: sampled max {} > {QD_CAP}",
                world.cold.qd_percentile(100.0)
            ),
        );
    }
    if scenario.ops >= 100_000 && counters.merged_waiters == 0 {
        world
            .report
            .violations
            .push(Clause::here(), "no coalescing observed at storm scale".into());
    }
    if world.report.chunked_reads == 0 {
        world
            .report
            .violations
            .push(Clause::here(), "no oversized record staged (knobs drifted)".into());
    }
    if world.report.unlink_deferrals == 0 {
        world
            .report
            .violations
            .push(Clause::here(), "no unlink deferral observed under flood".into());
    }
    drain_violations(core::slice::from_ref(world.driver.net()), &mut world.report.violations);
    let mut report = std::mem::take(&mut world.report);
    report.state.number(b"finish-time-us", world.now_us);
    report.state.keyspace(&world.ks, inf_foundation::time::Nanos(world.now_us * 1000));
    report.state.disk(&world.disk);
    report.state_hash = report.state.value();
    report.trace_hash = hash64(
        &counters.issued.to_le_bytes(),
        report.trace_hash ^ counters.completed ^ counters.unclaimed,
    );
    report
}

fn verify_answer(world: &mut World, answer: GetAnswer) {
    world.report.gets += 1;
    if answer.cancelled {
        return; // no answer to judge; custody is the reconcile's job.
    }
    world.report.cold_served += u64::from(answer.served_cold);
    let legal = match world.model.get(&answer.key) {
        Some(history) => history.accepts(answer.from_seq, answer.to_seq, answer.answer),
        None => answer.answer.is_none(),
    };
    if !legal {
        world.report.violations.push(
            Clause::here(),
            format!(
                "wrong read for {}: {:?} not a state in [{}, {}]",
                String::from_utf8_lossy(&answer.key),
                answer.answer,
                answer.from_seq,
                answer.to_seq
            ),
        );
    }
    world.report.trace_hash = hash64(
        &answer.key,
        world.report.trace_hash
            ^ answer.answer.map_or(0, |(v, h)| h ^ u64::from(v))
            ^ u64::from(answer.chunks),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every fixed leg runs its shape at one seed. Each but the stop leg
    /// engages it and reads clean (custody back, every request answered with
    /// its file's bytes); the stop leg reads `VACUOUS`, and nothing else,
    /// while the host has no stop to mark. Each leg's rounds are recorded.
    #[test]
    fn every_fixed_leg_runs_its_shape() {
        for (leg, name) in ColdLeg::ALL {
            if leg == ColdLeg::Storm {
                continue;
            }
            let identity_start = (leg == ColdLeg::Identity)
                .then_some(inf_runtime::limits::COLD_IDENTITY_PAIRS_MAX - 2);
            let scenario =
                ColdStormScenario { leg, identity_start, ..ColdStormScenario::m4_cold(1) };
            let report = run_cold_storm_scenario(&scenario);
            assert_eq!(report.leg, leg);
            assert!(!report.rounds.is_empty(), "{name}: no round recorded");
            let vacuous: Vec<&str> =
                report.violations.iter().filter(|v| v.starts_with("VACUOUS")).collect();
            if leg == ColdLeg::Stop {
                assert_eq!(vacuous.len(), 1, "{name}: {:?}", report.violations);
                assert_eq!(report.violations.len(), 1, "{name}: {:?}", report.violations);
            } else {
                assert!(report.ok(), "{name}: {:?}", report.violations);
            }
        }
    }
}
