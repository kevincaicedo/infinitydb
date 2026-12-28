//! The tier cell's lane tests: the round's groups under a real device
//! budget, the cell's turn, the cold window's bound, the lanes.

use super::*;
use crate::durable::ack_class::{AckClass, AckClasses};
use crate::durable::boot::BootDurable;
use inf_foundation::FileOffset;
use inf_foundation::bounded::CapCensus;
use inf_foundation::fault::FaultSpec;
use inf_foundation::time::Nanos;
use inf_log::TIER_FRAME_BYTES;
use inf_log::fs::TierIoMode;
use inf_log::fs::mem::MemFs;
use inf_log::fs::sim::SimDisk;
use inf_runtime::{ClassSlice, DeviceBudget, DeviceModel, IoClass};
use inf_store::{AddressSpaceConfig, DemotionConfig, KeyHasher};
use inf_store::{Keyspace, StoreConfig, TierSpec};

/// A standalone tier cell: the only cell of a node whose directory it
/// owns, with a one-cell transport part and that cell's worker lane on the
/// test's one thread. It dereferences to the cell; its `Drop` cuts the
/// part with its lane, as the simulator's node does at a life's end.
pub(crate) struct Standalone<F: SegmentFs + Clone>
where
    F::File: crate::tier_retire::FinalClose,
{
    cell: TierCell<F>,
    tier: crate::tier_retire::DetachedTier<F::File>,
}

impl<F: SegmentFs + Clone> Standalone<F>
where
    F::File: crate::tier_retire::FinalClose,
{
    /// One iteration of the cell's worker, which never waits: its pass
    /// closes and unlinks the jobs the cell offered, through the cell's
    /// file system.
    pub(crate) fn step_worker(&mut self) {
        let fs = self.cell.fs.clone();
        self.tier.iterate(&fs);
    }

    /// The cell's drain until nothing is out and no position is pending: a
    /// MAINTAIN, then the worker's iteration, at most `turns` times, at the
    /// injected time `now`. Returns the turns it took.
    pub(crate) fn drain_until_quiet(&mut self, now: Nanos, turns: u32) -> u32 {
        for turn in 0..turns {
            self.cell.retire_walk(now, |_| true, |_| true);
            let out = self.cell.retire_gauges().jobs_out;
            if self.cell.walk_pending() == 0 && out == 0 {
                return turn;
            }
            self.step_worker();
        }
        turns
    }
}

impl<F: SegmentFs + Clone> core::ops::Deref for Standalone<F>
where
    F::File: crate::tier_retire::FinalClose,
{
    type Target = TierCell<F>;

    fn deref(&self) -> &TierCell<F> {
        &self.cell
    }
}

impl<F: SegmentFs + Clone> core::ops::DerefMut for Standalone<F>
where
    F::File: crate::tier_retire::FinalClose,
{
    fn deref_mut(&mut self) -> &mut TierCell<F> {
        &mut self.cell
    }
}

impl<F: SegmentFs + Clone> Drop for Standalone<F>
where
    F::File: crate::tier_retire::FinalClose,
{
    fn drop(&mut self) {
        if std::thread::panicking() {
            return;
        }
        if let Some(grants) = self.cell.grants.as_mut() {
            self.tier.cut(grants.part_mut());
        }
    }
}

impl<F: SegmentFs + Clone> TierCell<F>
where
    F::File: crate::tier_retire::FinalClose,
{
    /// A tier cell that is the only cell of a node whose directory it owns.
    pub(crate) fn standalone(
        fs: F,
        cell: u32,
        shard_dir: PathBuf,
        census: Rc<CapCensus>,
    ) -> Standalone<F> {
        let boot = crate::tier_retire::TierLifetimeBoot::reserve::<F::File>(1)
            .expect("a one-cell reservation");
        let crate::tier_retire::TierBoot { shared, writer, worker, mut parts } = boot;
        let part = parts.pop().expect("one cell's part");
        let receipts =
            inf_foundation::grants::ReceiptBoard::writer(&shared.receipts, 0).expect("cell 0");
        let mut grants = CellGrants::new(
            shared.directory,
            receipts,
            part,
            shared.board,
            crate::control::RetireWake::unwired(),
        );
        grants.writer = Some(writer);
        let nodes =
            WaitNodes::build(crate::limits::TEST_WAIT_NODES, &census).expect("a test pool").nodes;
        let cell = TierCell::new(fs, cell, shard_dir, census, nodes, Some(grants));
        Standalone { cell, tier: crate::tier_retire::DetachedTier::new(worker, parts) }
    }
}

/// A standalone cell's fixtures: its own directory, granting as the
/// catalog writer would.
impl<F: SegmentFs + Clone> TierCell<F> {
    /// Grants `ns` the lowest Vacant directory position, as an accepted
    /// tiered `CREATE` does, and installs its owner; returns its index in
    /// the Live order. `None` when every position is held.
    pub(crate) fn try_create_ns(&mut self, ns: NsId, spec: &TierSpec) -> Option<usize> {
        drop(self.try_attach_ns(ns, spec)?);
        self.live().position(|t| t.ns == ns)
    }

    /// The same, with the syncs its attach owes.
    fn try_attach_ns(&mut self, ns: NsId, spec: &TierSpec) -> Option<Attached<F::File>> {
        let grants = self.grants.as_mut().expect("a standalone cell's grants");
        let directory = Arc::clone(&grants.directory);
        let vacant = grants
            .writer
            .as_mut()
            .expect("a standalone writer")
            .positions()
            .find(|&p| directory.slot(p) == GrantSlot::Vacant)?;
        grants.writer.as_mut().expect("a standalone writer").reserve(vacant, ns.0);
        grants.writer.as_mut().expect("a standalone writer").stage_declared(vacant, ns.0);
        let _published = grants.writer.as_mut().expect("a standalone writer").publish();
        let permit = self.admit_install(ns).expect("a Declared grant at a Vacant position");
        let dirs = self.make_dirs(&permit).expect("a directory of its own");
        Some(self.install(permit, spec, dirs))
    }

    /// Takes `lender`'s directory and transport part, or gives them back: a
    /// plane's cell with no catalog writer installs its owners under a
    /// standalone cell's grants.
    pub(crate) fn swap_grants(&mut self, lender: &mut TierCell<F>) {
        std::mem::swap(&mut self.grants, &mut lender.grants);
    }

    /// [`try_create_ns`](Self::try_create_ns) where a position is free.
    pub(crate) fn create_ns(&mut self, ns: NsId, spec: &TierSpec) -> usize {
        self.try_create_ns(ns, spec).expect("a Vacant grant position")
    }

    /// Drops `ns` as an accepted durable `DROP` does: its grant published
    /// Retiring, its owner drained with release epoch 1.
    pub(crate) fn drop_ns(&mut self, ns: NsId) {
        let grants = self.grants.as_mut().expect("a standalone cell's grants");
        let pos = grants
            .writer
            .as_ref()
            .expect("a standalone writer")
            .positions()
            .find(|&p| grants.directory.slot(p) == GrantSlot::Declared(ns.0))
            .expect("a Declared grant");
        grants.writer.as_mut().expect("a standalone writer").stage_retiring(pos, ns.0);
        let _published = grants.writer.as_mut().expect("a standalone writer").publish();
        assert!(self.drain(ns, 1), "a Live owner of the dropped namespace");
    }

    /// Returns every Retiring position whose receipt this cell published to
    /// Vacant, as the writer's reclaim does once every cell named it.
    pub(crate) fn reclaim_receipted(&mut self) -> usize {
        let grants = self.grants.as_mut().expect("a standalone cell's grants");
        let mut reclaimed = 0;
        for pos in grants.writer.as_mut().expect("a standalone writer").positions() {
            if let GrantSlot::Retiring(id) = grants.directory.slot(pos)
                && grants.receipts.receipt(pos) == id
            {
                grants.writer.as_mut().expect("a standalone writer").vacate(pos);
                reclaimed += 1;
            }
        }
        reclaimed
    }

    /// The `at`-th Live owner in id order.
    pub(crate) fn nth(&self, at: usize) -> &TierNs<F> {
        self.live().nth(at).expect("a Live owner at that index")
    }

    /// [`nth`](Self::nth), mutably.
    pub(crate) fn nth_mut(&mut self, at: usize) -> &mut TierNs<F> {
        let pos = *self.live.get(at).expect("a Live owner at that index");
        live_at_mut(&mut self.positions, pos).expect("a Live owner at that index")
    }

    /// Every Live owner, mutably, in position order.
    pub(crate) fn live_mut(&mut self) -> impl Iterator<Item = &mut TierNs<F>> {
        self.positions.iter_mut().filter_map(|position| match position {
            Position::Live(t) => Some(&mut **t),
            Position::Vacant { .. } | Position::Draining { .. } => None,
        })
    }

    /// Draining owners, and those of them still waiting on a round.
    pub(crate) fn draining(&self) -> (usize, usize) {
        let mut counts = (0, 0);
        for position in &self.positions {
            if let Position::Draining { phase, .. } = position {
                counts.0 += 1;
                counts.1 += usize::from(*phase == DrainPhase::Round);
            }
        }
        counts
    }

    /// This cell's receipt at the position the directory names for `ns`'s
    /// last grant, if any.
    pub(crate) fn receipt_for(&self, pos_index: usize) -> u32 {
        let grants = self.grants.as_ref().expect("a standalone cell's grants");
        let writer = grants.writer.as_ref().expect("a standalone writer");
        let pos = writer.positions().nth(pos_index).expect("a position");
        grants.receipts.receipt(pos)
    }
}

impl<F: SegmentFs + Clone> TierNs<F> {
    /// The files and the pipeline that a boot recovered, in the place of this
    /// life's.
    pub(crate) fn adopt(&mut self, flush: TierFlush<F>, files: Vec<(u32, F::File)>) {
        self.flush = flush;
        self.flush.set_drive(TierDrive::Reactor);
        self.files = files;
    }
}

fn spec() -> TierSpec {
    TierSpec::for_budget(64 << 20)
}

/// A cell's cap census for a tier cell under test.
fn census() -> Rc<CapCensus> {
    CapCensus::new(inf_foundation::CellId(0)).0
}

/// A task class room no test's MAINTAIN exhausts.
const ROOMY: u32 = 64;

/// No durable plane: MAINTAIN ticks no reclaim mark.
const NO_DURABLE: Option<&crate::durable::DurableCell<SimDisk>> = None;

/// The op index has 8 token bits, so a wider index is refused, never
/// masked. Pre-fix `round_slot(1, 256)` was `(1 << 8) | 0x100` — lane 1's op
/// 0 — a second op carrying the same completion token.
#[test]
#[should_panic(expected = "round op index is 8-bit")]
fn round_slot_refuses_an_aliasing_index() {
    assert_ne!(round_slot(1, 0), round_slot(1, 256));
}

/// A grant position's lane carries its round sequence to the position's
/// next owner, so a stale completion of the dropped one stays unroutable:
/// a namespace installed, its round sequence moved, dropped and drained,
/// then the namespace granted the same position next starts above it.
#[test]
fn a_position_carries_its_round_sequence_to_its_next_owner() {
    let mut cell = TierCell::standalone(MemFs::new(), 0, PathBuf::from("/shard-0"), census());
    cell.create_ns(NsId(16), &spec());
    let lane = cell.nth(0).lane();
    cell.nth_mut(0).round_seq = 7;
    cell.drop_ns(NsId(16));
    assert_eq!(cell.live_count(), 0, "dropped");
    let units = cell.retire_walk(Nanos(0), |_| true, |_| true);
    assert_eq!(units, 2, "no file to retire: the round's flip and the terminal step");
    assert_eq!(cell.retire_gauges().jobs_out, 0, "no file went out");
    assert_eq!(cell.draining(), (0, 0), "no round out: drained in one MAINTAIN");
    assert_eq!(cell.receipt_for(lane as usize), 16, "the receipt names the dropped id");
    assert_eq!(cell.reclaim_receipted(), 1, "the writer returns the position");
    cell.create_ns(NsId(17), &spec());
    assert_eq!(cell.nth(0).lane(), lane, "the next grant takes the same position");
    assert_eq!(cell.nth(0).round_seq, 7, "the round sequence continues past the last owner's");
}

/// Namespaces are kept ascending by id whatever order they are created
/// in: the turn's rotation is the vector's order.
#[test]
fn namespaces_are_kept_in_id_order() {
    let mut cell = TierCell::standalone(MemFs::new(), 0, PathBuf::from("/shard-0"), census());
    for id in [40, 16, 32, 17] {
        cell.create_ns(NsId(id), &spec());
    }
    let ids: Vec<u32> = cell.live().map(|t| t.ns.0).collect();
    assert_eq!(ids, vec![16, 17, 32, 40]);
    assert_eq!(cell.rotation_start(None), 0);
    assert_eq!(cell.rotation_start(Some(NsId(17))), 2, "the first id above 17");
    assert_eq!(cell.rotation_start(Some(NsId(20))), 2, "a dropped id is passed in the order");
    assert_eq!(cell.rotation_start(Some(NsId(40))), 0, "wrapping past the last");
}

/// A tiered keyspace on `NsId(16)` filled past its demotion threshold
/// and sealed `seal_steps` times, nothing staged. Seal marks sit at
/// page boundaries and the demotion slice is one 4 KiB page, so each
/// step — one flush cut — is one page's records, about 4 KiB.
fn sealed_backlog(seal_steps: u32) -> Keyspace {
    let cell_census = census();
    const PAGE: u64 = 4 << 10;
    let demote = DemotionConfig::for_budget(1 << 20, PAGE);
    let reserve_bytes = demote.ring_reserve_bytes().expect("valid budget");
    let space = AddressSpaceConfig {
        reserve_bytes,
        page_bytes: PAGE as usize,
        life_origin: LogicalAddr::ZERO,
    };
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    assert!(ks.materialize_tiered(NsId(16), space, demote, 2048, &cell_census).is_ok());
    let table = ks.tiered_store_mut(NsId(16)).expect("materialized");
    let hasher = KeyHasher::default();
    let mut index = 0u32;
    let mut sealed = 0;
    while sealed < seal_steps {
        let key = format!("round:{index:06}").into_bytes();
        table.insert(&key, &[0x5A; 200], hasher.hash(&key)).expect("fits the window");
        index += 1;
        assert!(index < 100_000, "the fill reaches the demotion threshold");
        if table.demote_due() && table.seal_slice() > 0 {
            sealed += 1;
        }
    }
    ks
}

/// Materializes `ns` on `ks` with a `budget`-byte window of 4 KiB pages
/// and seals at least `sealed_bytes` behind the ro-boundary, one seal
/// step per page, nothing staged: 200 B values under 12 B keys. Returns
/// every inserted record's address in insertion order.
fn sealed_backlog_on(
    ks: &mut Keyspace,
    ns: NsId,
    budget: u64,
    sealed_bytes: u64,
) -> Vec<LogicalAddr> {
    let cell_census = census();
    const PAGE: u64 = 4 << 10;
    let demote = DemotionConfig::for_budget(budget, PAGE);
    let reserve_bytes = demote.ring_reserve_bytes().expect("valid budget");
    let space = AddressSpaceConfig {
        reserve_bytes,
        page_bytes: PAGE as usize,
        life_origin: LogicalAddr::ZERO,
    };
    assert!(ks.materialize_tiered(ns, space, demote, 65_536, &cell_census).is_ok());
    fill_sealed(ks.tiered_store_mut(ns).expect("materialized"), sealed_bytes)
}

/// Inserts 200 B values under 12 B keys into `table` and seals as it
/// goes until at least `sealed_bytes` lie behind the ro-boundary; returns
/// every inserted record's address in insertion order.
fn fill_sealed(table: &mut inf_store::TieredTable, sealed_bytes: u64) -> Vec<LogicalAddr> {
    let hasher = KeyHasher::default();
    let mut addrs = Vec::new();
    let mut sealed = 0u64;
    while sealed < sealed_bytes {
        let key = format!("round:{:06}", addrs.len()).into_bytes();
        let addr = table.insert(&key, &[0x5A; 200], hasher.hash(&key)).expect("fits");
        addrs.push(addr);
        assert!(addrs.len() < 1_000_000, "the fill reaches the demotion threshold");
        if table.demote_due() {
            sealed += table.seal_slice();
        }
    }
    addrs
}

/// Registers `name` on `ks` as a durable tiered namespace of `id` with
/// `tier` (the registry entry, so the namespace can later be dropped by
/// name) and materializes its table on 1 MiB
/// commit pages.
fn register_tiered(ks: &mut Keyspace, id: NsId, name: &[u8], tier: TierSpec) {
    let cell_census = census();
    let spec = inf_store::NsSpec {
        id,
        name: name.to_vec(),
        mode: inf_store::NsMode::Durable,
        fsync: None,
        policy: None,
        maxmemory: None,
        tier: Some(tier),
        path_entries_max: None,
    };
    ks.ns_create(spec, &cell_census).expect("a fresh tiered namespace");
}

/// A spec whose rounds are 8 MiB (ten writes, three barriers) and whose
/// first seal comes early: a 16 MiB budget, a tenth of it mutable.
fn eight_mib_rounds() -> TierSpec {
    TierSpec {
        mutable_permille: 100,
        maintain_slice_bytes: 8 << 20,
        ..TierSpec::for_budget(16 << 20)
    }
}

/// The tier class's budget as the plane wires it: a real
/// `DeviceBudget`, offered each group at its exact size.
struct BudgetAdmission(DeviceBudget);

impl FlushAdmission for BudgetAdmission {
    fn admit(&mut self, bytes: u64, ops: u64) -> Issue {
        self.0.offer(IoClass::TierFlush, bytes, ops)
    }
}

/// Admission with no durable plane: every offer `Now`, nothing metered.
struct NoBudget;

impl FlushAdmission for NoBudget {
    fn admit(&mut self, _bytes: u64, _ops: u64) -> Issue {
        Issue::Now
    }
}

/// Records every offer made through it, then asks `inner`.
struct Recording<A: FlushAdmission> {
    inner: A,
    offers: Vec<(u64, u64)>,
}

impl<A: FlushAdmission> FlushAdmission for Recording<A> {
    fn admit(&mut self, bytes: u64, ops: u64) -> Issue {
        self.offers.push((bytes, ops));
        self.inner.admit(bytes, ops)
    }
}

/// Answers each offer from a script: `Now` where the script says so.
struct Scripted<S: FnMut(usize) -> bool> {
    grant: S,
    offers: usize,
}

impl<S: FnMut(usize) -> bool> FlushAdmission for Scripted<S> {
    fn admit(&mut self, _bytes: u64, _ops: u64) -> Issue {
        let index = self.offers;
        self.offers += 1;
        if (self.grant)(index) { Issue::Now } else { Issue::NotThisSlice }
    }
}

/// A device budget over `model`'s share at `cells`, with the tier
/// class's declared slice (one group's bytes, the token op bound), as
/// the durable cell builds it.
fn plane_budget(model: DeviceModel, cells: u16) -> BudgetAdmission {
    let mut slices = [ClassSlice { bytes: 0, ops: 0 }; IoClass::COUNT];
    slices[IoClass::TierFlush.index()] =
        ClassSlice { bytes: TIER_GROUP_BYTES_MAX, ops: TIER_ROUND_MAX_OPS };
    BudgetAdmission(DeviceBudget::new(model.share(cells), slices, 2, Nanos(0)))
}

/// The reference-shape model of the binary's budget tests.
fn reference_model() -> DeviceModel {
    DeviceModel {
        write_bytes_per_s: 40_000_000,
        write_ops_per_s: 40_000,
        read_bytes_per_s: 40_000_000,
        read_ops_per_s: 40_000,
    }
}

/// One MAINTAIN's tier pass on `cell`: every round advanced on its
/// completions, then the cell's turn. Returns the ops pushed.
/// Advances every Live owner's round on the completions recorded.
fn advance_all<F: SegmentFs + Clone>(cell: &mut TierCell<F>, ks: &mut Keyspace, now_us: u64) {
    let mut stats = std::mem::take(&mut cell.flush_stats);
    for t in cell.live_mut() {
        let table = ks.tiered_store_mut(t.ns).expect("materialized");
        advance_round(table, t, &mut stats, now_us).expect("no barrier failed");
    }
    cell.flush_stats = stats;
}

fn pass(
    cell: &mut TierCell<SimDisk>,
    ks: &mut Keyspace,
    now_us: u64,
    admission: &mut impl FlushAdmission,
) -> Vec<IoOp> {
    advance_all(cell, ks, now_us);
    let mut ops = Vec::new();
    cell.turn(ks, now_us, &mut ops, admission).expect("the plan is not refused");
    ops
}

/// Executes `ops` on the cell's sim disk as the driver would and feeds
/// each completion back: a write lands whole, a barrier flushes; the op
/// at `fail` (an index into `ops`) fails with `EIO` and lands nothing.
/// Returns the device bytes the disk was handed, attempts included.
fn complete_ops_failing(cell: &mut TierCell<SimDisk>, ops: Vec<IoOp>, fail: Option<usize>) -> u64 {
    complete_ops_refusing(cell, ops, |at| (fail == Some(at)).then_some(EIO))
}

/// Completes `ops`, each write at the errno `refused` answers for its place.
fn complete_ops_refusing(
    cell: &mut TierCell<SimDisk>,
    ops: Vec<IoOp>,
    refused: impl Fn(usize) -> Option<i32>,
) -> u64 {
    let disk = cell.fs.clone();
    let mut bytes = 0u64;
    for (at, op) in ops.into_iter().enumerate() {
        match op {
            IoOp::LogWrite { fd, offset, token, data: _, barrier: _ } => {
                let lane = token.slot() >> 8;
                let index = (token.slot() & 0xFF) as usize;
                let t = cell.live().find(|t| t.lane() == lane).expect("lane");
                let view = t.flush.round_op(index);
                bytes += view.bytes().len() as u64;
                if let Some(errno) = refused(at) {
                    cell.on_flush_completion(token, Some(errno));
                    continue;
                }
                disk.driver_write_at(fd, offset, view.bytes()).expect("sim write");
                cell.on_flush_completion(token, None);
            }
            IoOp::Fdatasync { fd, token } => {
                disk.driver_fdatasync(fd).expect("sim barrier");
                cell.on_flush_completion(token, None);
            }
            IoOp::DirSync { fd, token } => {
                disk.driver_sync_directory(fd).expect("sim barrier");
                cell.on_flush_completion(token, None);
            }
            IoOp::AcceptArm { .. }
            | IoOp::RecvArm { .. }
            | IoOp::RecvDisarm { .. }
            | IoOp::Send { .. }
            | IoOp::Close { .. }
            | IoOp::TierRead { .. }
            | IoOp::TierOpen { .. }
            | IoOp::TierCreate { .. } => {
                panic!("a flush round pushes writes and barriers only")
            }
        }
    }
    bytes
}

fn complete_ops(cell: &mut TierCell<SimDisk>, ops: Vec<IoOp>) -> u64 {
    complete_ops_failing(cell, ops, None)
}

impl TierCell<SimDisk> {
    /// Flushes everything sealed, completing each pass's ops on the disk.
    pub(crate) fn flush_sealed(&mut self, ks: &mut Keyspace) {
        for _ in 0..64 {
            let ops = pass(self, ks, 0, &mut NoBudget);
            let idle = ops.is_empty() && self.live().all(|t| t.round.is_none());
            complete_ops(self, ops);
            if idle {
                return;
            }
        }
        panic!("the flush did not settle in 64 passes");
    }
}

/// The token of an op a flush round pushed.
fn round_token(op: &IoOp) -> CompletionToken {
    match op {
        IoOp::LogWrite { token, .. }
        | IoOp::Fdatasync { token, .. }
        | IoOp::DirSync { token, .. } => *token,
        IoOp::AcceptArm { .. }
        | IoOp::RecvArm { .. }
        | IoOp::RecvDisarm { .. }
        | IoOp::Send { .. }
        | IoOp::Close { .. }
        | IoOp::TierRead { .. }
        | IoOp::TierOpen { .. }
        | IoOp::TierCreate { .. } => panic!("a flush round pushes writes and barriers only"),
    }
}

/// Whether an op a flush round pushed is one of its barriers.
fn is_barrier(op: &IoOp) -> bool {
    round_token(op).class() == TokenClass::TierFlushSync
}

/// The round op index an op's token carries.
fn op_index(op: &IoOp) -> usize {
    (round_token(op).slot() & 0xFF) as usize
}

/// The lane of each op pushed, in order.
fn lanes_of(ops: &[IoOp]) -> Vec<u32> {
    ops.iter().map(|op| round_token(op).slot() >> 8).collect()
}

/// Drives passes with the budget refilled every `pass_ns` until the
/// cell holds no round, completing each pass's ops; returns the device
/// bytes and ops handed to the disk. Panics past `passes_max`.
fn flush_to_idle(
    cell: &mut TierCell<SimDisk>,
    ks: &mut Keyspace,
    admission: &mut Recording<BudgetAdmission>,
    pass_ns: u64,
    passes_max: u64,
) -> (u64, u64) {
    let (mut device_bytes, mut device_ops) = (0u64, 0u64);
    for pass_index in 0..passes_max {
        admission.inner.0.refill(Nanos(pass_index * pass_ns));
        let ops = pass(cell, ks, pass_index * pass_ns / 1_000, admission);
        device_ops += ops.len() as u64;
        device_bytes += complete_ops(cell, ops);
        if cell.live().all(|t| t.round.is_none()) && pass_index > 0 {
            return (device_bytes, device_ops);
        }
    }
    panic!("the rounds did not complete in {passes_max} passes");
}

/// Every tier offer is at most one group's bytes and ops, so at most the
/// class cap, and a staged round of 8 MiB (nine batch windows) issues in
/// groups, never as one burst: the budget never reads an unattainable
/// offer, and what it spent is what the disk was handed (ADR-0178 D3's
/// tier row; the oracle's equality at this tier).
#[test]
fn a_round_above_the_class_cap_issues_in_groups_of_at_most_the_cap() {
    const SLICE: u64 = 8 << 20;
    let mut cell = TierCell::standalone(SimDisk::new(), 0, PathBuf::from("/shard-0"), census());
    cell.create_ns(NsId(16), &TierSpec { maintain_slice_bytes: SLICE, ..spec() });
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    sealed_backlog_on(&mut ks, NsId(16), 16 << 20, SLICE);
    let mut admission = Recording { inner: plane_budget(reference_model(), 2), offers: Vec::new() };
    let cap = admission.inner.0.cap(IoClass::TierFlush);
    let (device_bytes, device_ops) =
        flush_to_idle(&mut cell, &mut ks, &mut admission, 10_000_000, 1_000);
    let t = cell.nth(0);
    assert!(cell.flush_stats.rounds >= 1, "engagement: the round completed");
    assert!(t.flush.sealed().is_empty() || t.flush.active().is_some());
    assert!(
        admission.offers.len() >= 9,
        "engagement: nine batch windows among {} offers",
        admission.offers.len()
    );
    for &(bytes, ops) in &admission.offers {
        assert!(bytes <= TIER_GROUP_BYTES_MAX, "an offer of {bytes} B is at most one group");
        assert!(ops <= TIER_GROUP_OPS_MAX as u64, "an offer of {ops} ops is at most one group");
        assert!(bytes <= cap.bytes && ops <= cap.ops, "an offer is at most the class cap");
    }
    let counters = admission.inner.0.counters(IoClass::TierFlush);
    assert_eq!(counters.unattainable, 0, "no tier offer is above the class cap");
    assert_eq!(counters.overrun_bytes, 0);
    assert_eq!(counters.spent_bytes, device_bytes, "spent is what the disk was handed");
    assert_eq!(counters.spent_ops, device_ops);
    assert!(counters.deferrals >= 1, "engagement: the class refilled between groups");
}

/// Two namespaces on one cell over a real budget whose refill per pass
/// is below one 64 KiB slice: the first has a sustained backlog, the
/// second one page. Under the turn the second's ready group is issued
/// within `n × T_c` of its first offer, the bound computed from the
/// model's share (`T_c = (B + 3) / r_c + 2Δ`, `r_c` the class's floor
/// share, `Δ` the pass interval), while the first's group was refused
/// beside it (the engagement the index-order visit of the design's DV-1
/// never gave).
#[test]
fn a_second_namespace_is_granted_within_its_bound_beside_a_backlog() {
    const SLICE: u64 = 64 << 10;
    const PASS_NS: u64 = 10_000_000;
    let mut cell = TierCell::standalone(SimDisk::new(), 0, PathBuf::from("/shard-0"), census());
    let spec = TierSpec { maintain_slice_bytes: SLICE, ..spec() };
    cell.create_ns(NsId(16), &spec);
    cell.create_ns(NsId(17), &spec);
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    sealed_backlog_on(&mut ks, NsId(16), 16 << 20, 6 << 20);
    sealed_backlog_on(&mut ks, NsId(17), 1 << 20, 4 << 10);
    let model = DeviceModel {
        write_bytes_per_s: 2_000_000,
        write_ops_per_s: 100_000,
        read_bytes_per_s: 2_000_000,
        read_ops_per_s: 100_000,
    };
    let mut admission = plane_budget(model, 1);
    // The boot credit (the class holds its cap at boot) is spent as a
    // prior round's: both namespaces start from an empty credit.
    let cap = admission.0.cap(IoClass::TierFlush);
    assert!(matches!(admission.0.offer(IoClass::TierFlush, cap.bytes, 1), Issue::Now));
    // n × T_c on the byte axis, in passes: r_c = share × 4 / (8 × 10).
    let share = model.share(1).write_bytes_per_s;
    let r_c = share * 4 / 80;
    let t_c_ns = (SLICE + 3) * 1_000_000_000 / r_c + 2 * PASS_NS;
    let bound_passes = 2 * t_c_ns / PASS_NS;
    let second_lane = cell.nth(1).lane();
    let mut first_offer_pass: Option<u64> = None;
    for pass_index in 0..(bound_passes * 3) {
        admission.0.refill(Nanos(pass_index * PASS_NS));
        let ops = pass(&mut cell, &mut ks, pass_index * PASS_NS / 1_000, &mut admission);
        if first_offer_pass.is_none() && cell.nth(1).round.is_some() {
            first_offer_pass = Some(pass_index);
        }
        if lanes_of(&ops).contains(&second_lane) {
            let first = first_offer_pass.expect("offered before granted");
            let stats = &cell.flush_stats;
            assert!(stats.turn_waits >= 1, "engagement: a group was refused");
            assert!(stats.turn_contended >= 1, "engagement: both namespaces were ready in a pass");
            assert!(
                pass_index - first <= bound_passes,
                "the second namespace waited {} passes, past n × T_c = {bound_passes}",
                pass_index - first
            );
            return;
        }
        complete_ops(&mut cell, ops);
    }
    panic!("the second namespace was never granted in {} passes", bound_passes * 3);
}

/// A cold read planned below the active file's readable length is
/// served while a later round's writes are held: its window lies inside
/// the bytes the file holds, so the driver fills it. Round 1 completes;
/// round 2 stages and its group is pushed but never completed (the staged
/// length moves, nothing is written); a record in the last three full
/// frames below the confirmable length is read through the plan.
#[test]
fn a_cold_read_below_the_confirmable_length_fills_its_window_while_a_round_is_held() {
    const SLICE: u64 = 64 << 10;
    let mut cell = TierCell::standalone(SimDisk::new(), 0, PathBuf::from("/shard-0"), census());
    cell.create_ns(
        NsId(16),
        &TierSpec { maintain_slice_bytes: SLICE, tier_io_mode: TierIoMode::Buffered, ..spec() },
    );
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    let addrs = sealed_backlog_on(&mut ks, NsId(16), 1 << 20, 160 << 10);
    let mut admission = NoBudget;
    // Round 1: plan and writes, then barriers, each completed; the third
    // turn completes round 1 and, in the same turn, plans round 2 and
    // pushes its first group, which is held: nothing of it is written.
    for _ in 0..2 {
        let ops = pass(&mut cell, &mut ks, 0, &mut admission);
        complete_ops(&mut cell, ops);
    }
    let held = pass(&mut cell, &mut ks, 0, &mut admission);
    let t = cell.nth(0);
    assert_eq!(cell.flush_stats.rounds, 1, "engagement: round 1 completed");
    let (_, base, data_len2, durable_len, _) = t.flush.active().expect("an active file");
    assert!(durable_len > 0, "engagement: round 1 is durable");
    assert!(
        data_len2 > durable_len && !held.is_empty(),
        "engagement: round 2's writes are held ({} ops; staged {data_len2} B, durable \
         {durable_len} B)",
        held.len()
    );
    let data = inf_log::TIER_FRAME_DATA as u64;
    let confirmable = durable_len / data * data;
    let frames_written = durable_len.div_ceil(data);
    // The record: starts in the last three full frames below the
    // confirmable length and ends inside it.
    let base_raw = base.to_raw();
    let frames_confirmable = confirmable / data;
    let table = ks.tiered_store(NsId(16)).expect("materialized");
    let (addr, len) = addrs
        .iter()
        .rev()
        .map(|&addr| (addr, table.record(addr).encoded_len as u64))
        .find(|&(addr, len)| {
            let start = addr.to_raw() - base_raw;
            start / data + 3 >= frames_confirmable && start + len <= confirmable
        })
        .expect("a record in the last three full frames");
    let first_frame = (addr.to_raw() - base_raw) / data;
    let (fd, _, offset, frames, _) = t.plan_cold_read(addr, len as usize).expect("planned");
    let mut buf = vec![0u8; frames as usize * TIER_FRAME_BYTES];
    let offset = FileOffset::new(offset).expect("a file offset");
    let n = cell.fs.driver_read_at(fd, offset, &mut buf).expect("sim read");
    assert_eq!(
        n,
        buf.len(),
        "the window is filled: a read of a record in frame {first_frame}, below the confirmable \
         length ({confirmable} B, {frames_confirmable} frames), planned {frames} frames while \
         the file holds {frames_written} written frames and {} staged",
        data_len2.div_ceil(data)
    );
}

/// The budget's tier spend is the device bytes and ops the disk was
/// handed, retries and barriers included: a write that fails is unsent
/// again once every sent op is terminal, its retry group is offered and
/// charged like any group, and both attempts count.
#[test]
fn a_retry_group_is_offered_and_charged_like_any_group() {
    let mut cell = TierCell::standalone(SimDisk::new(), 0, PathBuf::from("/shard-0"), census());
    cell.create_ns(NsId(16), &TierSpec { maintain_slice_bytes: 64 << 10, ..spec() });
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    sealed_backlog_on(&mut ks, NsId(16), 1 << 20, 64 << 10);
    let mut admission = Recording { inner: plane_budget(reference_model(), 1), offers: Vec::new() };
    // The first group: the header, the 16-frame batch and the tail frame
    // of a 64 KiB round, one offer. The batch write fails.
    let first = pass(&mut cell, &mut ks, 0, &mut admission);
    assert!(first.len() >= 3, "engagement: the first group holds several writes");
    assert_eq!(admission.offers.len(), 1, "one group, one offer");
    let mut pushed_ops = first.len() as u64;
    let mut device_bytes = complete_ops_failing(&mut cell, first, Some(1));
    for pass_index in 1..200u64 {
        admission.inner.0.refill(Nanos(pass_index * 10_000_000));
        let ops = pass(&mut cell, &mut ks, pass_index * 10_000, &mut admission);
        pushed_ops += ops.len() as u64;
        device_bytes += complete_ops(&mut cell, ops);
        if cell.nth(0).round.is_none() {
            break;
        }
    }
    assert!(cell.nth(0).round.is_none(), "the round completed");
    assert_eq!(cell.flush_stats.write_retries, 1, "engagement: one retry");
    let retry_offer = admission.offers[1];
    assert_eq!(retry_offer.1, 1, "the retry group is the one failed write: {retry_offer:?}");
    let counters = admission.inner.0.counters(IoClass::TierFlush);
    assert_eq!(counters.spent_bytes, device_bytes, "spent counts both attempts' device bytes");
    assert_eq!(counters.spent_ops, pushed_ops, "spent counts every attempt's ops");
    let offered_ops: u64 = admission.offers.iter().map(|o| o.1).sum();
    assert_eq!(offered_ops, pushed_ops, "every pushed op was offered");
}

/// No barrier is offered while a write of its round is in flight (ADR-0178
/// T4): the device could end the sync before the write, and a power cut
/// would take bytes of a file the next checkpoint names.
#[test]
fn a_rounds_barriers_wait_for_its_last_write() {
    let mut cell = TierCell::standalone(SimDisk::new(), 0, PathBuf::from("/shard-0"), census());
    cell.create_ns(NsId(16), &TierSpec { maintain_slice_bytes: 64 << 10, ..spec() });
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    sealed_backlog_on(&mut ks, NsId(16), 1 << 20, 64 << 10);
    let first = pass(&mut cell, &mut ks, 0, &mut NoBudget);
    let writes = cell.nth(0).flush.round_write_count();
    assert_eq!(first.len(), writes, "engagement: the round's writes are all sent");
    let (held, landed): (Vec<IoOp>, Vec<IoOp>) =
        first.into_iter().partition(|op| op_index(op) == writes - 1);
    assert!(!landed.is_empty(), "engagement: some writes land before the held one");
    complete_ops(&mut cell, landed);
    for now_us in 1..4 {
        let early = pass(&mut cell, &mut ks, now_us, &mut NoBudget);
        assert!(early.is_empty(), "a barrier is offered with a write of its round in flight");
    }
    complete_ops(&mut cell, held);
    let barriers = pass(&mut cell, &mut ks, 4, &mut NoBudget);
    assert!(!barriers.is_empty(), "the barriers follow the last write");
    assert!(barriers.iter().all(is_barrier), "and nothing else does");
}

/// A plan refused at its file's creation stages nothing (ADR-0155 D2,
/// the record's before-state): the turn issues no op, no round opens, the
/// active file stays as it was with its id unspent, the error is not
/// fatal, and the namespace plans again at its next turn. (Before the
/// plan, the stage kept and issued the part it staged ahead of the
/// refused creation.)
#[test]
fn a_refused_plan_stages_nothing_and_plans_again_next_turn() {
    let cell_census = census();
    let mut cell =
        TierCell::standalone(SimDisk::new(), 0, PathBuf::from("/shard-0"), Rc::clone(&cell_census));
    cell.create_ns(NsId(16), &TierSpec { maintain_slice_bytes: 6 << 10, ..spec() });
    let config = flush_config(&cell, 4 << 10, 6 << 10);
    let fs = cell.fs.clone();
    let t = cell.nth_mut(0);
    t.flush = TierFlush::new(fs, config, 0, &cell_census);
    t.flush.set_drive(TierDrive::Reactor);
    let mut ks = sealed_backlog(3);
    let mut admission = Recording { inner: plane_budget(reference_model(), 1), offers: Vec::new() };
    // The first plan opens two directory holds for file A; the third, the
    // rotation's next file's, is refused.
    inf_foundation::fault::arm(inf_log::fault::TIER_DIR_OPEN_FAIL, FaultSpec::Nth(3));
    let mut refused = None;
    for turn in 0..64u64 {
        advance_all(&mut cell, &mut ks, turn);
        let mut ops = Vec::new();
        match cell.turn(&mut ks, turn, &mut ops, &mut admission) {
            Ok(_) => {
                complete_ops(&mut cell, ops);
            }
            Err(err) => {
                assert!(ops.is_empty(), "a refused plan issues nothing");
                refused = Some(err);
                break;
            }
        }
    }
    inf_foundation::fault::disarm_all();
    let err = refused.expect("the rotation's creation is refused");
    assert!(!err.is_fatal(), "a refused creation retries next turn: {err}");
    let t = cell.nth(0);
    assert!(t.round.is_none(), "no round opened");
    assert!(!t.flush.round_active(), "nothing staged");
    assert_eq!(t.flush.active().map(|a| a.0), Some(0), "file A stays active");
    assert_eq!(t.flush.next_file_id(), 1, "B's id is not spent");
    let ops = pass(&mut cell, &mut ks, 100, &mut admission);
    assert!(!ops.is_empty(), "the next turn plans again and issues");
    assert_eq!(cell.nth(0).flush.next_file_id(), 2, "B is created");
}

/// The pipeline `create_ns` builds for `NsId(16)` on `cell`, at a file
/// capacity of `file_capacity` data bytes and `slice_bytes`.
fn flush_config(cell: &TierCell<SimDisk>, file_capacity: u64, slice_bytes: u64) -> TierFlushConfig {
    flush_config_of(cell, NsId(16), file_capacity, slice_bytes)
}

/// [`flush_config`] for the namespace `ns`.
fn flush_config_of(
    cell: &TierCell<SimDisk>,
    ns: NsId,
    file_capacity: u64,
    slice_bytes: u64,
) -> TierFlushConfig {
    TierFlushConfig {
        shard_dir: cell.shard_dir.join(format!("ns-{}", ns.0)),
        cell: cell.cell,
        ns,
        mode: spec().tier_io_mode,
        file_capacity,
        slice_bytes,
        record_len_max: spec().record_len_max().bytes(),
    }
}

/// The room's fixture (ADR-0177 D2): namespaces 16 and 17 on a `SimDisk`
/// cell, each on a 4 KiB-capacity pipeline, flushed to sealed cold files and
/// released, each sealed file a compaction candidate (`dead_ratio_pct` 0).
/// No durable plane: the room is a local count, what the plane's room reads
/// of a class's free slots.
fn compaction_fixture() -> (Standalone<SimDisk>, Keyspace) {
    let cell_census = census();
    let mut cell =
        TierCell::standalone(SimDisk::new(), 0, PathBuf::from("/shard-0"), Rc::clone(&cell_census));
    let tier = TierSpec { maintain_slice_bytes: 6 << 10, ..spec() };
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    for (at, ns) in [NsId(16), NsId(17)].into_iter().enumerate() {
        cell.create_ns(ns, &tier);
        let config = flush_config_of(&cell, ns, 4 << 10, 6 << 10);
        let fs = cell.fs.clone();
        let t = cell.nth_mut(at);
        t.flush = TierFlush::new(fs, config, 0, &cell_census);
        t.flush.set_drive(TierDrive::Reactor);
        sealed_backlog_on(&mut ks, ns, 1 << 20, 12 << 10);
    }
    for turn in 0..256u64 {
        let ops = pass(&mut cell, &mut ks, turn, &mut NoBudget);
        let idle = ops.is_empty() && cell.live().all(|t| t.round.is_none());
        complete_ops(&mut cell, ops);
        if idle {
            break;
        }
    }
    for ns in [NsId(16), NsId(17)] {
        let table = ks.tiered_store_mut(ns).expect("materialized");
        while table.release_slice() > 0 {}
        let config = table.compaction_config();
        table.set_compaction_config(inf_store::CompactionConfig { dead_ratio_pct: 0, ..config });
    }
    assert!(cell.live().all(|t| !t.flush.sealed().is_empty()), "each namespace sealed a file");
    (cell, ks)
}

/// The namespaces a pass's compaction reads name, in order.
fn read_namespaces(pass: &TierPass) -> Vec<NsId> {
    pass.reads.iter().map(|read| read.ns).collect()
}

/// A compaction read is taken only by spending a slot of its pass's room, and
/// a namespace the room cannot serve is counted once and left unmarked
/// (ADR-0177 D2): with one `compact` slot the pass takes 16's read, paces 17
/// — counted once, nothing marked in flight — and spends the room.
/// Control: with two slots both read and nothing is counted. Taking a read
/// before asking the room marks 17 in flight with no slot for its task.
#[test]
fn a_full_compact_room_paces_and_marks_nothing() {
    let (mut cell, mut ks) = compaction_fixture();
    let waits = Cell::new(0);
    let mut room = TaskRoom::new(2, &waits);
    let pass = cell.maintain_pass(&mut ks, NO_DURABLE, false, 0, &mut room);
    assert_eq!(
        read_namespaces(&pass),
        [NsId(16), NsId(17)],
        "VACUOUS: both namespaces answer a compaction read with room"
    );
    assert_eq!((waits.get(), room.left()), (0, 0), "control: room for both, nothing paced");

    let (mut cell, mut ks) = compaction_fixture();
    let waits = Cell::new(0);
    let mut room = TaskRoom::new(1, &waits);
    let pass = cell.maintain_pass(&mut ks, NO_DURABLE, false, 0, &mut room);
    assert!(
        !cell.nth(1).compact_inflight,
        "compact-mark-without-slot: namespace 17 is marked in flight and no slot was spent for it"
    );
    assert_eq!(read_namespaces(&pass), [NsId(16)], "one read, 16's");
    assert_eq!(waits.get(), 1, "the paced namespace is counted once");
    assert_eq!(room.left(), 0, "the read spent the room");
}

/// Compaction takes one file past the disk budget where nothing of the table
/// waits for a landing (ADR-0063 D3), and a file that a landing retired waits
/// till its unlink is done: on the retirement list, then out as a job. Its
/// bytes are in the namespace's usage all that time, and named by no file.
#[test]
fn a_file_whose_unlink_is_out_holds_the_copy_past_the_budget() {
    let (mut cell, mut ks) = compaction_fixture();
    let path = cell.nth(0).dir.join("retired");
    drop(cell.fs.create_tier(&path, TierIoMode::Buffered).expect("a tier file"));
    let space = ks.tiered_store(NsId(16)).expect("materialized").space();
    let unflushed = space.tail().to_raw() - space.flushed().to_raw();
    let full = cell.nth(0).tier_file_bytes().used + unflushed;
    ks.tiered_store_mut(NsId(16)).expect("materialized").set_disk_budget(full);
    let base = LogicalAddr::ZERO;
    let reason = inf_log::SealReason::Capacity;
    cell.retire_for_test(0, TierFileMeta { id: 999, base, data_len: 1 << 10, reason, path });
    let reads = |cell: &mut Standalone<SimDisk>, ks: &mut Keyspace| {
        let waits = Cell::new(0);
        let mut room = TaskRoom::new(ROOMY, &waits);
        cell.maintain_ns(ks, 0, NO_DURABLE, false, 0, &mut room).expect("MAINTAIN").1.is_some()
    };
    let waiting = cell.nth(0).tier_file_bytes().unlinking;
    assert!(waiting > 0 && !reads(&mut cell, &mut ks), "UNLINK OUT: a copy past the budget");
    for turn in 0..2 {
        cell.retire_walk(Nanos(turn), |_| true, |_| true);
    }
    assert_eq!((cell.retiring_at(0), cell.retire_gauges().jobs_out), (0, 1), "VACUOUS: no job");
    assert_eq!(cell.nth(0).tier_file_bytes().unlinking, waiting);
    assert!(!reads(&mut cell, &mut ks), "UNLINK OUT: a copy past the budget beside a job");
    let table = ks.tiered_store(NsId(16)).expect("materialized");
    assert_eq!(table.disk_waiting_bytes(), waiting, "the owner sees what waits");
    cell.step_worker();
    cell.retire_walk(Nanos(2), |_| true, |_| true);
    assert_eq!(cell.nth(0).tier_file_bytes().unlinking, 0);
    assert!(reads(&mut cell, &mut ks), "its unlink done, one file is taken past the budget");
}

/// What the checkpoint's trigger reads is of every tiered table of the cell
/// (ADR-0236 A2.1, A2.2): one that is all live and refuses writes is owed
/// nothing, and hides nothing of its neighbour, whose emptied file is; a
/// refusal counts where it stands beside something owed. The files are the
/// most that one table holds.
#[test]
fn a_landing_owed_to_any_table_is_the_cells() {
    let (mut cell, mut ks) = compaction_fixture();
    let turn = |cell: &mut Standalone<SimDisk>, ks: &mut Keyspace| {
        let waits = Cell::new(0);
        let mut room = TaskRoom::new(0, &waits);
        for at in 0..2 {
            cell.maintain_ns(ks, at, NO_DURABLE, false, 0, &mut room).expect("MAINTAIN");
        }
        let need = cell.disk_need(ks);
        (need.owed.map(|owed| (owed.refused(), owed.reach_alone())), need)
    };
    let refuse = |ks: &mut Keyspace, ns: NsId| {
        let table = ks.tiered_store_mut(ns).expect("materialized");
        let hash = table.hash_key(b"refused");
        table.insert(b"refused", b"value", hash).expect_err("VACUOUS: let in at the budget");
    };
    for (at, ns) in [NsId(16), NsId(17)].into_iter().enumerate() {
        let table = ks.tiered_store_mut(ns).expect("materialized");
        let unflushed = table.space().tail().to_raw() - table.space().flushed().to_raw();
        table.set_disk_budget(cell.nth(at).tier_file_bytes().used + unflushed);
        table.set_compaction_config(inf_store::CompactionConfig::default());
        table.note_compaction_bytes(ns.0.into());
    }
    turn(&mut cell, &mut ks);
    refuse(&mut ks, NsId(16));
    let (owed, need) = turn(&mut cell, &mut ks);
    let files = cell.live().map(|t| t.flush.sealed().len()).max().expect("two tables");
    assert_eq!((owed, need.emptied, need.files), (None, 0, files), "both are all live");
    assert_eq!(need.copied, 16 + 17, "ONE TABLE: what was copied for either");

    // Every record of 17's sealed files dies.
    let sealed = cell.nth(1).flush.sealed().iter();
    let end = sealed.map(|file| file.base.to_raw() + file.data_len).max().expect("sealed");
    let table = ks.tiered_store_mut(NsId(17)).expect("materialized");
    let mut addrs = Vec::new();
    for index in 0u32.. {
        let key = format!("round:{index:06}").into_bytes();
        let hash = table.hash_key(&key);
        match table.lookup(&key, hash, &[]) {
            inf_store::TieredLookup::Ram(addr) | inf_store::TieredLookup::Cold(addr) => {
                addrs.push((hash, addr));
            }
            inf_store::TieredLookup::Miss => break,
        }
    }
    let len = addrs[1].1.to_raw() - addrs[0].1.to_raw();
    for &(hash, addr) in addrs.iter().filter(|(_, addr)| addr.to_raw() < end) {
        table.delete(hash, addr, usize::try_from(len).expect("fits"));
    }
    let (owed, need) = turn(&mut cell, &mut ks);
    assert_eq!(owed, Some((false, false)), "ONE TABLE: 17's emptied files are not the cell's");
    assert_eq!((need.emptied, need.files), (end, files));
    let waiting =
        [NsId(16), NsId(17)].map(|ns| ks.tiered_store(ns).expect("one").disk_waiting_bytes());
    assert!(waiting[1] == end && ks.tiering_disk_admission().waiting_bytes == waiting[0] + end);
    refuse(&mut ks, NsId(17));
    assert_eq!(turn(&mut cell, &mut ks).0, Some((true, false)));
}

/// An extent's file counts among the bytes that left the disk, once it is gone
/// (ADR-0236 A2.2).
#[test]
fn an_unlinked_extents_bytes_are_given_back() {
    let (mut cell, mut ks) = marks_fixture();
    let dir = cell.nth(0).dir.clone();
    cell.fs.create_dir_all(&dir.join("cold")).expect("the cold directory");
    let table = ks.tiered_store_mut(NsId(16)).expect("materialized");
    let id = table.allocate_extent_id().id();
    let value = [7; 9_000];
    let mode = TierIoMode::Buffered;
    let len = value.len() as u64;
    let mut writer = inf_log::ExtentWriter::create(&cell.fs, &dir, id, 0, NsId(16), len, mode)
        .expect("an extent file");
    writer.append_chunk(&value).expect("written");
    let sealed = writer.finish().expect("synced");
    let hash = table.hash_key(b"blob");
    let addr = table.insert_extent(b"blob", hash, &sealed).expect("room");
    let record = table.space().tail().to_raw() - addr.to_raw();
    table.delete(hash, addr, usize::try_from(record).expect("fits"));
    let geometry =
        inf_log::LogGeometry::with_staging(inf_log::StagingConfig::with_capacity(1 << 20))
            .expect("a 1 MiB ring");
    let mut ring = inf_log::StagingRing::new(geometry);
    let effect = inf_log::MutationEffect::Delete { ns: NsId(16), key: b"blob" };
    table.stage_wal(&mut ring, &effect).expect("room");
    let on_disk = inf_log::blob::extent_device_bytes(len);
    assert_eq!(table.extent_stats().disk_bytes, on_disk, "engagement: a dead extent stands");
    // A tick at the settled boundary holds no mark, and opens the epoch.
    let durable = HeldWatermark {
        staged: 0,
        class_of: |_, _| AckClass::Builder,
        boot: BootDurable::of_no_log(),
    };
    let waits = Cell::new(0);
    let mut room = TaskRoom::new(ROOMY, &waits);
    cell.maintain_ns(&mut ks, 0, Some(&durable), false, 1, &mut room).expect("maintain");
    let table = ks.tiered_store(NsId(16)).expect("materialized");
    assert_eq!(table.extent_stats().reclaimed, 1, "engagement: its file is unlinked");
    assert_eq!(cell.disk_need(&ks).given, on_disk);
}

/// Each pass starts at the namespace the last one paced first (ADR-0177
/// D2), so with one slot and each chain ended before the next pass the
/// reads alternate 16, 17, 16, every pass pacing the other.
#[test]
fn a_compact_room_rotates_by_id() {
    let (mut cell, mut ks) = compaction_fixture();
    let waits = Cell::new(0);
    let mut served = Vec::new();
    for _ in 0..3 {
        let mut room = TaskRoom::new(1, &waits);
        let pass = cell.maintain_pass(&mut ks, NO_DURABLE, false, 0, &mut room);
        let &[read] = pass.reads.as_slice() else {
            panic!("one read a pass: {:?}", pass.reads);
        };
        served.push(read.ns);
        cell.chain_back(read.pos, read.ns);
    }
    assert_eq!(served, [NsId(16), NsId(17), NsId(16)], "the paced namespace is served next");
    assert_eq!(waits.get(), 3, "each pass paced the other namespace");
}

/// A tiered table on `ks` for `ns` holding `tickets` unissued shadow
/// tickets (ADR-0093 D2's write): each key written, sealed, flushed and
/// released cold, then written again as the winner over its one cold twin.
fn shadow_tickets_on(ks: &mut Keyspace, ns: NsId, tickets: u32) {
    const PAGE: u64 = 4 << 10;
    let demote = DemotionConfig::for_budget(1 << 20, PAGE);
    let reserve_bytes = demote.ring_reserve_bytes().expect("valid budget");
    let space = AddressSpaceConfig {
        reserve_bytes,
        page_bytes: PAGE as usize,
        life_origin: LogicalAddr::ZERO,
    };
    assert!(ks.materialize_tiered(ns, space, demote, 2048, &census()).is_ok());
    let table = ks.tiered_store_mut(ns).expect("materialized");
    table.set_shadow_enabled(true);
    let hasher = KeyHasher::default();
    let keys: Vec<Vec<u8>> = (0..tickets).map(|i| format!("shadow:{i}").into_bytes()).collect();
    for key in &keys {
        table.insert(key, b"cold", hasher.hash(key)).expect("fits the window");
    }
    let tail = table.space().tail();
    table.space_mut().advance_ro_boundary(tail);
    table.space_mut().advance_flushed(tail);
    let ceiling = table.space().release_ceiling();
    table.space_mut().advance_head(LogicalAddr::from_raw(ceiling).expect("48-bit"));
    for key in &keys {
        let hash = hasher.hash(key);
        let inf_store::ShadowProbe::One(cold) = table.shadow_probe(key, hash) else {
            panic!("one exact cold candidate");
        };
        let record_len = inf_store::TieredTable::RECORD_HEADER_LEN + key.len() + 4;
        table.shadow_admit(hash, cold, record_len).expect("admitted");
        let winner = table.insert(key, b"warm", hash).expect("fits the window");
        table.register_shadow(hash, cold, winner);
    }
}

/// The reads one shadow pass hands over a room of `room` slots on a cell
/// whose namespace 16 holds `tickets` unissued tickets, and the namespaces
/// it paced.
fn one_shadow_pass(tickets: u32, room: u32) -> (usize, u64) {
    let mut cell = TierCell::standalone(SimDisk::new(), 0, PathBuf::from("/shard-0"), census());
    cell.create_ns(NsId(16), &spec());
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    shadow_tickets_on(&mut ks, NsId(16), tickets);
    let waits = Cell::new(0);
    let reads = cell.shadow_pass(&mut ks, &mut TaskRoom::new(room, &waits));
    (reads.len(), waits.get())
}

/// A namespace the room cannot serve is counted once a pass (ADR-0177 D2): a
/// table the room cut short with a read still owed is paced, once; a table
/// that stopped at its own bound of four reads in flight, or ran out of
/// tickets, is not.
#[test]
fn a_short_shadow_room_paces_its_namespace() {
    assert_eq!(one_shadow_pass(3, 2), (2, 1), "room 2: two reads, the third owed");
    assert_eq!(one_shadow_pass(3, 0), (0, 1), "room 0: no read, all three owed");
    assert_eq!(one_shadow_pass(3, 4), (3, 0), "room 4: every ticket read");
    assert_eq!(one_shadow_pass(6, 8), (4, 0), "control: the table's own bound is not counted");
}

/// Each pass starts at the namespace the last one paced first (ADR-0177
/// D2): with four slots a pass and three tickets a table, the first pass
/// reads 16's three and 17's one and paces 17; with the reads failed back,
/// the second starts at 17.
#[test]
fn a_shadow_room_rotates_by_id() {
    let mut cell = TierCell::standalone(SimDisk::new(), 0, PathBuf::from("/shard-0"), census());
    cell.create_ns(NsId(16), &spec());
    cell.create_ns(NsId(17), &spec());
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    shadow_tickets_on(&mut ks, NsId(16), 3);
    shadow_tickets_on(&mut ks, NsId(17), 3);
    let waits = Cell::new(0);
    let mut per_pass = Vec::new();
    for _ in 0..2 {
        let reads = cell.shadow_pass(&mut ks, &mut TaskRoom::new(4, &waits));
        let count = |ns: NsId| reads.iter().filter(|(of, _)| *of == ns).count();
        per_pass.push((count(NsId(16)), count(NsId(17))));
        for (ns, read) in reads {
            ks.tiered_store_mut(ns).expect("materialized").shadow_read_failed(read.ticket.cold);
        }
    }
    assert_eq!(per_pass, [(3, 1), (1, 3)], "the second pass starts at 17, which the first paced");
    assert_eq!(waits.get(), 2, "each pass paced one namespace");
}

/// The turn's two rules (T3): a refused group makes its namespace the
/// holder and ends the pass — no later namespace offers — and the holder
/// is visited first on the next pass; a granted group moves the visit on,
/// and the next pass starts after the namespace served last.
#[test]
fn a_refused_group_ends_the_pass_and_its_namespace_is_visited_first_next_turn() {
    let mut cell = TierCell::standalone(SimDisk::new(), 0, PathBuf::from("/shard-0"), census());
    cell.create_ns(NsId(16), &spec());
    cell.create_ns(NsId(17), &spec());
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    sealed_backlog_on(&mut ks, NsId(16), 4 << 20, 2 << 20);
    sealed_backlog_on(&mut ks, NsId(17), 4 << 20, 2 << 20);
    let (lane16, lane17) = (cell.nth(0).lane(), cell.nth(1).lane());
    // Two turns under refusal: each plans one namespace (16, then 17) and
    // offers once — the first namespace's group, refused, holds the turn.
    let mut refuse = Scripted { grant: |_| false, offers: 0 };
    assert!(pass(&mut cell, &mut ks, 0, &mut refuse).is_empty());
    assert!(pass(&mut cell, &mut ks, 1, &mut refuse).is_empty());
    assert_eq!(refuse.offers, 2, "one offer per pass: the holder's; the second never offers");
    assert_eq!(cell.turn.holder, Some(NsId(16)));
    assert_eq!(cell.flush_stats.turn_waits, 1, "one refusal episode");
    assert_eq!(cell.flush_stats.turn_contended, 1, "both ready in the second pass");
    assert_eq!(cell.flush_stats.groups_deferred, 2);
    // Grant the first offer only: the holder is visited first and served;
    // the next namespace's group is refused after it.
    let mut grant_first = Scripted { grant: |index| index == 0, offers: 0 };
    let ops = pass(&mut cell, &mut ks, 2, &mut grant_first);
    assert!(!ops.is_empty() && lanes_of(&ops).iter().all(|&l| l == lane16), "the holder's group");
    assert_eq!(grant_first.offers, 2, "the holder, then the next namespace, refused");
    assert_eq!(cell.turn.holder, Some(NsId(17)));
    assert_eq!(cell.turn.served_last, Some(NsId(16)));
    // Grant everything: the holder (17) first, then the rotation goes on.
    let mut grant = Scripted { grant: |_| true, offers: 0 };
    let ops = pass(&mut cell, &mut ks, 3, &mut grant);
    let lanes = lanes_of(&ops);
    assert_eq!(lanes.first(), Some(&lane17), "the holder is visited first");
    assert!(lanes.contains(&lane16) || cell.nth(0).round.as_ref().is_some_and(|r| r.pending > 0));
    assert_eq!(cell.turn.holder, None);
}

/// The plan rule (T13): the cell plans one round per turn, taken by the
/// first idle namespace with work after the one planned last, in id
/// order, so with three ready namespaces each plans within two further
/// turns and the passed-over ones are counted.
#[test]
fn the_cell_plans_one_round_per_turn_in_id_order() {
    let mut cell = TierCell::standalone(SimDisk::new(), 0, PathBuf::from("/shard-0"), census());
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    for id in [18, 16, 17] {
        cell.create_ns(NsId(id), &spec());
        sealed_backlog_on(&mut ks, NsId(id), 4 << 20, 1 << 20);
    }
    let mut refuse = Scripted { grant: |_| false, offers: 0 };
    let planned = |cell: &TierCell<SimDisk>| -> Vec<u32> {
        cell.live().filter(|t| t.round.is_some()).map(|t| t.ns.0).collect()
    };
    pass(&mut cell, &mut ks, 0, &mut refuse);
    assert_eq!(planned(&cell), vec![16], "the first id plans first");
    assert_eq!(cell.flush_stats.rounds_planned, 1);
    assert_eq!(cell.flush_stats.plan_waits, 2, "two namespaces with work were passed over");
    pass(&mut cell, &mut ks, 1, &mut refuse);
    assert_eq!(planned(&cell), vec![16, 17]);
    assert_eq!(cell.flush_stats.plan_waits, 3);
    pass(&mut cell, &mut ks, 2, &mut refuse);
    assert_eq!(planned(&cell), vec![16, 17, 18], "every namespace planned within n − 1 turns");
    assert_eq!(cell.flush_stats.rounds_planned, 3);
    assert_eq!(cell.flush_stats.plan_waits, 3, "nothing left to pass over");
    assert_eq!(cell.turn.planned_last, Some(NsId(18)));
}

/// The device-model row of the design's adversarial table: the model
/// absent, 1 B/s, the reference share at 1, 8 and 256 cells, an ops rate
/// of 0. Every offer is at most one group on both axes and never above
/// the class cap; with no model every offer is `Now`; at 1 B/s nothing
/// issues and every offer is deferred; with no ops rate the ops axis is
/// never unattainable.
#[test]
fn every_offer_fits_one_group_on_every_device_model() {
    let reference = DeviceModel {
        write_bytes_per_s: 489_000_000,
        write_ops_per_s: 40_000,
        read_bytes_per_s: 489_000_000,
        read_ops_per_s: 40_000,
    };
    let one_byte = DeviceModel {
        write_bytes_per_s: 1,
        write_ops_per_s: 1,
        read_bytes_per_s: 1,
        read_ops_per_s: 1,
    };
    let no_ops_rate = DeviceModel { write_ops_per_s: 0, read_ops_per_s: 0, ..reference };
    let rows: [(&str, Option<(DeviceModel, u16)>); 6] = [
        ("absent", None),
        ("1 B/s", Some((one_byte, 1))),
        ("the reference share at 1 cell", Some((reference, 1))),
        ("the reference share at 8 cells", Some((reference, 8))),
        ("the reference share at 256 cells", Some((reference, 256))),
        ("an ops rate of 0", Some((no_ops_rate, 8))),
    ];
    for (row, model) in rows {
        let mut cell = TierCell::standalone(SimDisk::new(), 0, PathBuf::from("/shard-0"), census());
        cell.create_ns(NsId(16), &TierSpec { maintain_slice_bytes: 8 << 20, ..spec() });
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        sealed_backlog_on(&mut ks, NsId(16), 16 << 20, 8 << 20);
        let mut recorded = Recording { inner: NoBudget, offers: Vec::new() };
        let mut budgeted =
            model.map(|(m, cells)| Recording { inner: plane_budget(m, cells), offers: Vec::new() });
        let mut pushed = 0usize;
        for pass_index in 0..3u64 {
            let ops = match &mut budgeted {
                None => pass(&mut cell, &mut ks, pass_index * 10_000, &mut recorded),
                Some(b) => {
                    b.inner.0.refill(Nanos(pass_index * 10_000_000));
                    pass(&mut cell, &mut ks, pass_index * 10_000, b)
                }
            };
            pushed += ops.len();
            complete_ops(&mut cell, ops);
        }
        let offers = budgeted.as_ref().map_or(&recorded.offers, |b| &b.offers);
        assert!(!offers.is_empty(), "{row}: engagement: offers were made");
        for &(bytes, ops) in offers {
            assert!(
                bytes <= TIER_GROUP_BYTES_MAX && ops <= TIER_GROUP_OPS_MAX as u64,
                "{row}: {bytes} B, {ops} ops"
            );
        }
        let offered_ops: u64 = offers.iter().map(|o| o.1).sum();
        match &budgeted {
            None => assert_eq!(offered_ops, pushed as u64, "{row}: every offer is Now"),
            Some(b) => {
                let cap = b.inner.0.cap(IoClass::TierFlush);
                let counters = b.inner.0.counters(IoClass::TierFlush);
                assert_eq!(counters.unattainable, 0, "{row}: no offer above the cap {cap:?}");
                for &(bytes, ops) in offers {
                    assert!(
                        bytes <= cap.bytes && ops <= cap.ops,
                        "{row}: {bytes} B, {ops} ops under {cap:?}"
                    );
                }
                if row == "1 B/s" {
                    // The class holds its cap at boot, so the boot credit
                    // issues one group; nothing refills after it.
                    assert_eq!(pushed, 1, "{row}: the boot credit issues one group, then nothing");
                    assert!(counters.deferrals >= 2, "{row}: every later offer is deferred");
                    assert!(counters.spent_bytes <= TIER_GROUP_BYTES_MAX, "{row}");
                } else {
                    assert!(pushed >= 1, "{row}: groups issue");
                }
            }
        }
    }
}

/// A writer parked on the tail stall is woken at every MAINTAIN visit of
/// its namespace, the visit whose plan is refused included (a tier file's
/// creation refused by the device), so the typed timeout is always
/// reachable: before this the visit left at the refused stage, ahead of
/// the wake, and a parked writer on a device that kept refusing the
/// file read no timeout at all.
#[test]
fn a_stalled_writer_is_woken_at_a_visit_whose_plan_is_refused() {
    let mut cell = TierCell::standalone(SimDisk::new(), 0, PathBuf::from("/shard-0"), census());
    cell.create_ns(NsId(16), &spec());
    let mut ks = sealed_backlog(2);
    let mut parked = cell.nth(0).stall_waiters.wait(());
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    let queued = std::pin::Pin::new(&mut parked).poll(&mut cx).is_pending();
    assert!(queued, "engagement: the writer's wait is polled once, as its task polls it");
    assert!(!cell.nth(0).stall_waiters.is_idle(), "engagement: a writer is parked");
    inf_foundation::fault::arm(inf_log::fault::TIER_DIR_OPEN_FAIL, FaultSpec::Nth(1));
    let visited = cell.maintain_ns(
        &mut ks,
        0,
        NO_DURABLE,
        false,
        0,
        &mut TaskRoom::new(ROOMY, &Cell::new(0)),
    );
    let mut ops = Vec::new();
    let planned = cell.turn(&mut ks, 0, &mut ops, &mut NoBudget);
    inf_foundation::fault::disarm_all();
    assert!(visited.is_ok(), "the visit itself is not refused");
    let err = planned.expect_err("engagement: the plan pass's file creation was refused");
    assert!(!err.is_fatal(), "{err}");
    assert!(cell.nth(0).round.is_none(), "nothing staged: the namespace stays idle");
    assert_eq!(cell.nth(0).stall_waiters.waiting(), 0, "the parked writer was woken");
    drop(parked);
}
/// A dropped namespace's owner is not freed, nor its receipt published,
/// while a blob `GET`'s extent reader holds its lifetime or the commit
/// ledger has not settled a blob `SET`'s extent barrier it registered
/// (ADR-0148 D3); each end lets the drain finish.
#[test]
fn a_held_extent_read_or_an_unsettled_barrier_holds_the_drain() {
    let mut cell = TierCell::standalone(MemFs::new(), 0, PathBuf::from("/shard-0"), census());
    cell.create_ns(NsId(16), &spec());
    let hold = LifetimeHold(Rc::clone(&cell.nth(0).holds));
    cell.nth(0).note_extent_barrier(7);
    cell.drop_ns(NsId(16));
    cell.retire_walk(Nanos(0), |_| true, |_| true);
    assert_eq!(cell.draining(), (1, 0), "held by the extent reader's hold");
    drop(hold);
    cell.retire_walk(Nanos(0), |_| true, |fence| fence < 7);
    assert_eq!(cell.draining(), (1, 0), "held by the unsettled extent barrier");
    assert_eq!(cell.receipt_for(0), 0, "no receipt while held");
    cell.retire_walk(Nanos(0), |_| true, |fence| fence <= 7);
    assert_eq!(cell.draining(), (0, 0), "both ended: drained");
    assert_eq!(cell.receipt_for(0), 16);
}

/// A dropped namespace holds its position while a sync its attach owes is owed
/// or in the driver (ADR-0261 D4): the position is given to nobody, and
/// `cold/`'s descriptor stays open under the sync that names it.
#[test]
fn a_directorys_sync_holds_the_drain() {
    let mut cell = TierCell::standalone(MemFs::new(), 0, PathBuf::from("/shard-0"), census());
    let owed = cell.try_attach_ns(NsId(16), &spec()).expect("a Vacant position");
    cell.drop_ns(NsId(16));
    cell.retire_walk(Nanos(0), |_| true, |_| true);
    assert_eq!(cell.draining(), (1, 0), "HANDED ON UNDER A DIRECTORY'S SYNC");
    assert_eq!(cell.receipt_for(0), 0, "no receipt while held");
    drop(owed);
    cell.retire_walk(Nanos(0), |_| true, |_| true);
    assert_eq!(cell.draining(), (0, 0), "its last sync ended: drained");
    assert_eq!(cell.receipt_for(0), 16);
}

/// A dropped namespace whose round has an op in flight holds its position
/// until the op is terminal: no receipt meanwhile, then the position
/// returns with its round sequence.
#[test]
fn a_draining_round_holds_its_position_until_terminal() {
    let mut cell = TierCell::standalone(MemFs::new(), 0, PathBuf::from("/shard-0"), census());
    cell.create_ns(NsId(16), &spec());
    cell.nth_mut(0).round_seq = 3;
    let mut round = FlushRound::new(3, 0);
    round.pending = 1;
    cell.nth_mut(0).round = Some(round);
    cell.drop_ns(NsId(16));
    cell.retire_walk(Nanos(0), |_| true, |_| true);
    assert_eq!(cell.draining(), (1, 1), "held while an op is in flight");
    assert_eq!(cell.receipt_for(0), 0, "no receipt while it is held");
    let Position::Draining { ns, .. } = &mut cell.positions[0] else { panic!("Draining") };
    ns.round.as_mut().expect("the parked round").pending = 0;
    cell.retire_walk(Nanos(0), |_| true, |_| true);
    assert_eq!(cell.draining(), (0, 0), "drained once its op is terminal");
    assert_eq!(cell.receipt_for(0), 16);
    assert_eq!(cell.reclaim_receipted(), 1);
    cell.create_ns(NsId(17), &spec());
    assert_eq!(cell.nth(0).lane(), 0);
    assert_eq!(cell.nth(0).round_seq, 3);
}

/// The design's hostile retry: a 64 MiB round (67 writes, 70 ops) whose
/// first write stays in flight while the 65 after it land and the last
/// write fails, then the first fails too. The retry makes writes 0 and
/// 66 unsent again with 65 done writes between them. Every writer of the
/// cursor places it at the first unsent op (or the phase's end), so the
/// group after the retry group starts at write 66 and the round ends.
/// Pre-fix the cursor stayed at write 1 after the retry group's emit and
/// the walk spent every turn's 64 visits on the done run: the round
/// never ended — no fail-stop, no counter, no wake — and the namespace's
/// writers parked on the tail stall to the typed timeout for the life.
#[test]
fn a_retry_with_a_done_run_between_its_failed_writes_completes() {
    let mut cell = TierCell::standalone(SimDisk::new(), 0, PathBuf::from("/shard-0"), census());
    cell.create_ns(NsId(16), &TierSpec { maintain_slice_bytes: 64 << 20, ..spec() });
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    sealed_backlog_on(&mut ks, NsId(16), 128 << 20, 64 << 20);
    let mut admission = NoBudget;
    // Turn 1: the first group. Write 0 stays in flight; the rest land.
    let first = pass(&mut cell, &mut ks, 0, &mut admission);
    let writes = cell.nth(0).flush.round_write_count();
    assert!(writes >= 66, "engagement: 64 or more done writes between two failed ones: {writes}");
    assert!(first.len() <= TIER_ISSUE_OPS_PER_TURN, "a turn pushes at most its visits");
    let (held, rest): (Vec<IoOp>, Vec<IoOp>) = first.into_iter().partition(|op| op_index(op) == 0);
    complete_ops(&mut cell, rest);
    // Later turns: write 0 is pending, so no retry fires; every other
    // write issues and lands, except the round's last write, which fails.
    let mut last_failed = false;
    for turn in 1..8u64 {
        let ops = pass(&mut cell, &mut ks, turn, &mut admission);
        if ops.is_empty() {
            break;
        }
        assert!(ops.len() <= TIER_ISSUE_OPS_PER_TURN, "a turn pushes at most its visits");
        let fail_at = ops.iter().position(|op| op_index(op) == writes - 1);
        last_failed |= fail_at.is_some();
        complete_ops_failing(&mut cell, ops, fail_at);
    }
    assert!(last_failed, "engagement: the last write was sent and failed");
    for op in held {
        let IoOp::LogWrite { token, .. } = op else { panic!("write 0 is a write") };
        cell.on_flush_completion(token, Some(EIO));
    }
    // Every sent op is terminal with writes 0 and `writes - 1` failed and
    // every write between them done: the retry fires at the next advance.
    for turn in 8..40u64 {
        let ops = pass(&mut cell, &mut ks, turn, &mut admission);
        assert!(ops.len() <= TIER_ISSUE_OPS_PER_TURN, "a turn pushes at most its visits");
        complete_ops(&mut cell, ops);
        if cell.nth(0).round.is_none() {
            assert_eq!(cell.flush_stats.write_retries, 1, "one retry of both failed writes");
            // The span is the largest whole-record prefix within the slice,
            // so the backlog's last records may follow as a small round.
            assert!(cell.flush_stats.rounds >= 1, "the round completed");
            return;
        }
    }
    let t = cell.nth(0);
    let round = t.round.as_ref().expect("still open");
    let unsent: Vec<usize> = (0..t.flush.round_op_count())
        .filter(|&index| t.flush.round_op_state(index) == Some(OpState::Unsent))
        .collect();
    panic!(
        "the round never completed: retries {}, cursor {}, pending {}, unsent ops {unsent:?} of \
         {writes} writes",
        cell.flush_stats.write_retries,
        round.cursor(),
        round.pending
    );
}

/// The design's plan row: a write error on the first, a middle and the
/// last group of a multi-group round (8 MiB: a group per batch write).
/// Each is a charged retry — the failed write alone is unsent again once
/// every sent op is terminal, offered at its exact size and charged like
/// any group — and the round completes with the spend equal to the
/// device bytes handed to the disk, both attempts counted.
#[test]
fn a_write_error_on_the_first_a_middle_and_the_last_group_is_a_charged_retry() {
    const SLICE: u64 = 8 << 20;
    #[derive(Debug)]
    enum Pick {
        First,
        Middle,
        Last,
    }
    for pick in [Pick::First, Pick::Middle, Pick::Last] {
        let row = format!("{pick:?} group");
        let mut cell = TierCell::standalone(SimDisk::new(), 0, PathBuf::from("/shard-0"), census());
        cell.create_ns(NsId(16), &TierSpec { maintain_slice_bytes: SLICE, ..spec() });
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        sealed_backlog_on(&mut ks, NsId(16), 16 << 20, SLICE);
        let mut admission =
            Recording { inner: plane_budget(reference_model(), 2), offers: Vec::new() };
        let mut ops = pass(&mut cell, &mut ks, 0, &mut admission);
        let writes = cell.nth(0).flush.round_write_count();
        assert!(writes >= 9, "{row}: engagement: a multi-group round ({writes} writes)");
        let target = match pick {
            Pick::First => 0,
            Pick::Middle => writes / 2,
            Pick::Last => writes - 1,
        };
        let target_bytes = cell.nth(0).flush.round_op(target).bytes().len() as u64;
        let (mut device_bytes, mut pushed_ops, mut failed) = (0u64, 0u64, false);
        for pass_index in 1..1_000u64 {
            pushed_ops += ops.len() as u64;
            let fail_at =
                if failed { None } else { ops.iter().position(|op| op_index(op) == target) };
            failed |= fail_at.is_some();
            device_bytes += complete_ops_failing(&mut cell, ops, fail_at);
            if cell.nth(0).round.is_none() {
                break;
            }
            admission.inner.0.refill(Nanos(pass_index * 10_000_000));
            ops = pass(&mut cell, &mut ks, pass_index * 10_000, &mut admission);
            assert!(
                ops.len() <= TIER_ISSUE_OPS_PER_TURN,
                "{row}: a turn pushes at most its visits"
            );
        }
        assert!(cell.nth(0).round.is_none(), "{row}: the round completed");
        assert!(failed, "{row}: engagement: write {target} was sent and failed");
        assert_eq!(cell.flush_stats.write_retries, 1, "{row}: one retry");
        assert!(
            admission.offers.contains(&(target_bytes, 1)),
            "{row}: the retry group is the failed write alone, offered at its size: {:?}",
            admission.offers
        );
        let counters = admission.inner.0.counters(IoClass::TierFlush);
        assert_eq!(counters.spent_bytes, device_bytes, "{row}: both attempts' device bytes");
        assert_eq!(counters.spent_ops, pushed_ops, "{row}: every attempt's ops");
    }
}

/// The design's plan row "a drop in each state": a namespace dropped
/// while its round is prepared (opened, nothing sent), in its writes (one
/// group in flight, the rest unsent) or in its barriers (in flight)
/// drains — no group of it is offered or pushed again, its in-flight ops
/// complete into the parked round, and once every op is terminal the
/// lane recycles and its files join the teardown queue; the unsent ops
/// are never sent.
#[test]
fn a_dropped_namespace_drains_from_every_round_state() {
    #[derive(Debug)]
    enum State {
        Prepared,
        Writes,
        Barriers,
    }
    for state in [State::Prepared, State::Writes, State::Barriers] {
        let mut cell = TierCell::standalone(SimDisk::new(), 0, PathBuf::from("/shard-0"), census());
        cell.create_ns(NsId(16), &TierSpec { maintain_slice_bytes: 8 << 20, ..spec() });
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        sealed_backlog_on(&mut ks, NsId(16), 16 << 20, 8 << 20);
        let in_flight = match state {
            State::Prepared => {
                let ops =
                    pass(&mut cell, &mut ks, 0, &mut Scripted { grant: |_| false, offers: 0 });
                assert!(ops.is_empty(), "{state:?}: nothing granted");
                ops
            }
            State::Writes => {
                let ops = pass(
                    &mut cell,
                    &mut ks,
                    0,
                    &mut Scripted { grant: |index| index == 0, offers: 0 },
                );
                assert!(!ops.is_empty(), "{state:?}: the first group is in flight");
                ops
            }
            State::Barriers => {
                let writes = pass(&mut cell, &mut ks, 0, &mut NoBudget);
                complete_ops(&mut cell, writes);
                let barriers = pass(&mut cell, &mut ks, 1, &mut NoBudget);
                assert!(!barriers.is_empty(), "{state:?}: the barrier group is in flight");
                barriers
            }
        };
        let (lane, seq) = (cell.nth(0).lane(), cell.nth(0).round_seq);
        let t = cell.nth(0);
        let round = t.round.as_ref().expect("the round is open");
        assert_eq!(round.pending as usize, in_flight.len(), "{state:?}: the in-flight count");
        let unsent = (0..t.flush.round_op_count())
            .filter(|&index| t.flush.round_op_state(index) == Some(OpState::Unsent))
            .count();
        assert_eq!(matches!(state, State::Barriers), unsent == 0, "{state:?}: unsent ops");
        // The drop: Retiring published, the owner Draining with its round.
        let mut gone = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        cell.drop_ns(NsId(16));
        assert_eq!(cell.live_count(), 0, "{state:?}: dropped");
        assert_eq!(cell.draining(), (1, 1), "{state:?}: the round parks whole");
        let mut ops = Vec::new();
        cell.turn(&mut gone, 2, &mut ops, &mut NoBudget).expect("nothing to plan");
        assert!(ops.is_empty(), "{state:?}: no group of a parked round is pushed");
        cell.retire_walk(Nanos(0), |_| true, |_| true);
        let parked = usize::from(!in_flight.is_empty());
        assert_eq!(cell.draining().1, parked, "{state:?}: parked while an op is in flight");
        for op in in_flight {
            cell.on_flush_completion(round_token(&op), None);
        }
        assert_eq!(cell.flush_stats.stale_completions, 0, "{state:?}: applied to the parked round");
        // The files leave through the worker: offered, closed and unlinked
        // there, their results consumed by the next MAINTAIN.
        cell.drain_until_quiet(Nanos(0), 16);
        assert_eq!(cell.draining(), (0, 0), "{state:?}: drained once every op is terminal");
        assert_eq!(cell.receipt_for(lane as usize), 16, "{state:?}: the receipt, files unlinked");
        assert_eq!(cell.reclaim_receipted(), 1, "{state:?}: the position returns");
        cell.create_ns(NsId(17), &spec());
        let next = (cell.nth(0).lane(), cell.nth(0).round_seq);
        assert_eq!(next, (lane, seq), "{state:?}: the position carries its round sequence");
    }
}

/// The design's turn table: a dropped holder releases the turn (holder
/// ← none), so the next issue pass starts after the namespace served
/// last, not at the first id above the dropped one. Namespace 16 is
/// served, 17 has no work, 18 is refused and holds the turn; then 17
/// gets work and 18 is dropped: the next pass issues 17's group first.
/// Pre-fix the holder stayed `Some(18)` and the pass started at the
/// first id above it, wrapping to 16, which was served again before 17.
#[test]
fn a_dropped_holder_releases_the_turn_to_the_namespace_after_the_one_served_last() {
    let mut cell = TierCell::standalone(SimDisk::new(), 0, PathBuf::from("/shard-0"), census());
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    for (id, name) in [(16, &b"t16"[..]), (17, b"t17"), (18, b"t18")] {
        register_tiered(&mut ks, NsId(id), name, eight_mib_rounds());
        cell.create_ns(NsId(id), &eight_mib_rounds());
    }
    for id in [16, 18] {
        fill_sealed(ks.tiered_store_mut(NsId(id)).expect("materialized"), 8 << 20);
    }
    let (lane16, lane17) = (cell.nth(0).lane(), cell.nth(1).lane());
    // Turn 1: 16 plans and its whole round issues (served last: 16).
    let ops = pass(&mut cell, &mut ks, 0, &mut NoBudget);
    assert!(lanes_of(&ops).iter().all(|&lane| lane == lane16), "16's groups");
    complete_ops(&mut cell, ops);
    assert_eq!(cell.turn.served_last, Some(NsId(16)));
    // Turn 2: 16's writes are done (its barrier group is ready), 17 has
    // no work, 18 plans; the pass starts after 16, passes 17 and is
    // refused at 18, which holds the turn.
    assert!(pass(&mut cell, &mut ks, 1, &mut Scripted { grant: |_| false, offers: 0 }).is_empty());
    assert_eq!(cell.turn.holder, Some(NsId(18)), "engagement: 18 holds the turn");
    assert_eq!(cell.turn.served_last, Some(NsId(16)));
    // 17 gets work; 18 is dropped while it holds the turn.
    fill_sealed(ks.tiered_store_mut(NsId(17)).expect("materialized"), 8 << 20);
    ks.ns_drop_uncataloged(b"t18").expect("registered");
    cell.drop_ns(NsId(18));
    assert_eq!(cell.draining().1, 1, "18's prepared round parks");
    assert_eq!(cell.turn.holder, None, "a dropped holder releases the turn");
    // Turn 3: 17 plans; the pass starts after 16 and serves 17 first.
    let ops = pass(&mut cell, &mut ks, 2, &mut NoBudget);
    assert_eq!(lanes_of(&ops).first(), Some(&lane17), "17, next after the one served last");
}

/// The design's namespaces row: a namespace dropped while it is
/// `planned_last` is passed in the order — the next plan goes to the
/// first id above it, wrapping — and the plan rule holds as before.
#[test]
fn a_dropped_planned_last_passes_the_plan_to_the_first_id_above_it() {
    let mut cell = TierCell::standalone(SimDisk::new(), 0, PathBuf::from("/shard-0"), census());
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    for (id, name) in [(16, &b"t16"[..]), (17, b"t17"), (18, b"t18")] {
        register_tiered(&mut ks, NsId(id), name, eight_mib_rounds());
        cell.create_ns(NsId(id), &eight_mib_rounds());
        fill_sealed(ks.tiered_store_mut(NsId(id)).expect("materialized"), 8 << 20);
    }
    let mut refuse = Scripted { grant: |_| false, offers: 0 };
    let planned = |cell: &TierCell<SimDisk>| -> Vec<u32> {
        cell.live().filter(|t| t.round.is_some()).map(|t| t.ns.0).collect()
    };
    pass(&mut cell, &mut ks, 0, &mut refuse);
    pass(&mut cell, &mut ks, 1, &mut refuse);
    assert_eq!(planned(&cell), vec![16, 17]);
    assert_eq!(cell.turn.planned_last, Some(NsId(17)));
    ks.ns_drop_uncataloged(b"t17").expect("registered");
    cell.drop_ns(NsId(17));
    assert_eq!(cell.draining().1, 1, "17's prepared round parks");
    pass(&mut cell, &mut ks, 2, &mut refuse);
    assert_eq!(planned(&cell), vec![16, 18], "the first id above the dropped one plans");
    assert_eq!(cell.turn.planned_last, Some(NsId(18)));
    assert_eq!(cell.flush_stats.rounds_planned, 3);
    pass(&mut cell, &mut ks, 3, &mut refuse);
    assert_eq!(cell.flush_stats.rounds_planned, 3, "every live namespace holds a round");
}

/// A durable plane as MAINTAIN's reclaim marks read it: the staged seq, a
/// watermark held at 0, and each seq's ack class from `class_of`.
struct HeldWatermark {
    staged: u64,
    class_of: fn(u64, u64) -> AckClass,
    boot: BootDurable,
}

impl AckClasses for HeldWatermark {
    fn staged_seq(&self) -> u64 {
        self.staged
    }

    fn durable_seq(&self) -> u64 {
        0
    }

    fn ack_class(&self, seq: u64) -> AckClass {
        (self.class_of)(seq, self.staged)
    }

    fn boot_durable(&self) -> Option<&BootDurable> {
        Some(&self.boot)
    }
}

/// A fresh cell with tiered namespace 16 materialized: `(cell, keyspace)`.
fn marks_fixture() -> (Standalone<MemFs>, Keyspace) {
    let cell_census = census();
    const PAGE: u64 = 4 << 10;
    let demote = DemotionConfig::for_budget(1 << 20, PAGE);
    let reserve_bytes = demote.ring_reserve_bytes().expect("valid budget");
    let space = AddressSpaceConfig {
        reserve_bytes,
        page_bytes: PAGE as usize,
        life_origin: LogicalAddr::ZERO,
    };
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    assert!(ks.materialize_tiered(NsId(16), space, demote, 64, &cell_census).is_ok());
    let mut cell =
        TierCell::standalone(MemFs::new(), 0, PathBuf::from("/shard-0"), Rc::clone(&cell_census));
    cell.create_ns(NsId(16), &spec());
    (cell, ks)
}

/// `ticks` MAINTAIN ticks, each after the namespace staged one record (its
/// WAL epoch moves), with the watermark held; returns the marks held.
fn tick_marks(class_of: fn(u64, u64) -> AckClass, ticks: u64) -> (Standalone<MemFs>, usize) {
    let (mut cell, mut ks) = marks_fixture();
    let geometry =
        inf_log::LogGeometry::with_staging(inf_log::StagingConfig::with_capacity(1 << 20))
            .expect("a 1 MiB ring");
    let mut ring = inf_log::StagingRing::new(geometry);
    for staged in 1..=ticks {
        let table = ks.tiered_store_mut(NsId(16)).expect("materialized");
        table
            .stage_wal(&mut ring, &inf_log::MutationEffect::Delete { ns: NsId(16), key: b"k" })
            .expect("room");
        let durable = HeldWatermark { staged, class_of, boot: BootDurable::of_no_log() };
        cell.maintain_ns(
            &mut ks,
            0,
            Some(&durable),
            false,
            staged,
            &mut TaskRoom::new(ROOMY, &Cell::new(0)),
        )
        .expect("maintain");
    }
    let marks = cell.nth(0).epoch_marks.len();
    (cell, marks)
}

/// 1,000 ticks inside one barrier period: every earlier write sealed into a
/// written frame with no barrier between them, one ack class, and the
/// tick's own write in the builder. Uncapped, the namespace held a mark per
/// tick, 1,000; one mark per class holds two.
#[test]
fn a_thousand_ticks_inside_one_barrier_period_keep_at_most_two_marks() {
    let written_run = |seq: u64, staged: u64| {
        if seq < staged { AckClass::Frame(staged - 1) } else { AckClass::Builder }
    };
    let (cell, marks) = tick_marks(written_run, 1_000);
    assert!(marks <= 2, "{marks} reclaim marks after 1,000 ticks inside one barrier period");
    let row = cell.census.row("epoch-marks").expect("the marks' row");
    assert_eq!(row.crossings, 0, "every merge was exact");
}

/// Every earlier tick's record sealed into a frame with a barrier of its
/// own, the tick's own record in the builder: one ack class per tick.
fn own_frame(seq: u64, staged: u64) -> AckClass {
    if seq < staged { AckClass::Frame(seq) } else { AckClass::Builder }
}

/// The cap's edge from below: 15 and 16 ticks, each sealed into a frame
/// with a barrier of its own, the watermark held, keep one mark per ack
/// class and cross nothing; the row's high water is the class count, and
/// nothing is reclaimed while nothing is durable, as the uncapped rule.
#[test]
fn fifteen_and_sixteen_sealed_ticks_keep_one_mark_each_and_cross_nothing() {
    for ticks in [15, 16] {
        let (cell, marks) = tick_marks(own_frame, ticks);
        assert_eq!(
            marks as u64, ticks,
            "marks-edge-short — {marks} reclaim marks after {ticks} sealed ticks"
        );
        let row = cell.census.row("epoch-marks").expect("the marks' row");
        assert_eq!((u64::from(row.high_water), row.crossings), (ticks, 0));
        assert_eq!(cell.nth(0).epoch_marks.durable_epoch(), Some(0), "nothing durable yet");
    }
}

/// 17 ticks, each sealed into a frame with a barrier of its own, the
/// watermark held: 17 ack classes. Uncapped, 17 marks; capped, the cap's 16
/// and one crossing, the row at its cap.
#[test]
fn seventeen_sealed_ticks_keep_the_cap_and_count_one_crossing() {
    let (cell, marks) = tick_marks(own_frame, 17);
    assert!(marks <= 16, "{marks} reclaim marks after 17 sealed ticks with the watermark held");
    let row = cell.census.row("epoch-marks").expect("the marks' row");
    assert_eq!((row.high_water, row.crossings), (16, 1));
}

/// The op bound over a coarse cut history (the `coarse-ops` history,
/// ADR-0155 D1/D3): 4,096 records of 64 B, each sealed with a cut, retain
/// the address space's whole cut deque, so the 270 records of 1 MiB sealed
/// behind them carry no cut at all. A round's span is chosen by its
/// records' own headers — the largest whole-record prefix within the 1 MiB
/// slice, or the first record alone — so it stays within `max(S, M)` bytes
/// and 74 ops whatever the cuts say. A stage that ended its span at the
/// next cut took the 270 MiB run whole and stopped at the round's 8-bit op
/// index.
#[test]
fn a_round_over_a_coarse_cut_history_stays_within_the_op_bound() {
    let cell_census = census();
    let mut cell =
        TierCell::standalone(SimDisk::new(), 0, PathBuf::from("/shard-0"), Rc::clone(&cell_census));
    let spec = TierSpec { tier_io_mode: TierIoMode::Buffered, ..TierSpec::for_budget(512 << 20) };
    spec.validate().expect("a valid namespace");
    cell.create_ns(NsId(16), &spec);
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    let demote = spec.demotion_config();
    let space = AddressSpaceConfig {
        reserve_bytes: demote.ring_reserve_bytes().expect("validated geometry"),
        page_bytes: 1 << 20,
        life_origin: LogicalAddr::ZERO,
    };
    assert!(ks.materialize_tiered(NsId(16), space, demote, 8192, &cell_census).is_ok());
    let table = ks.tiered_store_mut(NsId(16)).expect("materialized");
    let hasher = KeyHasher::default();
    let mut insert = |ordinal: u64, encoded: usize| {
        let key = ordinal.to_le_bytes();
        let value = vec![0x5A; encoded - TieredTable::RECORD_HEADER_LEN - key.len()];
        let addr = table.insert(&key, &value, hasher.hash(&key)).expect("fits");
        assert_eq!(table.record(addr).encoded_len, encoded);
        let end = table.space().tail();
        table.space_mut().advance_ro_boundary(end);
    };
    for ordinal in 0..4096 {
        insert(ordinal, 64);
    }
    for ordinal in 4096..4096 + 270 {
        insert(ordinal, 1 << 20);
    }
    let span_max = spec.maintain_slice_bytes.max(table.record_len_max().bytes());
    let disk = cell.fs.clone();
    let t = cell.nth_mut(0);
    for round in 0..3 {
        let staged = table.stage_flush_round(&mut t.flush).expect("the round stages");
        assert!(staged <= span_max, "round {round}: the span is at most max(S, M): {staged} B");
        let ops = t.flush.round_op_count();
        assert!(ops <= 74, "round {round}: a round carries at most 74 ops: {ops}");
        for index in 0..ops {
            disk.driver_round_op(t.flush.round_op(index).op).expect("sim op");
        }
        let (_, sealed) = table.complete_flush_round(&mut t.flush);
        t.files.extend(sealed);
    }
}

// ---- Lifetime and retirement rules. A test still ignored states a rule
// the cell does not yet keep, with the defect it shows, and is enabled by
// the change that makes the rule hold.

/// A cell holds at most 64 tiered namespace lifetimes, a dropped one
/// counted until every runtime owner of it is gone. Sixty-five namespaces
/// are created and dropped in turn, each with its round's groups in flight
/// (flush completions the device has not returned): each drop holds its
/// owner Draining at its position, so no receipt is published and the
/// position is not granted again, and the 65th finds none. Once the
/// completions return, every owner drains and its receipt lets it in.
#[test]
fn sixty_five_drops_with_held_rounds_stay_within_sixty_four_lifetimes() {
    const LIFETIMES: u32 = 65;
    let tier = TierSpec { maintain_slice_bytes: 64 << 10, ..spec() };
    let mut cell = TierCell::standalone(SimDisk::new(), 0, PathBuf::from("/shard-0"), census());
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    let mut held = Vec::new();
    let mut refused = Vec::new();
    for at in 0..LIFETIMES {
        let ns = NsId(16 + at);
        sealed_backlog_on(&mut ks, ns, 1 << 20, 64 << 10);
        cell.reclaim_receipted();
        if cell.try_create_ns(ns, &tier).is_none() {
            refused.push(ns.0);
            continue;
        }
        let ops = pass(&mut cell, &mut ks, u64::from(at), &mut NoBudget);
        assert!(!ops.is_empty(), "engagement: namespace {} has its round in flight", ns.0);
        held.extend(ops);
        // The drop: Retiring published, its release durable at once, so
        // only the held ops keep it.
        cell.drop_ns(ns);
        cell.retire_walk(Nanos(0), |_| true, |_| true);
    }
    let (draining, parked) = cell.draining();
    let owners = cell.live_count() + draining;
    assert!(
        owners <= 64,
        "{owners} tiered lifetimes on one cell after {LIFETIMES} drops with held flush \
         completions ({parked} parked with a round in flight): a cell holds at most 64"
    );
    assert_eq!(refused, vec![16 + 64], "the 65th found every position held: no receipt yet");
    // The release: the completions return, each owner drains and its
    // receipt lets the writer grant the position again.
    for op in held {
        cell.on_flush_completion(round_token(&op), None);
    }
    // Every owner's files leave through the worker, eight jobs a turn.
    cell.drain_until_quiet(Nanos(0), 256);
    assert_eq!(cell.draining(), (0, 0), "every owner drained once its round is terminal");
    assert_eq!(cell.reclaim_receipted(), 64, "every position's receipt names its dropped id");
    let last = NsId(16 + 64);
    assert!(cell.try_create_ns(last, &tier).is_some(), "capacity back after the release");
}

/// Namespace 16 on a sim-disk cell in `Buffered` mode with round 1 flushed
/// to completion (writes, barriers, effects), so its active file holds a
/// readable prefix; returns the cell, the keyspace and every record's
/// address.
fn flushed_namespace() -> (Standalone<SimDisk>, Keyspace, Vec<LogicalAddr>) {
    let mut cell = TierCell::standalone(SimDisk::new(), 0, PathBuf::from("/shard-0"), census());
    let tier =
        TierSpec { maintain_slice_bytes: 64 << 10, tier_io_mode: TierIoMode::Buffered, ..spec() };
    cell.create_ns(NsId(16), &tier);
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    let addrs = sealed_backlog_on(&mut ks, NsId(16), 1 << 20, 64 << 10);
    for turn in 0..2 {
        let ops = pass(&mut cell, &mut ks, turn, &mut NoBudget);
        complete_ops(&mut cell, ops);
    }
    let table = ks.tiered_store_mut(NsId(16)).expect("materialized");
    let mut stats = std::mem::take(&mut cell.flush_stats);
    advance_round(table, cell.nth_mut(0), &mut stats, 2).expect("no barrier failed");
    cell.flush_stats = stats;
    assert_eq!(cell.flush_stats.rounds, 1, "engagement: round 1 completed");
    assert!(cell.nth(0).round.is_none(), "engagement: no round is out");
    (cell, ks, addrs)
}

/// A dropped namespace's files stay open under the cold reads queued on
/// them: a read planned on the active file and queued before the drop is
/// issued after it, against its own file. The sim disk answers a read on a
/// closed descriptor `EBADF`; on Linux the freed number is the lowest free
/// one, which the next open or accept takes, so the read would land there.
#[test]
fn a_cold_read_queued_before_a_drop_reads_its_own_file() {
    let (mut cell, ks, addrs) = flushed_namespace();
    let table = ks.tiered_store(NsId(16)).expect("materialized");
    let t = cell.nth(0);
    let (fd, key, offset, frames, _) = addrs
        .iter()
        .find_map(|&addr| t.plan_cold_read(addr, table.record(addr).encoded_len))
        .expect("a record below the active file's readable length");
    let cold = cell.cold.clone().expect("the cell's cold engine");
    let bytes = frames as usize * inf_log::TIER_FRAME_BYTES;
    let wait = cold
        .enqueue(fd, key, offset, bytes, inf_runtime::ReadClass::Foreground, 0)
        .expect("the read is queued");
    assert_eq!(cold.inflight_on(key), 1, "engagement: the queued read pins its file");
    cell.drop_ns(NsId(16));
    cell.retire_walk(Nanos(0), |_| true, |_| true);
    // The worker closes and unlinks what the walk offered: not the pinned file.
    cell.step_worker();
    assert_eq!(cell.live_count(), 0, "engagement: dropped with the read queued");
    let mut ops = Vec::new();
    cold.drain(|op| ops.push(op));
    assert_eq!(ops.len(), 1, "the queued read is issued");
    let Some(IoOp::TierRead { fd: issued, offset: at, buf, token }) = ops.pop() else {
        panic!("a cold read drains as a tier read")
    };
    assert_eq!(issued, fd, "the read carries the descriptor it was planned on");
    let mut scratch = vec![0u8; buf.len() as usize];
    let read = cell.fs.driver_read_at(issued, at, &mut scratch);
    let result = match &read {
        Ok(_) => Ok(()),
        Err(err) => Err(err.raw_os_error().unwrap_or(EIO)),
    };
    assert_eq!(cold.record_completion(token, result, 0), inf_runtime::ColdReceipt::Recorded);
    let mut turn = inf_runtime::ColdTurn::begin();
    let _ = cold.deliver_ready(turn.delivery(), 0);
    drop(wait);
    assert!(
        read.is_ok(),
        "the read queued before the drop was issued on fd {fd} after the drop closed it: {:?}",
        read.err()
    );
    // The read's end releases its pin: the owner drains and its receipt
    // is published.
    assert_eq!(cell.draining(), (1, 0), "held Draining while the read was pinned");
    cell.drain_until_quiet(Nanos(0), 16);
    assert_eq!(cell.draining(), (0, 0), "drained once no read is pinned");
    assert_eq!(cell.receipt_for(0), 16, "the receipt follows the last file's unlink");
}

/// A dropped namespace's failed unlink keeps its file and its owner (the
/// worker's `Retry`, which `tier_unlink_fail` reaches inside the disk's
/// own call): the file stays on the disk, the position stays Draining and
/// no receipt names the id; before its due a MAINTAIN offers nothing, and
/// one past it, nothing armed, offers it again and the worker unlinks it;
/// the receipt follows.
#[test]
fn a_dropped_namespaces_failed_unlink_keeps_its_file_and_its_position() {
    let (mut cell, _ks, _) = flushed_namespace();
    let active = cell.nth(0).flush.active().map(|(.., path)| path.to_path_buf());
    let active = active.expect("engagement: the namespace has an active file");
    cell.drop_ns(NsId(16));
    inf_foundation::fault::arm(inf_log::fault::TIER_UNLINK_FAIL, FaultSpec::Nth(1));
    cell.retire_walk(Nanos(0), |_| true, |_| true);
    cell.step_worker();
    let fired = inf_foundation::fault::fired(inf_log::fault::TIER_UNLINK_FAIL);
    inf_foundation::fault::disarm_all();
    cell.retire_walk(Nanos(0), |_| true, |_| true);
    assert_eq!(fired, 1, "engagement: the drained file's unlink failed once");
    assert!(on_disk(&cell, &active), "a failed unlink left {} on the disk", active.display());
    assert_eq!(cell.draining(), (1, 0), "the position stays Draining while its file is kept");
    assert_eq!(cell.receipt_for(0), 0, "no receipt while a file of the owner is on the disk");
    assert_eq!(cell.retire_gauges().stats.errors_operator, 1, "an injected error's class");
    cell.drain_until_quiet(Nanos(999_999), 4);
    assert!(on_disk(&cell, &active), "not offered again before its due");
    cell.drain_until_quiet(Nanos(1_000_000), 16);
    assert!(!on_disk(&cell, &active), "the retry past its due unlinks {}", active.display());
    assert_eq!(cell.draining(), (0, 0), "the position drains once its file is gone");
    assert_eq!(cell.receipt_for(0), 16, "the receipt names the id after the file's unlink");
}

/// Namespace 16 on a sim-disk cell, its table holding no record (so
/// MAINTAIN's seal, release, reclaim and compaction legs do nothing), and
/// `files` tier files on the disk that a covering swap retired: each named
/// by the namespace's retirement list, its handle already closed. Returns
/// the cell, the keyspace and the files' paths in id order.
fn retired_files(files: u32) -> (Standalone<SimDisk>, Keyspace, Vec<PathBuf>) {
    let cell_census = census();
    const PAGE: u64 = 4 << 10;
    let demote = DemotionConfig::for_budget(1 << 20, PAGE);
    let reserve_bytes = demote.ring_reserve_bytes().expect("valid budget");
    let space = AddressSpaceConfig {
        reserve_bytes,
        page_bytes: PAGE as usize,
        life_origin: LogicalAddr::ZERO,
    };
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    assert!(ks.materialize_tiered(NsId(16), space, demote, 64, &cell_census).is_ok());
    let mut cell =
        TierCell::standalone(SimDisk::new(), 0, PathBuf::from("/shard-0"), Rc::clone(&cell_census));
    cell.create_ns(NsId(16), &spec());
    let cold = cell.nth(0).dir.join("cold");
    cell.fs.create_dir_all(&cold).expect("the cold directory");
    let mut paths = Vec::new();
    for id in 0..files {
        let path = cold.join(inf_log::tier_file_name(id));
        drop(cell.fs.create_tier(&path, TierIoMode::Buffered).expect("a tier file"));
        cell.retire_for_test(
            0,
            TierFileMeta {
                id,
                base: LogicalAddr::from_raw(u64::from(id) << 20).expect("fits"),
                data_len: 1 << 20,
                reason: inf_log::SealReason::Capacity,
                path: path.clone(),
            },
        );
        paths.push(path);
    }
    (cell, ks, paths)
}

fn on_disk(cell: &TierCell<SimDisk>, path: &std::path::Path) -> bool {
    cell.fs.open_read(path).is_ok()
}

/// A tier file whose unlink fails keeps an owner and is unlinked again:
/// the error is not fatal, so the file's record stays until an unlink of it
/// answers. `tier_unlink_fail` fires once on the retired file's unlink; the
/// cell's walk and the control thread's worker are stepped as the
/// simulator steps them, two injected milliseconds a step, eight steps
/// with nothing armed after the failure's.
#[test]
fn a_failed_unlink_is_retried_until_the_file_is_gone() {
    const STEP_NS: u64 = 2_000_000;
    const TURNS_TO_FAIL_MAX: u64 = 4;
    let (mut cell, ks, paths) = retired_files(1);
    let held = cell.nth(0).tier_file_bytes().unlinking;
    inf_foundation::fault::arm(inf_log::fault::TIER_UNLINK_FAIL, FaultSpec::Nth(1));
    let mut step = 0u64;
    while step < TURNS_TO_FAIL_MAX
        && inf_foundation::fault::fired(inf_log::fault::TIER_UNLINK_FAIL) == 0
    {
        cell.retire_walk(Nanos(step * STEP_NS), |_| true, |_| true);
        cell.step_worker();
        step += 1;
    }
    let fired = inf_foundation::fault::fired(inf_log::fault::TIER_UNLINK_FAIL);
    inf_foundation::fault::disarm_all();
    assert_eq!(fired, 1, "engagement: the unlink failed once");
    assert!(on_disk(&cell, &paths[0]), "engagement: the failed unlink left the file");
    for turn in 0..8u64 {
        cell.retire_walk(Nanos((step + turn) * STEP_NS), |_| true, |_| true);
        if turn == 0 {
            let failed = cell.retire_gauges().stats.errors_operator;
            assert_eq!((failed, cell.disk_need(&ks).given), (1, 0), "it gave nothing back");
        }
        cell.step_worker();
    }
    assert_eq!(cell.disk_need(&ks).given, held, "the retry did");
    assert!(
        !on_disk(&cell, &paths[0]),
        "{} is still on the disk after tier_unlink_fail once and 8 more MAINTAINs, and {} \
         retiring record(s) name a file",
        paths[0].display(),
        cell.retiring_at(0)
    );
    assert_eq!(cell.retiring_at(0), 0, "the retry's Unlinked ends the owner");
    assert_eq!(cell.retire_gauges().stats.errors_operator, 1, "the failure is counted");
}

/// A turn's retirement work is bounded and charged whatever the pins: a
/// turn visits at most 64 owners, and each visit, a pinned file's included,
/// is charged one Maintenance unit. 64 retired files are pinned by queued
/// cold reads; a 65th, the first on the list and so the last its pass
/// visits, is not, so a turn that visits more than 64 owners reaches it.
/// The first turn begins the list's pass; the second is read. Both halves
/// are read: the bound, as the turn's count of owners examined (where a
/// pin or a due is read, apart from the charge) and the 65th file's offer,
/// and the charge, as the turn's units.
#[test]
fn a_turn_charges_its_retirement_visits_and_makes_at_most_sixty_four() {
    const VISITS_PER_TURN_MAX: u32 = 64;
    const PINNED: u32 = VISITS_PER_TURN_MAX;
    let (mut cell, _ks, _paths) = retired_files(PINNED + 1);
    let cold = cell.cold.clone().expect("the cell's cold engine");
    let class = inf_runtime::ReadClass::Foreground;
    let waits: Vec<_> = (1..=PINNED)
        .map(|id| {
            let key = pin_key(NsId(16), id);
            cold.enqueue(-1, key, 0, inf_log::TIER_FRAME_BYTES, class, 0).expect("queued")
        })
        .collect();
    let begun = cell.retire_walk(Nanos(0), |_| true, |_| true);
    assert_eq!((begun, cell.walk_examined()), (0, 0), "the first turn begins the pass");
    let units = cell.retire_walk(Nanos(0), |_| true, |_| true);
    let examined = cell.walk_examined();
    let offered = cell.retire_gauges().jobs_out;
    let listed = cell.retiring_at(0);
    drop(waits);
    assert!(
        examined <= VISITS_PER_TURN_MAX,
        "one MAINTAIN over {PINNED} pinned retired files examined {examined} owners: a turn \
         visits at most {VISITS_PER_TURN_MAX}"
    );
    assert_eq!(offered, 0, "the unpinned file after the pinned ones is not reached this turn");
    assert_eq!(listed, (PINNED + 1) as usize, "no owner left the list");
    assert_eq!(
        units, VISITS_PER_TURN_MAX,
        "one MAINTAIN over {PINNED} pinned retired files charged {units} unit(s): each of its \
         {VISITS_PER_TURN_MAX} visits is one Maintenance unit, and no other leg charges here"
    );
}

/// The cell neither closes nor unlinks a tier file on its own loop:
/// unlinking a large file frees its extents in the kernel, the multi-ms
/// class the control thread runs. A retired file's MAINTAIN and walk and a
/// dropped namespace's walk each leave the file on the disk for that
/// thread, offered as a job.
#[test]
fn the_cell_leaves_tier_file_unlinks_to_the_control_thread() {
    let (mut cell, mut ks, paths) = retired_files(1);
    cell.maintain_ns(&mut ks, 0, NO_DURABLE, false, 0, &mut TaskRoom::new(ROOMY, &Cell::new(0)))
        .expect("MAINTAIN");
    for turn in 0..2 {
        cell.retire_walk(Nanos(turn), |_| true, |_| true);
    }
    let retired_unlinked = !on_disk(&cell, &paths[0]);
    let retired_offered = cell.retire_gauges().jobs_out;
    let (mut cell, _ks, _) = flushed_namespace();
    let active = cell.nth(0).flush.active().map(|(.., path)| path.to_path_buf());
    let active = active.expect("engagement: the namespace has an active file");
    cell.drop_ns(NsId(16));
    cell.retire_walk(Nanos(0), |_| true, |_| true);
    let dropped_unlinked = !on_disk(&cell, &active);
    assert!(
        !retired_unlinked,
        "the cell's own loop unlinked the retired file {} in its MAINTAIN",
        paths[0].display()
    );
    assert_eq!(retired_offered, 1, "engagement: the retired file went out as a job");
    assert!(
        !dropped_unlinked,
        "the cell's own loop unlinked the dropped namespace's active file {} in its teardown",
        active.display()
    );
    assert_eq!(cell.retire_gauges().jobs_out, 1, "engagement: the active file went out as a job");
}

/// The lone namespace's pace (ADR-0156 D4): one namespace at position 0
/// with 64 retiring owners, nothing pinned or failing, the worker stepped
/// after each turn as the simulator steps it. The turn that begins the
/// list's pass offers nothing; then each of 8 turns offers 8, its results
/// consumed at the next turn's head; then nothing is left, and a turn with
/// nothing pending and no job out examines no owner.
#[test]
fn a_lone_namespace_offers_eight_in_each_of_eight_turns() {
    const OWNERS: u32 = 64;
    let (mut cell, _ks, paths) = retired_files(OWNERS);
    cell.retire_walk(Nanos(0), |_| true, |_| true);
    assert_eq!(cell.retire_gauges().jobs_out, 0, "the first turn begins the pass");
    let mut offered = Vec::new();
    for turn in 1..=8u64 {
        cell.retire_walk(Nanos(turn), |_| true, |_| true);
        offered.push(cell.retire_gauges().jobs_out);
        cell.step_worker();
    }
    assert_eq!(offered, [8; 8], "8 offers in each of 8 turns");
    cell.retire_walk(Nanos(9), |_| true, |_| true);
    assert_eq!(cell.retire_gauges().stats.files_retired, u64::from(OWNERS));
    assert!(paths.iter().all(|path| !on_disk(&cell, path)), "every file is gone");
    cell.retire_walk(Nanos(10), |_| true, |_| true);
    assert_eq!(cell.walk_pending(), 0, "the empty list cleared its bit");
    let units = cell.retire_walk(Nanos(11), |_| true, |_| true);
    assert_eq!((units, cell.walk_examined()), (0, 0), "an idle turn examines no owner");
}

/// Namespaces 16 and 17 on one sim-disk cell, their tables empty, each with
/// a retired tier file numbered `id` on the disk (its handle closed), as
/// `retired_files` builds one. Returns the cell, the keyspace and the two
/// files' paths, namespace 16's first.
fn same_numbered_retired_files(id: u32) -> (Standalone<SimDisk>, Keyspace, [PathBuf; 2]) {
    let cell_census = census();
    const PAGE: u64 = 4 << 10;
    let demote = DemotionConfig::for_budget(1 << 20, PAGE);
    let reserve_bytes = demote.ring_reserve_bytes().expect("valid budget");
    let space = AddressSpaceConfig {
        reserve_bytes,
        page_bytes: PAGE as usize,
        life_origin: LogicalAddr::ZERO,
    };
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    let mut cell =
        TierCell::standalone(SimDisk::new(), 0, PathBuf::from("/shard-0"), Rc::clone(&cell_census));
    for ns in [NsId(16), NsId(17)] {
        assert!(ks.materialize_tiered(ns, space, demote, 64, &cell_census).is_ok());
        cell.create_ns(ns, &spec());
    }
    let paths = [0, 1].map(|index| {
        let cold = cell.nth(index).dir.join("cold");
        cell.fs.create_dir_all(&cold).expect("the cold directory");
        let path = cold.join(inf_log::tier_file_name(id));
        drop(cell.fs.create_tier(&path, TierIoMode::Buffered).expect("a tier file"));
        cell.retire_for_test(
            index,
            TierFileMeta {
                id,
                base: LogicalAddr::from_raw(u64::from(id) << 20).expect("fits"),
                data_len: 1 << 20,
                reason: inf_log::SealReason::Capacity,
                path: path.clone(),
            },
        );
        path
    });
    (cell, ks, paths)
}

/// A cold read pins its own namespace's file alone. Every tiered namespace
/// numbers its tier files from 0, so namespace 16's file 3 and namespace
/// 17's file 3 are two files. A read queued on 16's file 3 defers that
/// file's retirement and no other: one MAINTAIN of namespace 17 retires its
/// own file 3, as it does with no read queued anywhere (the control), while
/// one MAINTAIN of namespace 16 keeps 16's file 3 for the read.
#[test]
fn a_cold_read_defers_only_its_own_namespaces_file() {
    const FILE: u32 = 3;
    const TURNS: u64 = 4;
    let walk = |cell: &mut Standalone<SimDisk>| {
        for turn in 0..TURNS {
            cell.retire_walk(Nanos(turn), |_| true, |_| true);
            cell.step_worker();
        }
    };
    let (mut cell, _ks, _) = same_numbered_retired_files(FILE);
    walk(&mut cell);
    assert_eq!(cell.retiring_at(1), 0, "the control: 17's file 3 retires unread");
    let (mut cell, _ks, paths) = same_numbered_retired_files(FILE);
    let cold = cell.cold.clone().expect("the cell's cold engine");
    let class = inf_runtime::ReadClass::Foreground;
    let key = pin_key(NsId(16), FILE);
    let wait = cold.enqueue(-1, key, 0, TIER_FRAME_BYTES, class, 0).expect("the read queued");
    walk(&mut cell);
    let own_kept = cell.retiring_at(0);
    let other_kept = cell.retiring_at(1);
    drop(wait);
    assert_eq!(own_kept, 1, "engagement: the read keeps namespace 16's file 3 retiring");
    assert!(on_disk(&cell, &paths[0]), "engagement: 16's file 3 is still on the disk");
    assert_eq!(
        other_kept,
        0,
        "a read queued on namespace 16's file 3 deferred namespace 17's retired file 3 ({} \
         still on the disk: {})",
        paths[1].display(),
        on_disk(&cell, &paths[1])
    );
}

/// The other direction of the same number: a read's end releases its own
/// namespace's file alone. A read is queued on each namespace's file 3 and
/// 16's is cancelled; 17's is then in flight, so 17's file 3 stays on the
/// disk while 16's, which no read holds, is retired.
#[test]
fn a_cold_reads_end_releases_only_its_own_namespaces_file() {
    const FILE: u32 = 3;
    let (mut cell, _ks, paths) = same_numbered_retired_files(FILE);
    let cold = cell.cold.clone().expect("the cell's cold engine");
    let class = inf_runtime::ReadClass::Foreground;
    let [ended, held] = [NsId(16), NsId(17)].map(|ns| {
        cold.enqueue(-1, pin_key(ns, FILE), 0, TIER_FRAME_BYTES, class, 0).expect("queued")
    });
    drop(ended);
    let mut ops = Vec::new();
    cold.drain(|op| ops.push(op));
    assert_eq!(ops.len(), 1, "engagement: 16's read left the queue, 17's is in flight");
    for turn in 0..4 {
        cell.retire_walk(Nanos(turn), |_| true, |_| true);
        cell.step_worker();
    }
    let kept = [0, 1].map(|index| on_disk(&cell, &paths[index]));
    drop(held);
    assert!(kept[1], "17's file 3 was deleted with a read in flight on it");
    assert!(!kept[0], "17's read deferred 16's retired file 3, which no read holds");
}

/// A plan pins the file the retirement asks for: a read planned on each of
/// namespace 16's sealed files and queued before its drop keeps them on the
/// disk through the walk's and the worker's turns; cancelled, they go.
#[test]
fn a_planned_read_keeps_its_sealed_file_through_a_drop() {
    let (mut cell, _ks) = compaction_fixture();
    let cold = cell.cold.clone().expect("the cell's cold engine");
    let class = inf_runtime::ReadClass::Foreground;
    let t = cell.nth(0);
    let files: Vec<_> =
        t.flush.sealed().iter().take(8).map(|meta| (meta.base, meta.path.clone())).collect();
    let waits: Vec<_> = files
        .iter()
        .map(|&(base, _)| {
            let (fd, key, offset, frames, _) = t.plan_cold_read(base, 1).expect("a sealed file");
            let bytes = frames as usize * TIER_FRAME_BYTES;
            cold.enqueue(fd, key, offset, bytes, class, 0).expect("queued")
        })
        .collect();
    assert!(!waits.is_empty(), "engagement: a read is queued on a sealed file");
    cell.drop_ns(NsId(16));
    for turn in 0..4 {
        cell.retire_walk(Nanos(turn), |_| true, |_| true);
        cell.step_worker();
    }
    let kept = files.iter().filter(|(_, path)| on_disk(&cell, path)).count();
    drop(waits);
    cold.drain(|_| panic!("a cancelled read is issued"));
    assert_eq!(kept, files.len(), "a file was deleted with a planned read queued on it");
    cell.drain_until_quiet(Nanos(4), 16);
    let left = files.iter().filter(|(_, path)| on_disk(&cell, path)).count();
    assert_eq!(left, 0, "a file no read holds stays on the disk");
}

/// The receipt waits for every job's result (ADR-0156 D3): with the worker
/// held, a dropped namespace's three files go out as jobs and its catalog
/// and lists empty, yet the owner stays Draining and no receipt names it;
/// the worker's step returns the results, and the next MAINTAIN publishes
/// the receipt.
#[test]
fn a_drained_namespaces_receipt_waits_for_its_jobs_out() {
    let (mut cell, _ks, _paths) = retired_files(3);
    cell.drop_ns(NsId(16));
    for turn in 0..8u64 {
        cell.retire_walk(Nanos(turn), |_| true, |_| true);
    }
    assert_eq!(cell.retire_gauges().jobs_out, 3, "VACUOUS: the three files went out as jobs");
    assert_eq!(cell.draining(), (1, 0), "RECEIPT_WITH_JOBS_OUT: the owner left with jobs out");
    assert_ne!(cell.receipt_for(0), 16, "RECEIPT_WITH_JOBS_OUT: a receipt with jobs out");
    cell.step_worker();
    cell.retire_walk(Nanos(8), |_| true, |_| true);
    assert_eq!(cell.retire_gauges().jobs_out, 0, "every result consumed");
    assert_eq!(cell.draining(), (0, 0), "the owner left once its results were consumed");
    assert_eq!(cell.receipt_for(0), 16, "the receipt names the dropped namespace");
}

/// The state an aborted swap must leave alone: namespace 16's sealed ids,
/// its handles' ids, its retiring owners and the cell's jobs out.
fn retirement_state(cell: &TierCell<SimDisk>) -> (Vec<u32>, Vec<u32>, usize, u64) {
    let t = cell.nth(0);
    let sealed = t.flush.sealed().iter().map(|meta| meta.id).collect();
    let handles = t.files.iter().map(|(id, _)| *id).collect();
    (sealed, handles, cell.retiring_at(0), cell.retire_gauges().jobs_out)
}

/// An aborted swap moves nothing (ADR-0156 D1, ADR-0059 D3 phase 4): only
/// the covering swap's commit moves a retiring file out of the catalog. The
/// compaction fixture's namespace 16 has its first sealed file emptied by
/// deletes before checkpoint 1 begins, so checkpoint 1's scan marks it
/// retiring; the swap aborts (the transition-idle reconciliation clears the
/// mark, as a `Backoff` that ends without a commit does), and MAINTAIN and
/// the walk with its worker run: the catalog, the handles, the list and the
/// jobs equal their before-state, and the file stays on the disk. The next
/// scan marks the same file, and that swap's commit moves it, with its
/// handle, onto the list, from which the walk and the worker retire it.
#[test]
fn an_aborted_swap_moves_nothing_and_a_later_swap_retires_the_mark() {
    const TURNS_MAX: u32 = 16;
    let (mut cell, mut ks) = compaction_fixture();
    let first = cell.nth(0).flush.sealed()[0].clone();
    let table = ks.tiered_store_mut(NsId(16)).expect("materialized");
    let hasher = KeyHasher::default();
    let probe = b"round:999999";
    let probe_addr = table.insert(probe, &[0x5A; 200], hasher.hash(probe)).expect("fits");
    let len = table.record(probe_addr).encoded_len;
    table.delete(hasher.hash(probe), probe_addr, len);
    let mut emptied = 0;
    for index in 0.. {
        let key = format!("round:{index:06}").into_bytes();
        let hash = hasher.hash(&key);
        match table.lookup(&key, hash, &[]) {
            inf_store::TieredLookup::Cold(addr) => {
                let at = addr.to_raw();
                if at >= first.base.to_raw() && at < first.base.to_raw() + first.data_len {
                    table.delete(hash, addr, len);
                    emptied += 1;
                }
            }
            inf_store::TieredLookup::Ram(_) => {}
            inf_store::TieredLookup::Miss => break,
        }
    }
    assert!(emptied > 0, "engagement: the first sealed file held records");
    table.begin_ckpt_walk(1);
    table.end_ckpt_walk();
    let flush = &cell.nth(0).flush;
    assert_eq!(table.retire_scan(1, flush), 1, "engagement: checkpoint 1 marks the file");
    let before = retirement_state(&cell);
    assert!(before.1.contains(&first.id), "engagement: the file's handle is held");
    let room = Cell::new(0);
    cell.maintain_ns(&mut ks, 0, NO_DURABLE, true, 0, &mut TaskRoom::new(ROOMY, &room))
        .expect("MAINTAIN");
    for turn in 0..4 {
        cell.retire_walk(Nanos(turn), |_| true, |_| true);
        cell.step_worker();
    }
    assert_eq!(retirement_state(&cell), before, "an aborted swap moved an owner");
    assert!(on_disk(&cell, &first.path), "an aborted swap's file stays on the disk");
    let table = ks.tiered_store_mut(NsId(16)).expect("materialized");
    assert_eq!(table.retire_scan(1, &cell.nth(0).flush), 1, "the abort cleared the mark");
    cell.commit_retirement(&mut ks);
    let (sealed, handles, retiring, _) = retirement_state(&cell);
    assert!(!sealed.contains(&first.id), "the commit takes the file out of the catalog");
    assert!(!handles.contains(&first.id), "the commit takes its handle with it");
    assert_eq!(retiring, 1, "the file and its handle join the list");
    let turns = cell.drain_until_quiet(Nanos(10), TURNS_MAX);
    assert!(turns < TURNS_MAX, "the walk settles within {TURNS_MAX} turns");
    assert!(!on_disk(&cell, &first.path), "the later swap's commit retires the file");
    assert_eq!(cell.retire_gauges().stats.files_retired, 1);
}

/// A standalone sim-disk cell with `namespaces` tiered namespaces, ids from
/// 16, each at its own position (the lowest Vacant one, in creation order),
/// and `files[i]` tier files on the disk retiring on namespace `i`'s list,
/// ids from `first_id[i]`, each handle closed. Returns the cell and every
/// namespace's paths.
fn retiring_namespaces(
    namespaces: usize,
    files: impl Fn(usize) -> u32,
    first_id: impl Fn(usize) -> u32,
) -> (Standalone<SimDisk>, Vec<Vec<PathBuf>>) {
    let mut cell = TierCell::standalone(SimDisk::new(), 0, PathBuf::from("/shard-0"), census());
    let mut paths = Vec::new();
    for index in 0..namespaces {
        let ns = NsId(16 + u32::try_from(index).expect("at most 64"));
        cell.create_ns(ns, &spec());
        let at = cell.live().position(|t| t.ns == ns).expect("installed");
        let cold = cell.nth(at).dir.join("cold");
        cell.fs.create_dir_all(&cold).expect("the cold directory");
        let mut own = Vec::new();
        for id in first_id(index)..first_id(index) + files(index) {
            let path = cold.join(inf_log::tier_file_name(id));
            drop(cell.fs.create_tier(&path, TierIoMode::Buffered).expect("a tier file"));
            let meta = TierFileMeta {
                id,
                base: LogicalAddr::from_raw(u64::from(id) << 20).expect("fits"),
                data_len: 1 << 20,
                reason: inf_log::SealReason::Capacity,
                path: path.clone(),
            };
            cell.retire_for_test(at, meta);
            own.push(path);
        }
        paths.push(own);
    }
    (cell, paths)
}

/// The walk moves its start past each turn's first position (ADR-0156 D4):
/// position 0 holds 64 owners every one of which a queued cold read pins,
/// position 1 one eligible owner. The first turn begins both lists' passes;
/// the second starts at position 1 and offers its owner, though position
/// 0's 64 visits alone would spend a turn that began at 0.
#[test]
fn a_pending_position_behind_sixty_four_pinned_owners_is_offered_by_the_second_turn() {
    const PINNED: u32 = 64;
    const ELIGIBLE_ID: u32 = 1_000;
    let (mut cell, paths) = retiring_namespaces(
        2,
        |index| if index == 0 { PINNED } else { 1 },
        |index| {
            if index == 0 { 0 } else { ELIGIBLE_ID }
        },
    );
    let cold = cell.cold.clone().expect("the cell's cold engine");
    let class = inf_runtime::ReadClass::Foreground;
    let waits: Vec<_> = (0..PINNED)
        .map(|id| {
            let key = pin_key(NsId(16), id);
            cold.enqueue(-1, key, 0, inf_log::TIER_FRAME_BYTES, class, 0).expect("queued")
        })
        .collect();
    cell.retire_walk(Nanos(0), |_| true, |_| true);
    assert_eq!(cell.retire_gauges().jobs_out, 0, "the first turn begins both passes");
    cell.retire_walk(Nanos(1), |_| true, |_| true);
    let offered = cell.retire_gauges().jobs_out;
    cell.step_worker();
    drop(waits);
    assert_eq!(offered, 1, "HEAD_STUCK: position 1's owner was not offered by the second turn");
    assert!(!on_disk(&cell, &paths[1][0]), "the worker unlinked position 1's file");
    assert_eq!(cell.retiring_at(0), PINNED as usize, "position 0's pinned owners stay listed");
}

/// Sixty-four Draining positions at once (ADR-0156 D4): every position
/// granted, each with one retiring owner, every namespace dropped. Each turn
/// makes at most 8 offers and 64 visits and examines at most 64 owners; the
/// start moves each turn, so every position drains and publishes its receipt
/// within the bound ⌈64 / 8⌉ + 5 turns of the lone cell, with the worker
/// stepped after each turn.
#[test]
fn sixty_four_draining_positions_drain_at_eight_offers_a_turn() {
    const POSITIONS_HELD: usize = 64;
    const TURNS_MAX: u64 = 64 / 8 + 5;
    let (mut cell, paths) = retiring_namespaces(POSITIONS_HELD, |_| 1, |_| 0);
    for index in 0..POSITIONS_HELD {
        cell.drop_ns(NsId(16 + u32::try_from(index).expect("at most 64")));
    }
    assert_eq!(cell.draining().0, POSITIONS_HELD, "engagement: every position Draining");
    let mut turns = 0;
    while cell.draining().0 > 0 && turns < TURNS_MAX {
        let units = cell.retire_walk(Nanos(turns), |_| true, |_| true);
        let offered = cell.retire_gauges().jobs_out;
        assert!(units <= 64, "turn {turns}: {units} visits, above 64");
        assert!(cell.walk_examined() <= 64, "turn {turns}: above 64 owners examined");
        assert!(offered <= 8, "turn {turns}: {offered} offers, above 8");
        cell.step_worker();
        turns += 1;
    }
    assert_eq!(cell.draining().0, 0, "every Draining position drained in {TURNS_MAX} turns");
    assert!(paths.iter().flatten().all(|path| !on_disk(&cell, path)), "every file is gone");
}

/// One pass of the seal's drive at pass `index` past the fill's clock, the
/// op at `fail` failed: the writes, their device bytes and the barriers
/// handed to the disk.
fn seal_pass(
    cell: &mut TierCell<SimDisk>,
    ks: &mut Keyspace,
    admission: &mut Recording<BudgetAdmission>,
    index: u64,
    fail: Option<usize>,
) -> (u64, u64, u64) {
    const AFTER_FILL_NS: u64 = 1 << 40;
    let now = AFTER_FILL_NS + index * 10_000_000;
    admission.inner.0.refill(Nanos(now));
    let ops = pass(cell, ks, now / 1_000, admission);
    let barriers = ops.iter().filter(|op| is_barrier(op)).count() as u64;
    let writes = ops.len() as u64 - barriers;
    (writes, complete_ops_failing(cell, ops, fail), barriers)
}

/// Inserts 200 B values under `prefix`'s keys into `table` until it has
/// sealed `seal_steps` more times, about a page a step.
fn fill_more(table: &mut inf_store::TieredTable, prefix: &str, seal_steps: u32) {
    let hasher = KeyHasher::default();
    let mut sealed = 0;
    for index in 0u32.. {
        if sealed == seal_steps {
            break;
        }
        let key = format!("{prefix}:{index:06}").into_bytes();
        table.insert(&key, &[0x5A; 200], hasher.hash(&key)).expect("fits the window");
        if table.demote_due() && table.seal_slice() > 0 {
            sealed += 1;
        }
    }
}

/// A cell whose one namespace holds an active tier file with a partial last
/// frame, and the watermark a walk latched above that file's base.
fn active_file_under_a_walk() -> (Standalone<SimDisk>, Keyspace, Recording<BudgetAdmission>, u64) {
    let mut cell = TierCell::standalone(SimDisk::new(), 0, PathBuf::from("/shard-0"), census());
    cell.create_ns(NsId(16), &spec());
    let mut ks = sealed_backlog(3);
    let mut admission = Recording { inner: plane_budget(reference_model(), 2), offers: Vec::new() };
    // Two rounds: the claim rule confirms the first one's end once the
    // second's full frames cover it, so the walk's watermark is inside the file.
    flush_to_idle(&mut cell, &mut ks, &mut admission, 10_000_000, 1_000);
    fill_more(ks.tiered_store_mut(NsId(16)).expect("materialized"), "second", 4);
    flush_to_idle(&mut cell, &mut ks, &mut admission, 10_000_000, 1_000);
    let table = ks.tiered_store_mut(NsId(16)).expect("materialized");
    let watermark = table.begin_ckpt_walk(1).to_raw();
    table.end_ckpt_walk();
    let (_, base, data_len, ..) = cell.nth(0).flush.active().expect("engagement: an active file");
    assert!(base.to_raw() < watermark, "engagement: the file holds an address below the watermark");
    assert!(
        !data_len.is_multiple_of(inf_log::TIER_FRAME_DATA as u64),
        "engagement: the file ends in a partial frame, which only a seal claims"
    );
    (cell, ks, admission, watermark)
}

/// A commit over an active file names it sealed and whole (ADR-0247 D3):
/// the request marks the file, the namespace's next round writes its
/// partial last frame and its footer under one barrier, and only then does
/// the unit name it, at the length its own footer states. The seal's cost
/// is measured here against its bound: two blocks and one barrier a
/// namespace a commit, and one more file. The file takes no append after
/// the mark: the next flush opens a file at or above the watermark, which
/// this commit leaves to the next.
#[test]
fn a_commit_over_an_active_file_names_it_sealed_and_whole() {
    let (mut cell, mut ks, mut admission, watermark) = active_file_under_a_walk();
    let (active_id, ..) = cell.nth(0).flush.active().expect("the active file");
    let flushed_before = ks.tiered_store(NsId(16)).expect("materialized").space().flushed();
    assert_eq!(cell.commit_seals_owed(), 0, "nothing is owed before a commit asks");
    assert_eq!(cell.request_commit_seal(&ks, 2), 0, "its walk did not cover the namespace");
    assert_eq!(cell.commit_seals_owed(), 0, "so that commit marks no file");
    assert_eq!(cell.request_commit_seal(&ks, 1), 1, "the commit asks one seal");
    assert_eq!(cell.request_commit_seal(&ks, 1), 1, "asked again, it is the same seal");
    let (mut writes, mut bytes, mut barriers) = (0u64, 0u64, 0u64);
    for index in 0..8 {
        if cell.commit_seals_owed() == 0 {
            break;
        }
        let (w, b, s) = seal_pass(&mut cell, &mut ks, &mut admission, index, None);
        (writes, bytes, barriers) = (writes + w, bytes + b, barriers + s);
    }
    assert_eq!(cell.commit_seals_owed(), 0, "the seal's round completed");
    assert_eq!((writes, bytes, barriers), (2, 2 * TIER_FRAME_BYTES as u64, 1), "the seal's cost");

    let t = cell.nth(0);
    let table = ks.tiered_store(NsId(16)).expect("materialized");
    assert!(t.flush.active().is_none(), "a marked file is sealed, and nothing is active");
    let section = table.tier_manifest(16, &t.flush);
    let named = *section.files.last().expect("the unit names the file");
    assert_eq!(named.id, active_id, "the unit names the file the commit sealed");
    let meta = t.flush.sealed().last().expect("the sealed file's entry");
    let (header, footer) = inf_log::tier::probe_tier_file(&cell.fs, &meta.path).expect("probe");
    let footer = footer.expect("a named file has a footer");
    assert_eq!(footer.reason, inf_log::tier::SealReason::Commit);
    assert_eq!((header.identity.base.to_raw(), footer.data_len), (named.base, named.durable_len));
    assert!(named.end() >= watermark, "every address below the watermark is in a named file");
    assert!(table.space().flushed() > flushed_before, "the seal claims the partial last frame");
    assert_eq!(named.end(), table.space().flushed().to_raw(), "the file is named whole");

    fill_more(ks.tiered_store_mut(NsId(16)).expect("materialized"), "third", 2);
    flush_to_idle(&mut cell, &mut ks, &mut admission, 10_000_000, 1_000);
    let t = cell.nth(0);
    let (next_id, next_base, ..) = t.flush.active().expect("the next flush opens a file");
    assert_ne!(next_id, active_id);
    assert!(next_base.to_raw() >= watermark, "a file made after the mark is above the watermark");
    assert_eq!(cell.commit_seals_owed(), 0, "and is not this commit's to seal");
    let table = ks.tiered_store(NsId(16)).expect("materialized");
    assert_eq!(table.tier_manifest(16, &t.flush).files, section.files, "the commit leaves it");
}

/// A commit's seal does not wait for the namespace's traffic to end
/// (ADR-0247 D3): a span due at the mark goes to a new file, and the round
/// that carries it seals the marked one at the length it had.
#[test]
fn a_marked_file_takes_no_span_that_is_due_beside_its_seal() {
    let (mut cell, mut ks, mut admission, _) = active_file_under_a_walk();
    let (marked, base, len, ..) = cell.nth(0).flush.active().expect("the active file");
    fill_more(ks.tiered_store_mut(NsId(16)).expect("materialized"), "beside", 4);
    assert_eq!(cell.request_commit_seal(&ks, 1), 1, "the commit asks one seal");
    for index in 0..8 {
        seal_pass(&mut cell, &mut ks, &mut admission, index, None);
    }
    let flush = &cell.nth(0).flush;
    let (next, next_base, ..) = flush.active().expect("engagement: the span is in a file");
    assert_ne!(next, marked, "the marked file took the span");
    assert_eq!(next_base.to_raw(), base.to_raw() + len, "the span begins where the mark ended");
    let sealed = flush.sealed().last().map(|m| (m.id, m.data_len, m.reason));
    assert_eq!(sealed, Some((marked, len, inf_log::tier::SealReason::Commit)));
    assert_eq!(cell.commit_seals_owed(), 0, "and the commit waits no longer");
}

/// A retry's wait for the budget is counted from the pass that made it
/// ready: the refusal's own where no commit waits, the back-off's last where
/// one does.
#[test]
fn a_retrys_wait_for_the_budget_begins_when_it_is_ready() {
    const PASS_US: u64 = 10_000;
    for (commit, hold) in [(false, 0), (true, u64::from(RETRY_BACKOFF_SLICES))] {
        let (mut cell, mut ks, mut admission, _) = active_file_under_a_walk();
        if commit {
            assert_eq!(cell.request_commit_seal(&ks, 1), 1, "the commit asks one seal");
        } else {
            fill_more(ks.tiered_store_mut(NsId(16)).expect("materialized"), "waits", 2);
        }
        seal_pass(&mut cell, &mut ks, &mut admission, 0, Some(0));
        for index in 1..=hold {
            seal_pass(&mut cell, &mut ks, &mut admission, index, None);
        }
        assert!(cell.flush_stats.group_wait_us_max < 2 * PASS_US, "engagement: no longer wait yet");
        let mut refused = Scripted { grant: |_| false, offers: 0 };
        for index in hold + 1..hold + 3 {
            let now_us = ((1 << 40) + index * PASS_US * 1_000) / 1_000;
            assert!(
                pass(&mut cell, &mut ks, now_us, &mut refused).is_empty(),
                "nothing is granted"
            );
        }
        assert!(refused.offers > 0, "VACUOUS: the retry was never offered");
        let (writes, ..) = seal_pass(&mut cell, &mut ks, &mut admission, hold + 3, None);
        assert!(writes > 0, "the budget back, the retry is written");
        assert_eq!(cell.flush_stats.group_wait_us_max, 2 * PASS_US, "a commit waits: {commit}");
    }
}

/// A commit waits for no create (ADR-0247 D3): with records to flush and
/// every create of the next file refused, the marked file's seal lands and
/// the swap's gate is free. The span waits, and its refusal is the turn's.
#[test]
fn a_commits_seal_lands_while_every_create_is_refused() {
    let (mut cell, mut ks, mut admission, _) = active_file_under_a_walk();
    fill_more(ks.tiered_store_mut(NsId(16)).expect("materialized"), "waits", 2);
    assert_eq!(cell.request_commit_seal(&ks, 1), 1, "the commit asks one seal");
    inf_foundation::fault::arm(inf_log::fault::TIER_CREATE_FAIL, FaultSpec::Always);
    let mut refused_turns = 0u32;
    for index in 0..8u64 {
        let now = (1u64 << 40) + index * 10_000_000;
        admission.inner.0.refill(Nanos(now));
        advance_all(&mut cell, &mut ks, now / 1_000);
        let mut ops = Vec::new();
        let turn = cell.turn(&mut ks, now / 1_000, &mut ops, &mut admission);
        refused_turns += u32::from(turn.is_err());
        complete_ops_failing(&mut cell, ops, None);
    }
    assert!(inf_foundation::fault::fired(inf_log::fault::TIER_CREATE_FAIL) > 0, "VACUOUS");
    assert_eq!(cell.commit_seals_owed(), 0, "the commit waits for a file its seal does not need");
    assert!(refused_turns > 0, "the span's create is still refused, and said so");
    inf_foundation::fault::disarm(inf_log::fault::TIER_CREATE_FAIL);
}

/// A create that fails with its file made leaves the file in the residue
/// slot, and a round that seals the commit's file alone answers no refusal:
/// the walk is told of the file all the same.
#[test]
fn a_refused_creates_file_is_the_walks_though_the_round_seals_a_commits_file() {
    let (mut cell, mut ks, mut admission, _) = active_file_under_a_walk();
    fill_more(ks.tiered_store_mut(NsId(16)).expect("materialized"), "waits", 2);
    assert_eq!(cell.request_commit_seal(&ks, 1), 1, "the commit asks one seal");
    assert_eq!(cell.walk_pending(), 0, "engagement: the walk has nothing to offer");
    inf_foundation::fault::arm(inf_log::fault::TIER_CREATE_POST_FAIL, FaultSpec::Nth(1));
    let now = 1u64 << 40;
    admission.inner.0.refill(Nanos(now));
    let mut ops = Vec::new();
    let turn = cell.turn(&mut ks, now / 1_000, &mut ops, &mut admission);
    assert_eq!(inf_foundation::fault::fired(inf_log::fault::TIER_CREATE_POST_FAIL), 1, "VACUOUS");
    inf_foundation::fault::disarm(inf_log::fault::TIER_CREATE_POST_FAIL);
    turn.expect("the seal alone: the round answers no refusal");
    let empty = inf_log::flush::ResidueState::Empty;
    let held = cell.live().any(|t| t.flush.residue() != empty);
    assert!(held, "engagement: the refused create's file is owned");
    assert_ne!(cell.walk_pending(), 0, "the failed create's file is offered to nobody");
}

/// A write refused for want of room, the device's or a quota's, latches the
/// namespace's admission, so its clients are told; another errno does not.
/// The round's other writes fail with `EIO` beside it: the lack of room is
/// the one that is kept, whichever completes last.
#[test]
fn a_flush_out_of_room_latches_admission_whichever_errno_says_it() {
    use inf_store::DiskFullCause;
    let latched = Some(DiskFullCause::Device);
    let rows = [(libc::ENOSPC, latched), (libc::EDQUOT, latched), (EIO, None)];
    for (errno, want, first) in rows.into_iter().flat_map(|(e, w)| [(e, w, true), (e, w, false)]) {
        let (mut cell, mut ks, mut admission, _) = active_file_under_a_walk();
        fill_more(ks.tiered_store_mut(NsId(16)).expect("materialized"), "refused", 2);
        let now = |index: u64| (1u64 << 40) + index * 10_000_000;
        admission.inner.0.refill(Nanos(now(0)));
        advance_all(&mut cell, &mut ks, now(0) / 1_000);
        let mut ops = Vec::new();
        cell.turn(&mut ks, now(0) / 1_000, &mut ops, &mut admission).expect("the turn");
        assert!(ops.len() >= 2, "VACUOUS: {} writes, wanted one beside the refused", ops.len());
        let refused = |at: usize| Some(if (at == 0) == first { errno } else { EIO });
        complete_ops_refusing(&mut cell, ops, refused);
        advance_all(&mut cell, &mut ks, now(1) / 1_000);
        let table = ks.tiered_store_mut(NsId(16)).expect("materialized");
        assert_eq!(table.disk_full(), want, "errno {errno}, first {first}");
    }
}

/// A refused flush no commit waits for is tried again at the next pass
/// (ADR-0063 D4), and is no refusal of a seal.
#[test]
fn a_refused_flush_no_commit_waits_for_is_tried_at_the_next_pass() {
    let (mut cell, mut ks, mut admission, _) = active_file_under_a_walk();
    fill_more(ks.tiered_store_mut(NsId(16)).expect("materialized"), "refused", 2);
    let retries_before = cell.flush_stats.write_retries;
    let (writes, ..) = seal_pass(&mut cell, &mut ks, &mut admission, 0, Some(0));
    assert!(writes > 0, "VACUOUS: nothing was refused");
    let (writes, ..) = seal_pass(&mut cell, &mut ks, &mut admission, 1, None);
    assert_eq!(cell.flush_stats.write_retries, retries_before + 1, "engagement: one retry");
    assert!(writes > 0, "the retry is offered at the pass that reads the refusal");
    assert_eq!(cell.commit_seals_owed(), 0, "no commit asked");
    assert_eq!(cell.commit_seal_refused(), None, "a flush's refusal is not a seal's");
}

/// A seal whose write fails keeps its commit waiting, names its refusal, and
/// lands by the round's retry, which the back-off holds: nothing of the round
/// is offered meanwhile, and the unit names the file once the retried round's
/// barrier is done.
#[test]
fn a_failed_seal_write_holds_the_commit_until_its_retry_lands() {
    let (mut cell, mut ks, mut admission, _) = active_file_under_a_walk();
    assert_eq!(cell.request_commit_seal(&ks, 1), 1, "the commit asks one seal");
    let retries_before = cell.flush_stats.write_retries;
    assert_eq!(cell.commit_seal_refused(), None, "nothing is refused before a write is");
    seal_pass(&mut cell, &mut ks, &mut admission, 0, Some(0));
    let waited = cell.flush_stats.group_wait_us_max;
    // The pass after the refusal reads it; the retry then waits its slices.
    let hold = u64::from(RETRY_BACKOFF_SLICES);
    for index in 1..=hold {
        let (writes, _, barriers) = seal_pass(&mut cell, &mut ks, &mut admission, index, None);
        assert_eq!((writes, barriers), (0, 0), "pass {index}: a held retry offers nothing");
        assert_eq!(cell.commit_seals_owed(), 1, "pass {index}: the seal is owed until its barrier");
        assert!(cell.commit_seal_refused().is_some(), "pass {index}: the refusal is named");
    }
    let (writes, ..) = seal_pass(&mut cell, &mut ks, &mut admission, hold + 1, None);
    assert!(writes > 0, "the back-off over, the retry is offered");
    assert_eq!(cell.flush_stats.group_wait_us_max, waited, "a back-off is no wait for the budget");
    let (_, _, barriers) = seal_pass(&mut cell, &mut ks, &mut admission, hold + 2, None);
    assert_eq!((barriers, cell.commit_seals_owed()), (1, 1), "the barrier's completion is unread");
    assert_eq!(cell.commit_seal_refused(), None, "a seal whose writes landed is not refused");
    for index in hold + 3..hold + 8 {
        seal_pass(&mut cell, &mut ks, &mut admission, index, None);
    }
    assert_eq!(cell.commit_seal_refused(), None, "the writes landed");
    assert_eq!(cell.flush_stats.write_retries, retries_before + 1, "engagement: one retry");
    assert_eq!(cell.commit_seals_owed(), 0, "the retried seal landed");
    let t = cell.nth(0);
    let table = ks.tiered_store(NsId(16)).expect("materialized");
    let section = table.tier_manifest(16, &t.flush);
    assert_eq!(section.files.len(), t.flush.sealed().len(), "every sealed file is named whole");
}
