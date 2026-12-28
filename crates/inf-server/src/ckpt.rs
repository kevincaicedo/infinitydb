//! Per-cell fuzzy-checkpoint driver state (M2-S10, ADR-0221 D10): the phase
//! machine `DurableCell::ckpt_slice` advances in bounded MAINTAIN slices
//! under the `GroupClass::Checkpoint` deficit. The owning cell walks its
//! own stores (L1) with the resize-stable post-image cursor, streams
//! sections through the S05 driver ops (never a blocking data write on the
//! loop — ADR-0221 D10), and publishes `ckpt-N.ick.new → ckpt-N.ick` with
//! rename + dir-fsync once the completion fdatasync lands.
//!
//! Failure policy: a checkpoint I/O error **aborts the checkpoint**, never
//! the process — nothing was acked against it and the previous checkpoint
//! (and the whole log) stay valid; the milestone risk table's
//! "checkpoints abort cleanly" rule. This is deliberately narrower than
//! the log path's §8.4 fail-stop.

use std::io;
use std::os::fd::RawFd;
use std::path::{Path, PathBuf};

use inf_alloc::AlignedBox;
use inf_foundation::KeyHashId;
use inf_foundation::time::Nanos;
use inf_log::ckpt::{ICK_BLOCK_ALIGN, ick_file_name, ick_staging_file_name, parse_ick_file_name};
use inf_log::fs::DueUnlink;
use inf_log::fs::{SegmentDir, SegmentFile, SegmentFs};
use inf_log::{CkptConfig, IckStream, Lsn, RecoveredUnit, SectionLease, SegmentId, StagedAt};
use inf_runtime::lines::say;
use inf_runtime::{CompletionToken, TokenClass};
use inf_store::{Keyspace, LandingOwed};

use crate::durable::{DurableThrough, ImageEnd};

mod image;
mod pressure;

pub(crate) use image::{AbandonedImage, CoveredImage, Landed, NamedImage, PendingImage};
use image::{Queued, RenamedIck, RenamedImage, StagedImage, Synced};
pub use pressure::PressureStats;
pub(crate) use pressure::{DiskNeed, PressurePace};

/// Entries pulled from the store per walk call: keeps the byte-budget
/// overshoot bounded by one call's emissions (the staging buffer absorbs
/// it — `IckStream` docs).
pub(crate) const SCAN_CHUNK_ENTRIES: usize = 32;

/// What begins a checkpoint (ADR-0236 R1), in the order they are asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CkptCause {
    /// A request: `INF.CKPT`, `BGSAVE`, or a stop's.
    Manual,
    /// The log's growth since the last begin, in bytes or in records.
    Interval,
    /// A tiered table under disk pressure that a landing would give something.
    DiskPressure(LandingOwed),
}

/// Where a checkpoint stands. One checkpoint in flight per cell, ever;
/// triggers during a walk latch `requested`, they never stack (ADR-0221
/// D13).
pub(crate) enum CkptPhase<File: SegmentFile> {
    Idle,
    /// The `ckpt-begin` marker is staged; its LSN resolves when LOG seals
    /// the covering frame (`DurableCell::seal_log`).
    AwaitBeginLsn {
        id: u64,
        at: StagedAt,
    },
    /// Begin LSN known; the next slice creates the `.ick.new` file.
    Begun {
        id: u64,
        begin_lsn: Lsn,
    },
    Stream(Box<Streaming<File>>),
}

/// How far a stream's end has come. Every state past the footer's push holds
/// the image's end, so no finished image is without one (ADR-0221 D1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Finish {
    /// Sections are still pushed.
    Streaming,
    /// The footer is pushed, once every phase emitted its last.
    Footer(ImageEnd),
    /// The completion fdatasync is in flight.
    Syncing(ImageEnd),
    /// It landed: the `.ick.new` is whole and durable.
    Synced(ImageEnd),
}

/// The log's sync the footer asked for, from its push to the image's end
/// durable: the interval the swap's own barriers overlap (ADR-0221 D2). An
/// attempt that ends keeps its interval, to its end durable or to the next
/// footer, whichever is first: its sync was asked and is counted.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct EndSync {
    owed: Option<(ImageEnd, Nanos)>,
    ns_sum: u64,
}

impl EndSync {
    pub fn pushed(&mut self, end: ImageEnd, now: Nanos) {
        if let Some((_, pushed)) = self.owed.replace((end, now)) {
            self.ns_sum += now.saturating_sub(pushed).0;
        }
    }

    /// Read once a MAINTAIN, the resolution of the sum.
    pub fn observed(&mut self, durable: Option<DurableThrough>, now: Nanos) {
        let Some((end, pushed)) = self.owed else { return };
        if durable.is_some_and(|durable| end.covered_by(durable)) {
            self.ns_sum += now.saturating_sub(pushed).0;
            self.owed = None;
        }
    }

    pub fn ns_sum(&self) -> u64 {
        self.ns_sum
    }
}

/// Active streaming state. Boxed: it exists only while a checkpoint runs,
/// and moving the box never moves the `IckStream` buffers' heap storage
/// (the `StableBytes` custody argument — `log_bytes.rs`).
pub(crate) struct Streaming<File: SegmentFile> {
    pub id: u64,
    pub begin_lsn: Lsn,
    /// Pacing base (injected clock): the walk may have streamed at most
    /// `stream_bytes_per_sec × elapsed` by any instant (ADR-0221 D11).
    pub opened_at: inf_foundation::time::Nanos,
    /// Record bytes streamed so far (the pacing numerator).
    pub streamed_bytes: u64,
    pub stream: IckStream,
    /// Keeps the fd alive for the driver ops; dropped at publish/abort
    /// (never read — its job is ownership).
    #[allow(dead_code, reason = "ownership only: the fd lives as long as the driver ops")]
    pub file: File,
    pub fd: RawFd,
    /// Durable namespaces captured at stream open, ascending id. Namespaces
    /// created later have every record above `begin_lsn` — tail-covered.
    pub ns_ids: Vec<u32>,
    pub ns_idx: usize,
    pub cursor: u64,
    /// The in-chain resume inside `cursor`'s home group (ADR-0117 D2):
    /// `Some` only after an image was refused for the section bound —
    /// the next slice re-enters that group at exactly that entry.
    pub resume: Option<inf_store::ChainPos>,
    /// Sections this walk sealed for the section bound (folded into
    /// `CkptStats::bound_splits` at publish).
    pub bound_splits: u64,
    /// Tiered-namespace walk sub-pass (M4-S26, ADR-0057 D1/D3): 0 =
    /// address refs, 1 = RAM images, 2 = live-set + blob-ref sections +
    /// walk end + retirement scan. Section classes never mix inside a
    /// pass, so class seals happen only at pass boundaries.
    pub tier_pass: u8,
    pub walk_done: bool,
    /// The last slice stopped at the weight of its visits alone: it pushed no
    /// write, so no completion wakes the cell for the next one.
    pub stopped_at_visits: bool,
    /// The stream opened v2 — sidecar emission is representable
    /// (M4.5-S06; an index converging mid-walk on a v1 stream waits
    /// for the next checkpoint).
    pub v2: bool,
    /// Sidecar emission plan (M4.5-S06, ADR-0250 D1): captured once
    /// when the record walk completes — converged, non-degraded
    /// indexes on the captured durable namespaces. `None` until then.
    pub sidecar_plan: Option<Vec<inf_log::ckpt::IdxSidecarMeta>>,
    /// Position in the plan; the entries below it are finished or
    /// abandoned.
    pub sidecar_at: usize,
    /// The current index's re-seek walk cursor (owns its resume pair —
    /// nothing borrowed across slices, the S01 freeze).
    pub sidecar_cursor: inf_store::OrderedCursor,
    /// Pairs emitted for the current index (the ordinal counter and
    /// the FINAL total).
    pub sidecar_emitted: u64,
    /// Every plan entry emitted or abandoned — the footer may stage.
    pub sidecar_done: bool,
    pub finish: Finish,
    /// The canary's end: the last durable seq at the walk's end.
    #[cfg(inf_canary_ckpt_end_at_images)]
    pub images_end: Option<ImageEnd>,
    /// The queued driver write's lease (at most one — the stream enforces
    /// it; released in the REAP arm).
    pub in_flight: Option<SectionLease>,
    pub write_seq: u64,
}

/// Cumulative checkpoint gauges (S21 vocabulary, cell-local).
#[derive(Copy, Clone, Debug, Default)]
pub struct CkptStats {
    pub completed: u64,
    pub aborted: u64,
    /// The last checkpoint whose name is durable (0 before the first).
    pub last_id: u64,
    /// F-L03-04 witness (ADR-0057 A3): publications that walked some
    /// tiered table under an older checkpoint id — a leaked pin reused.
    /// Counted by the driver at publish; sticky.
    pub walks_behind: u64,
    /// ADR-0117 D1/D2: sections sealed because the next image would
    /// have breached the section bound (the walk resumed at that
    /// image). Zero unless a chunk sums past the bound — or the DST
    /// lowers the bound; its engagement witness.
    pub bound_splits: u64,
    /// MAINTAIN slices that found a checkpoint due and no place for its
    /// begin marker: the ring full, or no segment for the marker's frame
    /// (ADR-0221 D3). The begin waits, and nothing is staged.
    pub begins_unplaced: u64,
    /// Attempts that began at the marker an ended attempt left (ADR-0221 D3).
    pub marker_reuses: u64,
    /// 1 when the staging mode in force is `Buffered` (ADR-0088 D3 as
    /// amended) — the disclosed fallback, probed at boot or downgraded
    /// in-band (`io_mode_downgrades`, 0 or 1 per cell life).
    pub io_mode_buffered: u64,
    pub io_mode_downgrades: u64,
    /// The same checkpoint's: when it was renamed, and its begin.
    pub last_unix_ms: u64,
    pub last_begin_lsn: u64,
    /// Live checkpoint-buffer domain bytes (0 when idle — L5).
    pub buffer_bytes: u64,
    /// M4.5-S36 (ADR-0088 D4/D7): on-disk bytes of every published
    /// checkpoint, the last one's, the v3 padding inside them, the
    /// derived trigger interval, and records staged since the current
    /// (or last) begin — the write-amplification and trigger observables.
    pub bytes_total: u64,
    pub bytes_last: u64,
    pub padding_bytes: u64,
    pub interval_bytes: u64,
    pub records_since_begin: u64,
    /// ADR-0178 D5: the longest injected-time wait of one checkpoint
    /// block on the device budget, first offer to `Now`, this cell's
    /// life — the pending block's age at this cell's last MAINTAIN entry
    /// included, whether or not that slice offered it.
    pub block_wait_ns_max: u64,
    /// The checkpoints that disk pressure began (ADR-0236 A2.3).
    pub pressure: PressureStats,
}

/// One checkpoint block's wait on the device budget (ADR-0178 D5): the
/// walk offers a block every slice until the budget answers `Now`.
/// Injected time; the source of `CkptStats::block_wait_ns_max`.
#[derive(Copy, Clone, Debug, Default)]
pub(crate) struct BlockWait {
    /// The pending block's first offer; `None` while no block waits.
    offered_at: Option<Nanos>,
    /// The pending block's age at the last offer or observation.
    age_ns: u64,
    /// The longest ended wait.
    max_ns: u64,
}

impl BlockWait {
    /// A block is offered at `now`; its first offer starts the wait.
    pub(crate) fn offered(&mut self, now: Nanos) {
        self.offered_at.get_or_insert(now);
        self.observed(now);
    }

    /// The cell's clock reached `now`: a pending block has waited that
    /// long, offered this slice or not. A slice the scheduler withholds
    /// from the checkpoint makes no offer, and the block still waits.
    pub(crate) fn observed(&mut self, now: Nanos) {
        if let Some(first) = self.offered_at {
            self.age_ns = now.saturating_sub(first).0;
        }
    }

    /// The pending block issued, or its checkpoint aborted: the wait ends.
    pub(crate) fn ended(&mut self) {
        self.max_ns = self.max_ns.max(self.age_ns);
        self.offered_at = None;
        self.age_ns = 0;
    }

    /// The longest wait, a pending block's age included.
    fn max_ns(&self) -> u64 {
        self.max_ns.max(self.age_ns)
    }
}

/// How the `.ick.new` staging file is written (ADR-0088 D3 as amended
/// 2026-08-21): `Direct` is the design (`O_DIRECT`, no page-cache lump);
/// `Buffered` is the **probed** fallback where the filesystem or platform
/// refuses `O_DIRECT` (macOS, some Linux filesystems) — the same v3
/// container, aligned blocks and all, on a buffered fd. Decided once per
/// cell at boot by creating a probe file in the ckpt dir, **writing one
/// aligned block to it and syncing it** (an open can succeed where the
/// first direct write is refused — the review of `2cb6074`), then
/// removing it; never per checkpoint (a per-checkpoint failure would
/// retry every slice and never complete — the unbounded-retained-log
/// posture the review named). One in-band rule backs the probe: a
/// checkpoint op refused with `EINVAL` under `Direct` downgrades the cell
/// to `Buffered` for good and retries at once — a refusal the probe could
/// not see (a per-write constraint) never loops; a real error (`EIO`,
/// `ENOSPC`) aborts with the ordinary backoff and never changes the
/// mode. Disclosed: a boot line, INFO `ckpt_io_mode`, and
/// `ckpt_io_mode_downgrades`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum CkptIoMode {
    Direct,
    Buffered,
}

/// MAINTAIN slices between a checkpoint's abort or abandon and the next
/// trigger: a persistent create or I/O fault otherwise re-fires the trigger
/// every slice.
const ABORT_BACKOFF_SLICES: u32 = RETRY_BACKOFF_SLICES;

/// The begin marker of an attempt that ended before its commit (ADR-0221 D3):
/// the next attempt begins there and stages none, while no record follows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct KeptMarker {
    begin_lsn: Lsn,
    /// Records staged in this life through the marker.
    records_through: u64,
}

pub(crate) struct CkptCell<F: SegmentFs> {
    pub cfg: CkptConfig,
    dir: PathBuf,
    cell: u16,
    fs: F,
    io_mode: CkptIoMode,
    /// In-band `Direct` → `Buffered` downgrades (ADR-0088 D3 as amended):
    /// 0 or 1 per cell life, surfaced as `ckpt_io_mode_downgrades`.
    io_mode_downgrades: u64,
    /// Slices left before an aborted checkpoint may be retried.
    backoff_slices: u32,
    next_id: u64,
    /// Manual trigger latch (`INF.CKPT` via the control handle — S20).
    pub requested: bool,
    /// The checkpoint in flight was begun for a manual request: an abort
    /// re-arms `requested`, so `INF.CKPT WAIT` is
    /// answered by the retry instead of hanging until the bytes trigger.
    serving_request: bool,
    /// Latest `INF.CKPT` request epoch seen (M2-S20) — recorded at
    /// request, consumed into `epoch_in_flight` when an attempt begins,
    /// published to the control board at the MANIFEST commit.
    pub req_epoch: u64,
    pub epoch_in_flight: u64,
    /// `CommitStats::frame_bytes_queued` — on-disk frame bytes, header,
    /// trailer and v3 padding included (ADR-0088 D4; ADR-0086 D3's
    /// obligation) — at the last completed checkpoint's **begin**: the
    /// bytes-since trigger base. Begin, not publish: a paced walk
    /// (ADR-0221 D11) can lag a write burst by a full dataset, and rebasing
    /// at publish would let everything staged mid-walk escape the
    /// trigger — an unbounded retained log if writes then quiesce.
    pub bytes_at_last: u64,
    /// The frame-bytes total captured when the current checkpoint's
    /// begin marker was staged (becomes `bytes_at_last` at publish).
    pub bytes_at_begin: u64,
    /// Records staged at the last begin — the record-cap trigger base
    /// (recovery is bound by record count, ADR-0088 D4).
    pub records_at_last: u64,
    pub records_at_begin: u64,
    /// The canary's end: the seq of the marker the attempt began at.
    #[cfg(inf_canary_ckpt_begin_gate)]
    pub marker_seq: u64,
    /// Footers pushed: the canary's engagement, as none asks for a sync.
    #[cfg(inf_canary_ckpt_footer_owes_no_sync)]
    pub footers: u64,
    /// The marker an ended attempt left to the next. A commit spends its
    /// own; a life's first attempt stages one.
    kept_marker: Option<KeptMarker>,
    /// The derived interval in force (`CkptConfig::derive_interval` of
    /// the last checkpoint's bytes; the floor before the first).
    pub interval_bytes: u64,
    pub phase: CkptPhase<F::File>,
    /// The pending block's budget wait (ADR-0178 D5).
    pub block_wait: BlockWait,
    pub end_sync: EndSync,
    /// When disk pressure begins the next one.
    pub pressure: PressurePace,
    /// What the last attempt wrote to its file, landed or ended.
    attempt_bytes: u64,
    stats: CkptStats,
    /// The most index entries one MAINTAIN slice's full steps visited in tiered
    /// tables, this cell's life: what a slice is bounded by where it stages
    /// nothing. Beside the gauges, which every turn copies: a test reads it.
    slice_visits_max: u64,
}

impl<F: SegmentFs> CkptCell<F> {
    /// Scans the cell's ckpt dir for the next id (boot-time listing — the
    /// rotor-prealloc metadata class). `.ick.new` orphans from a crashed
    /// walk are left in place; S11's manifest GC owns their removal.
    pub fn new(fs: F, dir: PathBuf, cell: u16, cfg: CkptConfig) -> io::Result<CkptCell<F>> {
        #[allow(
            clippy::disallowed_methods,
            reason = "listing: ckpt/: the named checkpoint, ones a cut left and .ick.new orphans"
        )]
        let next_id = fs
            .list_dir(&dir)?
            .iter()
            .filter_map(|name| parse_ick_file_name(name))
            .max()
            .map_or(1, |max| max + 1);
        let io_mode = probe_direct(&fs, &dir, cell)?;
        Ok(CkptCell {
            cfg,
            dir,
            cell,
            fs,
            io_mode,
            io_mode_downgrades: 0,
            backoff_slices: 0,
            next_id,
            requested: false,
            serving_request: false,
            req_epoch: 0,
            epoch_in_flight: 0,
            bytes_at_last: 0,
            bytes_at_begin: 0,
            records_at_last: 0,
            records_at_begin: 0,
            #[cfg(inf_canary_ckpt_begin_gate)]
            marker_seq: 0,
            #[cfg(inf_canary_ckpt_footer_owes_no_sync)]
            footers: 0,
            kept_marker: None,
            interval_bytes: cfg.derive_interval(0),
            phase: CkptPhase::Idle,
            block_wait: BlockWait::default(),
            end_sync: EndSync::default(),
            pressure: PressurePace::default(),
            attempt_bytes: 0,
            stats: CkptStats::default(),
            slice_visits_max: 0,
        })
    }

    /// The id the next checkpoint will carry.
    pub fn pending_id(&self) -> u64 {
        self.next_id
    }

    /// A MAINTAIN slice ended whose full steps over tiered tables visited so
    /// many index entries.
    pub(crate) fn note_slice_visits(&mut self, visits: u64) {
        self.slice_visits_max = self.slice_visits_max.max(visits);
    }

    pub(crate) fn slice_visits_max(&self) -> u64 {
        self.slice_visits_max
    }

    /// Whether the walk's next slice waits for nothing but a turn: the last one
    /// stopped at its visits (ADR-0221 D11).
    pub(crate) fn walk_waits_for_a_turn(&self) -> bool {
        matches!(&self.phase, CkptPhase::Stream(st) if st.stopped_at_visits)
    }

    /// Whether the attempt in flight, from the step that stages its begin
    /// marker to the one it ends in, has yet to begin its walk of the table
    /// whose latest walk began under `walked` (ADR-0260 D10). No id is used by
    /// two attempts, so an ended one leaves nothing to clear.
    pub fn walk_ahead(&self, walked: Option<u64>) -> bool {
        match &self.phase {
            CkptPhase::Idle => false,
            CkptPhase::AwaitBeginLsn { id, .. } | CkptPhase::Begun { id, .. } => {
                walked != Some(*id)
            }
            CkptPhase::Stream(st) => walked != Some(st.id),
        }
    }

    /// The staging-file I/O mode in force: probed at boot, downgraded at
    /// most once by [`abort_refused_direct`](Self::abort_refused_direct).
    #[cfg(test)]
    pub fn io_mode(&self) -> CkptIoMode {
        self.io_mode
    }

    /// A checkpoint op was refused with `EINVAL` under `Direct` (ADR-0088
    /// D3 as amended): the filesystem took the probe's aligned block but
    /// refuses this write — per-write constraints the probe cannot see.
    /// Downgrade the cell to `Buffered` for the rest of its life, abort
    /// the checkpoint, and clear the abort backoff so the next MAINTAIN
    /// slice retries immediately in the new mode; the trigger state is
    /// untouched. Under `Buffered` an `EINVAL` is an ordinary abort (the
    /// caller routes it there). Never silent: a log line and the
    /// `ckpt_io_mode_downgrades` counter.
    pub fn abort_refused_direct(&mut self, what: &str) {
        debug_assert_eq!(self.io_mode, CkptIoMode::Direct);
        self.io_mode = CkptIoMode::Buffered;
        self.io_mode_downgrades += 1;
        say(format!(
            "cell {}: checkpoint staging downgraded to buffered I/O — O_DIRECT {what} refused \
             (EINVAL) after the boot probe passed; v3 blocks stay aligned, retrying at once \
             (INFO ckpt_io_mode:buffered, ckpt_io_mode_downgrades:{})",
            self.cell, self.io_mode_downgrades
        ));
        self.abort(what, "EINVAL under O_DIRECT");
        self.backoff_slices = 0;
    }

    /// True while the staging mode is `Direct` — the caller's guard for
    /// routing an `EINVAL` to [`abort_refused_direct`](Self::abort_refused_direct).
    pub fn io_mode_direct(&self) -> bool {
        self.io_mode == CkptIoMode::Direct
    }

    /// One MAINTAIN slice of abort backoff elapsed; `true` while the
    /// trigger is still held.
    pub fn tick_backoff(&mut self) -> bool {
        if self.backoff_slices > 0 {
            self.backoff_slices -= 1;
            return true;
        }
        false
    }

    /// Trigger check (Idle only): manual request, the derived on-disk
    /// frame-bytes threshold or the record cap (ADR-0088 D4 — either
    /// bound alone lets the other shape's replay escape the boot gate), then a
    /// landing that the disk's pressure is owed (ADR-0236 A2).
    /// `interval_bytes = 0` (the floor) disables the interval cause alone,
    /// record cap included.
    pub fn should_begin(
        &self,
        frame_bytes_total: u64,
        records_total: u64,
        owed: Option<LandingOwed>,
    ) -> Option<CkptCause> {
        if self.requested {
            return Some(CkptCause::Manual);
        }
        let bytes_since = frame_bytes_total.saturating_sub(self.bytes_at_last);
        let records_since = records_total.saturating_sub(self.records_at_last);
        let cap_records = self.cfg.cap_records();
        let grown =
            bytes_since >= self.interval_bytes || (cap_records > 0 && records_since >= cap_records);
        if self.cfg.interval_bytes > 0 && grown {
            return Some(CkptCause::Interval);
        }
        owed.map(CkptCause::DiskPressure)
    }

    /// Attempt `cause` began at `now`: its marker is the log's.
    pub fn begun(&mut self, now: Nanos, cause: CkptCause, need: &DiskNeed) {
        self.attempt_bytes = 0;
        self.pressure.begun(now, cause, need);
    }

    /// No checkpoint is out at `now`, its commit included.
    pub fn at_rest(&mut self, now: Nanos) {
        self.pressure.at_rest(now, self.attempt_bytes);
    }

    /// Re-derives the interval from the bytes the last checkpoint wrote
    /// (ADR-0088 D4) — called at publish; before the first checkpoint the
    /// interval is the floor (`derive_interval(0)`).
    fn rederive_interval(&mut self, ckpt_bytes_last: u64) {
        self.interval_bytes = self.cfg.derive_interval(ckpt_bytes_last);
        self.stats.interval_bytes = self.interval_bytes;
    }

    /// `LOG` sealed the frame carrying the begin marker: resolve its LSN.
    /// The marker is always in the first frame sealed after it was staged
    /// (one staging buffer, generation bumps only at seal), so `lsn_of` is
    /// exact by construction.
    pub fn on_frame_sealed(&mut self, lease: &inf_log::FrameLease) {
        if let CkptPhase::AwaitBeginLsn { id, at } = &self.phase {
            self.phase = CkptPhase::Begun { id: *id, begin_lsn: lease.lsn_of(*at) };
        }
    }

    /// Creates `ckpt-{id}.ick.new` and stages the header block; the caller
    /// queues the returned state's first write. The create carries no
    /// durability (M2-S12): the `CkptSync` fdatasync owns the data, the
    /// publication dir-fsync owns the name — no device barrier here.
    ///
    /// # Errors
    /// File creation failure (ENOSPC class) — the caller aborts the
    /// checkpoint, not the process.
    pub fn open_stream(
        &mut self,
        id: u64,
        begin_lsn: Lsn,
        ns_ids: Vec<u32>,
        v2: bool,
        now: inf_foundation::time::Nanos,
    ) -> io::Result<()> {
        // v2 opens the ADR-0057 D3 vocabulary (address refs, live-set,
        // blob refs) plus the ADR-0073 D2 index sidecars — selected iff
        // a tiered namespace exists or an index declaration targets a
        // durable namespace (ADR-0250 D7: registration, not
        // convergence, drives the version — it must be fixed at header
        // time). Cells with neither keep producing v1 byte-identically
        // (the S03 zero-change posture).
        // M4.5-S36 (ADR-0088 D3): every reactor-tier checkpoint is the v3
        // container on an `O_DIRECT` fd — aligned blocks, no page-cache
        // lump. `v2` keeps selecting the *walk* (tiered passes, sidecars);
        // the v3 vocabulary is a superset, so a v1-shaped cell writes the
        // same sections on aligned blocks.
        let mut stream = IckStream::new_v3(&self.cfg);
        let path = self.dir.join(ick_staging_file_name(id));
        let file = match self.io_mode {
            CkptIoMode::Direct => self.fs.create_meta_direct(&path)?,
            CkptIoMode::Buffered => self.fs.create_meta(&path)?,
        };
        let fd = file.raw_fd().ok_or_else(|| io::Error::other("std segment tier has fds"))?;
        let lease = stream.begin(self.cell, id, begin_lsn, &ns_ids);
        self.phase = CkptPhase::Stream(Box::new(Streaming {
            id,
            begin_lsn,
            opened_at: now,
            streamed_bytes: 0,
            stream,
            file,
            fd,
            ns_ids,
            ns_idx: 0,
            cursor: 0,
            resume: None,
            bound_splits: 0,
            tier_pass: 0,
            walk_done: false,
            stopped_at_visits: false,
            v2,
            sidecar_plan: None,
            sidecar_at: 0,
            sidecar_cursor: inf_store::OrderedCursor::from_start(),
            sidecar_emitted: 0,
            sidecar_done: false,
            finish: Finish::Streaming,
            #[cfg(inf_canary_ckpt_end_at_images)]
            images_end: None,
            in_flight: Some(lease),
            write_seq: 0,
        }));
        Ok(())
    }

    /// Canary: whether a stream's footer is still to be pushed.
    #[cfg(inf_canary_stage_past_footer)]
    pub fn walks(&self) -> bool {
        matches!(&self.phase, CkptPhase::Stream(stream) if stream.finish == Finish::Streaming)
    }

    /// The stream is whole and durable: its publication is owed.
    pub fn finished(&self) -> bool {
        match &self.phase {
            CkptPhase::Stream(st) => matches!(st.finish, Finish::Synced(_)),
            CkptPhase::Idle | CkptPhase::AwaitBeginLsn { .. } | CkptPhase::Begun { .. } => false,
        }
    }

    /// Publishes the finished stream, where one stands: **rename only** —
    /// barrier-free on the loop, the phase live until it succeeds, so a
    /// refused rename is an abort like any other (the `.new` removed, the
    /// cause handed back). The ckpt-dir fsync that makes the name durable
    /// rides the `ManifestCell` swap machine through the driver; until it
    /// lands the file is footer-complete either way (a crash resolves via
    /// the old manifest, the un-named `.ick` is GC'd). The rename discharges
    /// nothing of what began the attempt ([`Self::discharge`]).
    pub fn publish(&mut self, unix_now_ms: u64) -> Option<PendingImage> {
        let CkptPhase::Stream(st) = &self.phase else { return None };
        let Finish::Synced(end) = st.finish else { return None };
        // Release assert (M2.5-S13): publishing an `.ick` whose last write is
        // in flight would let the MANIFEST name a short recovery unit — silent
        // durable corruption. Per-checkpoint, free.
        assert!(st.in_flight.is_none(), "publish with a section write still in flight");
        let (id, begin) = (st.id, st.begin_lsn);
        let (bytes, padding) = (st.stream.file_bytes(), st.stream.padding_bytes());
        let bound_splits = st.bound_splits;
        let staged = self.dir.join(ick_staging_file_name(id));
        // Canary: the phase is Idle ahead of the rename, so its refusal is no
        // abort.
        #[cfg(inf_canary_ckpt_publish_idles)]
        {
            self.phase = CkptPhase::Idle;
        }
        #[allow(
            clippy::disallowed_methods,
            reason = "unlink: none needed: the staged file is synced, and no file has its name"
        )]
        let renamed = self.fs.rename(&staged, &self.dir.join(ick_file_name(id)));
        if let Err(err) = renamed {
            self.abort("publish", &err.to_string());
            return None;
        }
        self.phase = CkptPhase::Idle; // drops the stream + fd
        self.next_id = id + 1;
        self.attempt_bytes = bytes;
        self.stats.bytes_total += bytes;
        self.stats.padding_bytes += padding;
        self.stats.completed += 1;
        self.stats.bound_splits += bound_splits;
        let ick = RenamedIck { id, begin, end, bytes, unix_ms: unix_now_ms };
        // Canary: the rename discharges.
        #[cfg(inf_canary_ckpt_discharge_at_rename)]
        self.discharge_through(ick);
        Some(PendingImage::renamed(ick))
    }

    /// The attempt's `.ick` is durably named: what began it is discharged
    /// (ADR-0221 D4). The request it served is answered by its commit, the
    /// trigger's base is its begin, and it is the last checkpoint the gauges
    /// name: an attempt that ends moves none of them.
    pub fn discharge(&mut self, image: &NamedImage) {
        // Canary: the rename discharged.
        if cfg!(not(inf_canary_ckpt_discharge_at_rename)) {
            self.discharge_through(image.ick());
        }
    }

    /// The base moves to the marker's totals (field docs on `bytes_at_last`),
    /// and the next interval is derived from what this checkpoint wrote
    /// (ADR-0088 D4): the file's size is the measurement.
    fn discharge_through(&mut self, ick: RenamedIck) {
        self.serving_request = false;
        self.bytes_at_last = self.bytes_at_begin;
        self.records_at_last = self.records_at_begin;
        self.stats.last_id = ick.id;
        self.stats.last_unix_ms = ick.unix_ms;
        self.stats.last_begin_lsn = ick.begin.to_u64();
        self.stats.bytes_last = ick.bytes;
        self.rederive_interval(ick.bytes);
    }

    /// An attempt ended before its name was durable (ADR-0221 D4): after the
    /// back-off what began it begins the next, as the cause it was. A request
    /// sets the latch again, its epoch kept, so the retry answers `INF.CKPT
    /// WAIT`; an interval's base never moved, so it is due still and sets
    /// none; disk pressure is asked again (ADR-0236 A2.3). A resolved marker is
    /// the next attempt's (D3).
    pub fn hand_back(&mut self, begin_lsn: Option<Lsn>) {
        self.backoff_slices = ABORT_BACKOFF_SLICES;
        self.pressure.aborted();
        self.kept_marker = begin_lsn
            .map(|begin_lsn| KeptMarker { begin_lsn, records_through: self.records_at_begin });
        // Canary: whatever began it is handed back as a request.
        if self.serving_request || cfg!(inf_canary_ckpt_abandon_requests) {
            self.serving_request = false;
            self.requested = true;
        }
    }

    /// Aborts the in-progress checkpoint (I/O error path): the `.new`
    /// orphan is removed best-effort, the buffers are freed, what began it is
    /// handed back ([`Self::hand_back`]) — the next attempt is checkpoint
    /// `id + 1`, at this one's marker while it is the log's last record.
    /// Never a process fail-stop (module docs).
    pub fn abort(&mut self, what: &str, detail: &str) {
        let (id, begin_lsn) = match &self.phase {
            CkptPhase::Idle => return,
            // Unresolved: the marker's frame has not sealed.
            CkptPhase::AwaitBeginLsn { id, .. } => (*id, None),
            CkptPhase::Begun { id, begin_lsn } => (*id, Some(*begin_lsn)),
            CkptPhase::Stream(st) => (st.id, Some(st.begin_lsn)),
        };
        say(format!("cell {}: checkpoint {id} aborted at {what}: {detail}", self.cell));
        if let CkptPhase::Stream(st) = &self.phase {
            self.attempt_bytes = st.stream.file_bytes();
        }
        self.phase = CkptPhase::Idle; // drops the stream + fd first
        self.block_wait.ended();
        #[allow(
            clippy::disallowed_methods,
            reason = "unlink: none needed: a staging name, which nothing reads"
        )]
        let _ = self.fs.remove_file(&self.dir.join(ick_staging_file_name(id)));
        self.next_id = id + 1;
        self.stats.aborted += 1;
        self.hand_back(begin_lsn);
    }

    /// Begins attempt `id` at the marker an ended attempt left, where it is
    /// still the log's last record of the `records_total` staged: the
    /// position is the same, so nothing is staged, and the bases at the begin
    /// stay that marker's. `false` when there is none.
    pub fn begin_at_kept_marker(&mut self, id: u64, records_total: u64) -> bool {
        debug_assert!(matches!(self.phase, CkptPhase::Idle), "one attempt in flight");
        let Some(kept) = self.kept_marker.take() else { return false };
        // Canary: every attempt stages a marker of its own.
        if cfg!(inf_canary_ckpt_marker_per_attempt) || kept.records_through != records_total {
            return false;
        }
        debug_assert_eq!(kept.records_through, self.records_at_begin, "the bases are the marker's");
        self.consume_request();
        self.phase = CkptPhase::Begun { id, begin_lsn: kept.begin_lsn };
        self.stats.marker_reuses += 1;
        true
    }

    /// An attempt begins: the manual latch is consumed into it (an abort
    /// hands it back — N15), and the epoch it satisfies is read (M2-S20):
    /// one transition in flight, so a single value suffices.
    pub fn consume_request(&mut self) {
        self.serving_request = self.requested;
        self.requested = false;
        self.epoch_in_flight = self.req_epoch;
    }

    /// A checkpoint is due and its marker has no place in this slice.
    pub fn note_begin_unplaced(&mut self) {
        self.stats.begins_unplaced += 1;
    }

    /// The publication `id` walked `behind` tiered tables under an older
    /// id (the F-L03-04 witness; zero in every correct run).
    pub fn note_walks_behind(&mut self, behind: u64) {
        self.stats.walks_behind += behind;
    }

    /// `records_total` is the cell's records-staged counter (the record
    /// cap's numerator reads against the last begin).
    pub fn stats(&self, records_total: u64) -> CkptStats {
        let buffer_bytes = match &self.phase {
            CkptPhase::Stream(st) => st.stream.resident_bytes() as u64,
            CkptPhase::Idle | CkptPhase::AwaitBeginLsn { .. } | CkptPhase::Begun { .. } => 0,
        };
        let base = if matches!(self.phase, CkptPhase::Idle) {
            self.records_at_last
        } else {
            self.records_at_begin
        };
        CkptStats {
            buffer_bytes,
            interval_bytes: self.interval_bytes,
            records_since_begin: records_total.saturating_sub(base),
            io_mode_buffered: u64::from(self.io_mode == CkptIoMode::Buffered),
            io_mode_downgrades: self.io_mode_downgrades,
            block_wait_ns_max: self.block_wait.max_ns(),
            pressure: self.pressure.stats(),
            ..self.stats
        }
    }
}

/// Boot-time `O_DIRECT` probe for the ckpt dir (ADR-0088 D3 as amended):
/// create a probe file direct, **write one aligned block and sync it**,
/// remove it. `Unsupported` / `InvalidInput` (the kernel's `EINVAL` for a
/// filesystem without `O_DIRECT`, at the open or at the first write)
/// select `Buffered`, loudly; any other error is the boot's (a ckpt dir
/// that cannot take a file cannot take a checkpoint either). Blocking, on the
/// cell thread during recovery and before the cell is ready: one direct write
/// and one fdatasync, beside the create and remove.
fn probe_direct<F: SegmentFs>(fs: &F, dir: &Path, cell: u16) -> io::Result<CkptIoMode> {
    let probe = dir.join(".direct-probe");
    #[allow(clippy::disallowed_methods, reason = "unlink: none needed: the probe's own file")]
    let _ = fs.remove_file(&probe);
    let refused = |err: &io::Error| {
        matches!(err.kind(), io::ErrorKind::Unsupported | io::ErrorKind::InvalidInput)
    };
    let attempt = fs.create_meta_direct(&probe).and_then(|mut file| {
        let block = AlignedBox::new(ICK_BLOCK_ALIGN);
        file.write_at(0, block.bytes())?;
        file.sync_data()
    });
    match attempt {
        Ok(()) => {
            #[allow(
                clippy::disallowed_methods,
                reason = "unlink: none needed: the probe's own file"
            )]
            fs.remove_file(&probe)?;
            Ok(CkptIoMode::Direct)
        }
        Err(err) if refused(&err) => {
            #[allow(
                clippy::disallowed_methods,
                reason = "unlink: none needed: the probe's own file"
            )]
            let _ = fs.remove_file(&probe);
            say(format!(
                "cell {cell}: checkpoint staging falls back to buffered I/O — O_DIRECT refused \
                 on {} ({err}); v3 blocks stay aligned, the page-cache lump ADR-0088 D3 removes \
                 is back for this cell (INFO ckpt_io_mode:buffered)",
                dir.display()
            ));
            Ok(CkptIoMode::Buffered)
        }
        Err(err) => {
            #[allow(
                clippy::disallowed_methods,
                reason = "unlink: none needed: the probe's own file"
            )]
            let _ = fs.remove_file(&probe);
            Err(err)
        }
    }
}

/// Checkpoint completion tokens: seq split across slot/generation, same
/// packing as the frame-write tokens.
pub(crate) fn ckpt_token(class: TokenClass, seq: u64) -> CompletionToken {
    CompletionToken::new(class, (seq & 0xFF_FFFF) as u32, (seq >> 24) as u32)
}

/// Cumulative manifest/truncation gauges (S21 vocabulary, cell-local).
#[derive(Copy, Clone, Debug, Default)]
pub struct ManifestStats {
    pub published: u64,
    /// M4.5-S36 (ADR-0088 D7): MANIFEST bytes written and barriers
    /// issued (metered under `IoClass::Checkpoint`, never deferred).
    pub bytes_written: u64,
    pub syncs_issued: u64,
    /// Failed steps of a swap (counted, old recovery unit kept — never
    /// fail-stop: nothing was acked against the new manifest, ADR-0221 D15).
    pub aborted: u64,
    /// Images whose `.ick` directory's barrier failed (ADR-0221 D4).
    pub abandoned: u64,
    /// Named images the log was not yet durable through the end of, and their
    /// waits on the injected clock, from the first MAINTAIN that finds the
    /// named image uncovered to covered (ADR-0221 D6).
    pub gate_waits: u64,
    pub gate_wait_ns_max: u64,
    pub gate_wait_ns_sum: u64,
    pub truncated_segments: u64,
    pub ick_orphans_removed: u64,
}

impl ManifestStats {
    /// A named image is covered at `now`, having waited `since` then or not.
    fn gate_waited(&mut self, since: Option<Nanos>, now: Nanos) {
        let wait = since.map_or(0, |since| now.saturating_sub(since).0);
        self.gate_wait_ns_max = self.gate_wait_ns_max.max(wait);
        self.gate_wait_ns_sum += wait;
    }
}

/// Per-slice cap on truncation/GC unlinks: MAINTAIN metadata ops stay
/// bounded regardless of how many segments a long checkpoint interval
/// covered (L3 — batch, never burst).
pub(crate) const MAX_UNLINKS_PER_SLICE: usize = 2;

/// Adaptive truncation ceiling (M2.5-S11, ADR-0022 D8.4): when the covered
/// backlog grows — a fast writer outrunning the fixed 2/slice drain — the
/// truncation budget scales with the backlog up to this bound. Each unit is
/// rotor bookkeeping plus one delegated unlink request (no device work on
/// the loop), so the slice stays cheap; the bound keeps it a slice, not a
/// burst (L3).
pub(crate) const MAX_TRUNC_PER_SLICE_ADAPTIVE: usize = 16;

/// MAINTAIN slices before a failed step of the swap is tried again: it bounds
/// log lines and file operations while an error persists (ADR-0221 D4). One
/// slice a loop iteration: milliseconds on a busy cell, and at most 6.4 s on
/// a parked one, whose iterations the 100 ms park ceiling ends
/// (`PARK_CEILING_MAX`). A stop's checkpoint takes that once for an attempt
/// that ends; the stop's drain is bounded by `--shutdown-timeout-ms`, 10 s by
/// default, so one ended attempt is inside it and a second is not.
pub(crate) const RETRY_BACKOFF_SLICES: u32 = 64;

/// Where the recovery-unit transition stands (ADR-0221 D4, D15). Every
/// fsync-class step rides the driver (`TokenClass::ManifestSync`): a device
/// barrier on the loop is the foreground stall the swap may not cause. The
/// loop performs barrier-free metadata operations (create, page-cache write,
/// rename, unlink), in MAINTAIN slices; REAP completions only flip phases.
///
/// Each phase holds the receipt its next step takes, so no step is resumed
/// past a barrier that never landed.
pub(crate) enum SwapPhase<File: SegmentFile> {
    Idle,
    /// The `.ick` is renamed and its directory's barrier not asked: the
    /// directory is opened once `slices` have passed. One that cannot be
    /// opened asked no barrier, so the image stays and it is opened again.
    IckDirOwed {
        image: PendingImage,
        slices: u32,
    },
    /// That barrier in flight.
    IckDirQueued(Queued<PendingImage, SegmentDir<File>>),
    /// The name durable: the gate (ADR-0221 D1), and since when it waits.
    /// After `slices` it is asked: a seal the device refused sets them.
    Named {
        image: NamedImage,
        since: Option<Nanos>,
        slices: u32,
    },
    /// `MANIFEST.new` written; its fdatasync in flight.
    StageQueued(Queued<StagedImage, File>),
    /// Staging durable; rename + dir-fsync queue next MAINTAIN slice.
    StageSynced(Synced<StagedImage>),
    /// Renamed onto `MANIFEST`; the commit dir-fsync in flight.
    DirQueued(Queued<RenamedImage, SegmentDir<File>>),
    /// Dir-fsync landed — commit (floor advance + GC) next slice.
    DirSynced(Synced<RenamedImage>),
    /// A step after the gate failed: it is staged, renamed and synced anew
    /// once `slices` have passed, so `INF.CKPT WAIT` is answered when the
    /// fault clears (ADR-0021 D6). The gate is not asked again: what the log
    /// is durable through never falls.
    Backoff {
        image: CoveredImage,
        slices: u32,
    },
}

/// Least time between two lines of one refusal that repeats.
const REFUSAL_LINE_INTERVAL: Nanos = Nanos(1_000_000_000);

/// When a repeating refusal was last said, and how often it came since.
#[derive(Debug, Default)]
struct RefusalLine {
    said_at: Option<Nanos>,
    unsaid: u64,
}

impl RefusalLine {
    /// The refusal came at `now`: the refusals unsaid since the last line if
    /// this one is said, the first and then at most one an interval.
    fn due(&mut self, now: Nanos) -> Option<u64> {
        let held = |at: Nanos| now.0.saturating_sub(at.0) < REFUSAL_LINE_INTERVAL.0;
        if self.said_at.is_some_and(held) {
            self.unsaid += 1;
            return None;
        }
        self.said_at = Some(now);
        Some(std::mem::take(&mut self.unsaid))
    }
}

/// Per-cell MANIFEST + truncation driver (M2-S11, ADR-0221 D15, D16). Owns the
/// shard-dir swap state machine, the truncation floor, and the bounded
/// orphan-GC queue. Metadata ops are MAINTAIN-slice blocking calls on the
/// injected-seam class (S02 rotor-prealloc class; named fault points at
/// S16); every fsync-class barrier rides the driver.
pub(crate) struct ManifestCell<F: SegmentFs> {
    /// The commit's refused-seal line, held to one a second.
    seal_line: RefusalLine,
    shard_dir: PathBuf,
    ckpt_dir: PathBuf,
    cell: u16,
    fs: F,
    /// The node's key-hash identity (ADR-0232 D6): every manifest this
    /// cell publishes names the secret that placed its checkpoint's refs.
    key_hash_id: KeyHashId,
    /// Truncation floor from the durable manifest (`None` until the first
    /// manifest is published or recovered).
    floor: Option<SegmentId>,
    /// The checkpoint id the durable manifest names.
    named_ckpt: Option<u64>,
    /// The `INF.CKPT` request epoch the in-flight transition satisfies
    /// (M2-S20; 0 for interval-triggered checkpoints before any request).
    pending_epoch: u64,
    /// Set at the swap's dir-fsync commit: `(epoch, ckpt id)` — consumed
    /// by `manifest_slice` to publish the control board slot.
    just_published: Option<(u64, u64)>,
    pub phase: SwapPhase<F::File>,
    /// The `ckpt_commit_seal_cut` point fired at the gate: the driver
    /// stops the cell at its next read.
    seal_cut: bool,
    sync_seq: u64,
    /// Stale-file unlink queue (filled once per publish from one dir
    /// listing; drained ≤ [`MAX_UNLINKS_PER_SLICE`] per slice).
    gc_queue: Vec<DueUnlink>,
    stats: ManifestStats,
    /// The canary's: an image a refused open abandoned, for the driver to
    /// hand back.
    #[cfg(inf_canary_ckpt_open_abandons)]
    pub open_abandoned: Option<AbandonedImage>,
}

impl<F: SegmentFs> ManifestCell<F> {
    pub fn new(
        fs: F,
        shard_dir: PathBuf,
        ckpt_dir: PathBuf,
        cell: u16,
        key_hash_id: KeyHashId,
        recovered: Option<RecoveredUnit>,
    ) -> ManifestCell<F> {
        // `recovered` is the unit recovery loaded (not a pending swap):
        // seed the floor + named id so truncation resumes where the last
        // boot left off.
        ManifestCell {
            shard_dir,
            ckpt_dir,
            cell,
            fs,
            key_hash_id,
            floor: recovered.as_ref().map(RecoveredUnit::floor),
            named_ckpt: recovered.as_ref().and_then(RecoveredUnit::image),
            pending_epoch: 0,
            just_published: None,
            phase: SwapPhase::Idle,
            seal_cut: false,
            seal_line: RefusalLine::default(),
            sync_seq: 0,
            gc_queue: Vec::new(),
            stats: ManifestStats::default(),
            #[cfg(inf_canary_ckpt_open_abandons)]
            open_abandoned: None,
        }
    }

    /// The truncation floor: sealed segments below it are deletable.
    pub fn floor(&self) -> Option<SegmentId> {
        self.floor
    }

    /// True when no recovery-unit transition is in flight — the gate for
    /// starting the next checkpoint (one transition in flight, ever).
    pub fn idle(&self) -> bool {
        matches!(self.phase, SwapPhase::Idle)
    }

    /// M5 retention hook (stubbed, M2 plan §4 S11): topic segments will be
    /// exempt from truncation until retention releases them — their
    /// lifecycle belongs to the retention policy, not the checkpoint
    /// floor. M2 has no topic namespaces, so nothing is exempt.
    pub fn truncation_exempt(&self, _segment: SegmentId) -> bool {
        false
    }

    /// The checkpoint driver renamed `ckpt-N.ick`: begin the transition
    /// (its dir-fsync queues on the next MAINTAIN slice).
    pub fn note_published_ick(&mut self, image: PendingImage, epoch: u64) {
        // Release assert (M2.5-S13): a second swap while one is in flight
        // would drop the first's image and its epoch. Per-checkpoint, free.
        assert!(self.idle(), "one recovery-unit transition in flight");
        self.pending_epoch = epoch;
        self.phase = SwapPhase::IckDirOwed { image, slices: 0 };
    }

    /// Whether the kill between a commit's seals and its unit fired
    /// (ADR-0247 D7): the driver fail-stops on it.
    pub fn seal_cut(&self) -> bool {
        self.seal_cut
    }

    /// The owning cell (the control-board slot index — M2-S20).
    pub fn cell(&self) -> u16 {
        self.cell
    }

    /// Takes the just-committed publication `(epoch, ckpt id)` (M2-S20):
    /// set exactly once per durable MANIFEST swap, at the dir-fsync
    /// commit — the point `INF.CKPT WAIT` is allowed to observe.
    pub fn take_published(&mut self) -> Option<(u64, u64)> {
        self.just_published.take()
    }

    /// REAP: a `ManifestSync` barrier landed — advance the phase (flag
    /// flip only; the follow-up metadata ops run in the next MAINTAIN
    /// slice, never on the completion path). The image the barrier named is
    /// answered: its cause is discharged there.
    pub fn on_synced(&mut self, landed: Landed) -> Option<&NamedImage> {
        self.phase = match std::mem::replace(&mut self.phase, SwapPhase::Idle) {
            SwapPhase::IckDirQueued(queued) => {
                SwapPhase::Named { image: queued.landed(landed).named(), since: None, slices: 0 }
            }
            SwapPhase::StageQueued(queued) => SwapPhase::StageSynced(queued.landed(landed)),
            SwapPhase::DirQueued(queued) => SwapPhase::DirSynced(queued.landed(landed)),
            SwapPhase::Backoff { .. }
            | SwapPhase::Idle
            | SwapPhase::IckDirOwed { .. }
            | SwapPhase::Named { .. }
            | SwapPhase::StageSynced(_)
            | SwapPhase::DirSynced(_) => {
                panic!("ManifestSync completion with no barrier in flight")
            }
        };
        match &self.phase {
            SwapPhase::Named { image, .. } => Some(image),
            SwapPhase::Idle
            | SwapPhase::IckDirOwed { .. }
            | SwapPhase::IckDirQueued(_)
            | SwapPhase::StageQueued(_)
            | SwapPhase::StageSynced(_)
            | SwapPhase::DirQueued(_)
            | SwapPhase::DirSynced(_)
            | SwapPhase::Backoff { .. } => None,
        }
    }

    /// REAP: a `ManifestSync` barrier failed — old recovery unit kept. After
    /// the `.ick`'s name is durable the image is staged, renamed and synced
    /// anew. Before it, the barrier that failed is asked no second time: a
    /// failed fsync may mark its pages clean, so the next answer proves
    /// nothing. The image is abandoned and answered, what began it and its
    /// marker the caller's to hand back (ADR-0221 D4).
    pub fn on_sync_error(&mut self, errno: i32) -> Option<AbandonedImage> {
        self.stats.aborted += 1;
        match std::mem::replace(&mut self.phase, SwapPhase::Idle) {
            // Canary: the failed barrier is asked again.
            #[cfg(inf_canary_swap_retry_believed)]
            SwapPhase::IckDirQueued(queued) => {
                let image = queued.unproven();
                self.phase = SwapPhase::IckDirOwed { image, slices: RETRY_BACKOFF_SLICES };
                None
            }
            #[cfg(not(inf_canary_swap_retry_believed))]
            SwapPhase::IckDirQueued(queued) => {
                let why = format!("its directory's barrier, errno {errno}");
                Some(self.abandon(queued.failed(), &why))
            }
            // Canary: the failed sync of the staged MANIFEST is believed.
            #[cfg(inf_canary_swap_stage_believed)]
            SwapPhase::StageQueued(queued) => {
                self.phase = SwapPhase::StageSynced(queued.believed());
                None
            }
            // Canary: the failed barrier of its rename is believed.
            #[cfg(inf_canary_swap_dir_believed)]
            SwapPhase::DirQueued(queued) => {
                self.phase = SwapPhase::DirSynced(queued.believed());
                None
            }
            #[cfg(not(inf_canary_swap_stage_believed))]
            SwapPhase::StageQueued(queued) => self.staged_anew(queued.failed(), errno),
            #[cfg(not(inf_canary_swap_dir_believed))]
            SwapPhase::DirQueued(queued) => self.staged_anew(queued.failed(), errno),
            SwapPhase::Backoff { .. }
            | SwapPhase::Idle
            | SwapPhase::IckDirOwed { .. }
            | SwapPhase::Named { .. }
            | SwapPhase::StageSynced(_)
            | SwapPhase::DirSynced(_) => {
                panic!("ManifestSync error with no barrier in flight")
            }
        }
    }

    /// A barrier behind the gate failed: the covered image is staged, renamed
    /// and synced anew after its back-off.
    fn staged_anew(&mut self, image: CoveredImage, errno: i32) -> Option<AbandonedImage> {
        say(format!(
            "cell {}: MANIFEST-swap barrier failed (errno {errno}; old recovery unit kept, staged \
             anew after backoff)",
            self.cell
        ));
        self.phase = SwapPhase::Backoff { image, slices: RETRY_BACKOFF_SLICES };
        None
    }

    /// The machine is idle again, and the `.ick` joins the unlink queue: no
    /// MANIFEST can name it.
    fn abandon(&mut self, image: AbandonedImage, why: &str) -> AbandonedImage {
        say(format!(
            "cell {}: checkpoint {} abandoned at {why} (old recovery unit kept)",
            self.cell,
            image.id()
        ));
        self.stats.abandoned += 1;
        #[allow(
            clippy::disallowed_methods,
            reason = "unlink: none needed: no MANIFEST names an image abandoned ahead of its swap"
        )]
        let due = DueUnlink::of(self.ckpt_dir.join(ick_file_name(image.id())));
        self.gc_queue.push(due);
        self.phase = SwapPhase::Idle;
        image
    }

    fn next_token(&mut self) -> inf_runtime::CompletionToken {
        self.sync_seq += 1;
        ckpt_token(TokenClass::ManifestSync, self.sync_seq)
    }

    /// One MAINTAIN slice of the swap machine. `durable` is what the log is
    /// durable through, and `dirs_named` whether every directory the unit names
    /// a file of is durable by its own name: no unit is staged before it is, or
    /// a cut could leave the unit and take the files (ADR-0255 D7). Returns
    /// Maintenance units (≈ one per file op). Every arm does O(1) file ops and
    /// queues at most one barrier.
    pub fn swap_slice(
        &mut self,
        cx: &mut inf_runtime::LoopCx<'_>,
        durable: Option<DurableThrough>,
        dirs_named: bool,
        ks: &mut Keyspace,
        tier: Option<&mut crate::tier_cell::TierCell<F>>,
    ) -> u32 {
        // Canary: a unit is staged over directories a cut may take.
        let dirs_named = dirs_named || cfg!(inf_canary_unit_before_attach_syncs);
        match std::mem::replace(&mut self.phase, SwapPhase::Idle) {
            SwapPhase::Idle => 0,
            SwapPhase::IckDirOwed { image, slices: 0 } => self.sync_ick_dir(cx, image),
            SwapPhase::IckDirOwed { image, slices } => {
                self.phase = SwapPhase::IckDirOwed { image, slices: slices - 1 };
                0
            }
            SwapPhase::Named { image, since, slices } if slices > 0 => {
                self.phase = SwapPhase::Named { image, since, slices: slices - 1 };
                0
            }
            // A unit names no unsealed tier file (ADR-0247 D3): the gate
            // waits for the seals this commit asked, whose rounds the tier
            // turn admits and whose failed barrier stops the cell. A seal
            // the device refused is a refused step of the swap.
            SwapPhase::Named { image, since, .. }
                if tier.as_deref().is_some_and(|tc| tc.commit_seals_owed() > 0) =>
            {
                let refused = tier.as_deref().and_then(|tc| tc.commit_seal_refused());
                let Some(errno) = refused else {
                    self.phase = SwapPhase::Named { image, since, slices: 0 };
                    return 0;
                };
                // The back-off is milliseconds on a busy cell and a full
                // device's refusal lasts: the count keeps each try, the line
                // is bounded by time.
                if let Some(unsaid) = self.seal_line.due(cx.now) {
                    let err = io::Error::from_raw_os_error(errno);
                    say(format!(
                        "cell {}: commit's tier seal failed ({err}; old recovery unit kept, \
                         retrying after backoff; {unsaid} refusal(s) unsaid)",
                        self.cell
                    ));
                }
                self.stats.aborted += 1;
                self.phase = SwapPhase::Named { image, since, slices: RETRY_BACKOFF_SLICES };
                1
            }
            // The kill between a commit's last seal and its unit (ADR-0247
            // D7): the sealed files stay un-named, and the driver stops.
            SwapPhase::Named { image, since, slices }
                if inf_foundation::fault::fire(inf_log::fault::CKPT_COMMIT_SEAL_CUT) =>
            {
                self.seal_cut = true;
                self.phase = SwapPhase::Named { image, since, slices };
                0
            }
            SwapPhase::Named { image, since, slices } => {
                match image.cover(durable.filter(|_| dirs_named)) {
                    Ok(image) => {
                        self.stats.gate_waited(since, cx.now);
                        self.stage(cx, image, ks, tier)
                    }
                    Err(image) => {
                        self.stats.gate_waits += u64::from(since.is_none());
                        let since = since.or(Some(cx.now));
                        self.phase = SwapPhase::Named { image, since, slices };
                        0
                    }
                }
            }
            // A namespace may be attached in the back-off.
            SwapPhase::Backoff { image, slices: 0 } if dirs_named => {
                self.stage(cx, image, ks, tier)
            }
            SwapPhase::Backoff { image, slices } => {
                self.phase = SwapPhase::Backoff { image, slices: slices.saturating_sub(1) };
                0
            }
            SwapPhase::StageSynced(staged) => self.rename_staged(cx, staged),
            SwapPhase::DirSynced(renamed) => {
                self.commit(&renamed, ks, tier);
                1
            }
            in_flight @ (SwapPhase::IckDirQueued(_)
            | SwapPhase::StageQueued(_)
            | SwapPhase::DirQueued(_)) => {
                self.phase = in_flight;
                0
            }
        }
    }

    /// A step of the swap failed with no barrier asked: counted, and tried
    /// again at `phase` after its back-off.
    fn step_failed(&mut self, what: &str, err: &io::Error, phase: SwapPhase<F::File>) -> u32 {
        say(format!(
            "cell {}: {what} failed ({err}; old recovery unit kept, retrying after backoff)",
            self.cell
        ));
        self.stats.aborted += 1;
        self.phase = phase;
        1
    }

    /// The `.ick`'s directory, opened, and its barrier queued.
    fn sync_ick_dir(&mut self, cx: &mut inf_runtime::LoopCx<'_>, image: PendingImage) -> u32 {
        match self.fs.open_dir(&self.ckpt_dir) {
            Ok(dir) => {
                self.phase = SwapPhase::IckDirQueued(self.ask_name(cx, image, dir));
                1
            }
            // Canary: a refused open abandons the image.
            #[cfg(inf_canary_ckpt_open_abandons)]
            Err(err) => {
                self.stats.aborted += 1;
                self.open_abandoned = Some(self.abandon(image.abandoned(), &err.to_string()));
                1
            }
            #[cfg(not(inf_canary_ckpt_open_abandons))]
            Err(err) => {
                let owed = SwapPhase::IckDirOwed { image, slices: RETRY_BACKOFF_SLICES };
                self.step_failed("ckpt-dir open", &err, owed)
            }
        }
    }

    /// The token of the barrier asked next, counted.
    fn next_barrier(&mut self) -> CompletionToken {
        self.stats.syncs_issued += 1;
        self.next_token()
    }

    /// Asks the sync of `dir`, whose name `image` waits behind.
    fn ask_name<Image>(
        &mut self,
        cx: &mut inf_runtime::LoopCx<'_>,
        image: Image,
        dir: SegmentDir<F::File>,
    ) -> Queued<Image, SegmentDir<F::File>> {
        Queued::ask_dir(image, dir, self.next_barrier(), |op| cx.push(op))
    }

    /// `MANIFEST.new` staged for a covered image: debris unlinked, created
    /// (no barrier), page-cache written, its fdatasync queued.
    fn stage(
        &mut self,
        cx: &mut inf_runtime::LoopCx<'_>,
        image: CoveredImage,
        ks: &Keyspace,
        tier: Option<&mut crate::tier_cell::TierCell<F>>,
    ) -> u32 {
        let staged = self.shard_dir.join(inf_log::manifest::MANIFEST_STAGING_FILE);
        #[allow(
            clippy::disallowed_methods,
            reason = "unlink: none needed: a staging name, which nothing reads"
        )]
        let removed = self.fs.remove_file(&staged);
        match removed {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                let backoff = SwapPhase::Backoff { image, slices: RETRY_BACKOFF_SLICES };
                return self.step_failed("stale MANIFEST.new unlink", &err, backoff);
            }
        }
        // Tier sections (M4-S26; ADR-0057 D5): one per tiered namespace —
        // retiring files excluded (ADR-0059 D3/D5, the walk that fed this
        // swap emitted no reference into them). Encoding stays epoch 1 when
        // the set is empty.
        let mut tiers = Vec::new();
        if let Some(tc) = tier {
            for t in tc.live() {
                if let Some(table) = ks.tiered_store(t.ns) {
                    tiers.push(table.tier_manifest(t.ns.0, &t.flush));
                }
            }
        }
        let manifest = image.manifest(tiers, self.key_hash_id);
        #[allow(
            clippy::disallowed_methods,
            reason = "manifest: the one envelope, of a covered image (ADR-0221 D5)"
        )]
        let staged_write = self.fs.create_meta(&staged).and_then(|mut file| {
            let envelope = inf_log::manifest_envelope(&manifest);
            file.write_at(0, &envelope)?;
            Ok((file, envelope.len() as u64))
        });
        match staged_write {
            Ok((file, bytes)) => {
                self.stats.bytes_written += bytes;
                let token = self.next_barrier();
                let queued = Queued::ask(image.staged(), file, token, |op| cx.push(op));
                self.phase = SwapPhase::StageQueued(queued);
                3
            }
            Err(err) => {
                let backoff = SwapPhase::Backoff { image, slices: RETRY_BACKOFF_SLICES };
                self.step_failed("MANIFEST staging", &err, backoff)
            }
        }
    }

    /// The commit point once durable: rename (barrier-free), then the
    /// shard-dir fsync through the driver. The named `manifest_rename_fail`
    /// point fires here on the reactor tier (the sync-tier envelope step 5's
    /// semantic — the `dir_fsync_fail` multi-site precedent; ADR-0021 D6).
    fn rename_staged(
        &mut self,
        cx: &mut inf_runtime::LoopCx<'_>,
        image: Synced<StagedImage>,
    ) -> u32 {
        let staged = self.shard_dir.join(inf_log::manifest::MANIFEST_STAGING_FILE);
        let committed = self.shard_dir.join(inf_log::manifest::MANIFEST_FILE);
        let renamed = if inf_foundation::fault::fire(inf_log::fault::MANIFEST_RENAME_FAIL) {
            Err(io::Error::other("injected fault: manifest_rename_fail"))
        } else {
            #[allow(
                clippy::disallowed_methods,
                reason = "unlink: none needed: the staged image is synced and takes the name whole"
            )]
            let swapped = self.fs.rename(&staged, &committed);
            swapped.and_then(|()| self.fs.open_dir(&self.shard_dir))
        };
        match renamed {
            Ok(dir) => {
                self.phase = SwapPhase::DirQueued(self.ask_name(cx, image.renamed(), dir));
                2
            }
            Err(err) => {
                let image = image.covered();
                let backoff = SwapPhase::Backoff { image, slices: RETRY_BACKOFF_SLICES };
                self.step_failed("MANIFEST rename/dir-open", &err, backoff)
            }
        }
    }

    /// The new recovery unit is fully durable. Files this swap's checkpoint
    /// retired are now unreferenced by every durable artifact — commit their
    /// retirement: each joins its namespace's retirement list, which the walk
    /// hands to the control thread's worker once no cold read is pinned on it
    /// (ADR-0059 D3 phases 2-3, ADR-0156 D1).
    fn commit(
        &mut self,
        renamed: &Synced<RenamedImage>,
        ks: &mut Keyspace,
        tier: Option<&mut crate::tier_cell::TierCell<F>>,
    ) {
        if let Some(tc) = tier {
            tc.commit_retirement(ks);
        }
        let image = renamed.committed();
        self.floor = Some(image.floor());
        self.named_ckpt = Some(image.id());
        self.stats.published += 1;
        self.just_published = Some((self.pending_epoch, image.id()));
        self.fill_gc_queue();
    }

    /// One dir listing per publish: every `.ick` the new manifest does not
    /// name and every `.ick.new` orphan joins the bounded unlink queue.
    fn fill_gc_queue(&mut self) {
        #[allow(
            clippy::disallowed_methods,
            reason = "listing: ckpt/: the named checkpoint, ones a cut left and .ick.new orphans"
        )]
        let Ok(names) = self.fs.list_dir(&self.ckpt_dir) else {
            return; // listing failure: orphans wait for the next boot GC
        };
        for name in names {
            let stale_ick =
                parse_ick_file_name(&name).is_some_and(|id| Some(id) != self.named_ckpt);
            let orphan_new = name.ends_with(".ick.new");
            if stale_ick || orphan_new {
                #[allow(
                    clippy::disallowed_methods,
                    reason = "unlink: the durable MANIFEST swap that called this names another"
                )]
                let due = DueUnlink::of(self.ckpt_dir.join(name));
                self.gc_queue.push(due);
            }
        }
    }

    /// A file whose delegated unlink must be retried next slice (control
    /// queue was full) — it joins the GC queue, so nothing is ever lost.
    pub fn defer_unlink(&mut self, due: DueUnlink) {
        self.gc_queue.push(due);
    }

    /// Inline unlink for tiers without a control thread (never fatal:
    /// survivors are re-collected by boot GC).
    pub fn unlink_now(&self, due: &DueUnlink) {
        #[allow(
            clippy::disallowed_methods,
            reason = "unlink: the job: whoever made it names the receipt"
        )]
        let _ = self.fs.remove_file(due.path());
    }

    /// Drain up to `budget` queued stale-file unlinks — **delegated** to
    /// the control thread when one exists (freeing a large file's pages
    /// is O(size); ADR-0221 D16), inline otherwise. Returns ops done.
    pub fn gc_slice(&mut self, budget: usize, control: Option<&crate::ControlHandle>) -> u32 {
        let mut done = 0u32;
        while done < budget as u32 {
            let Some(due) = self.gc_queue.pop() else { break };
            match control {
                Some(control) => {
                    if !control.request_unlink(due.clone()) {
                        // Queue full: keep it for the next slice.
                        self.gc_queue.push(due);
                        break;
                    }
                }
                None => self.unlink_now(&due),
            }
            self.stats.ick_orphans_removed += 1;
            done += 1;
        }
        done
    }

    pub fn note_truncated(&mut self, n: u64) {
        self.stats.truncated_segments += n;
    }

    pub fn stats(&self) -> ManifestStats {
        self.stats
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, reason = "test-only: a whole listing of a fixture directory")]
mod tests {
    use super::*;
    use inf_foundation::time::Nanos;
    use inf_log::create_cell_dirs;
    use inf_log::fs::sim::SimDisk;
    use inf_runtime::{Completion, CompletionResult};

    fn cell(fs: &SimDisk) -> CkptCell<SimDisk> {
        let dirs = create_cell_dirs(fs, Path::new("data/shard-0")).expect("dirs");
        CkptCell::new(fs.clone(), dirs.ckpt, 0, CkptConfig::default()).expect("cell")
    }

    /// A checkpoint directory of the named image, four stale ones and an
    /// orphan of a cut, listed as a publish lists it: five files are owed.
    fn swap_with_five_owed(fs: &SimDisk) -> ManifestCell<SimDisk> {
        let dirs = create_cell_dirs(fs, Path::new("data/shard-0")).expect("dirs");
        for name in (1..=5).map(ick_file_name).chain([ick_staging_file_name(6)]) {
            let _ = fs.create_segment(&dirs.ckpt.join(name), 0).expect("a file");
        }
        let id = KeyHashId::from_u64(7);
        let mut swap = ManifestCell::new(fs.clone(), dirs.log, dirs.ckpt, 0, id, None);
        swap.named_ckpt = Some(5);
        swap.fill_gc_queue();
        swap
    }

    fn icks(fs: &SimDisk) -> Vec<String> {
        fs.list_dir(Path::new("data/shard-0/ckpt")).expect("dir")
    }

    /// Every file a publish finds stale goes, a slice's budget at a time, and
    /// the named image stays: one left behind would stand until a boot.
    #[test]
    fn every_stale_image_goes_and_the_named_one_stays() {
        let fs = SimDisk::new();
        let mut swap = swap_with_five_owed(&fs);
        assert_eq!(icks(&fs).len(), 6, "VACUOUS: nothing is stale");
        let (mut slices, mut left) = (Vec::new(), Vec::new());
        for _ in 0..4 {
            slices.push(swap.gc_slice(MAX_UNLINKS_PER_SLICE, None));
            left.push(icks(&fs).len());
        }
        assert_eq!((slices, left), (vec![2, 2, 1, 0], vec![4, 2, 1, 1]));
        assert_eq!(icks(&fs), vec![ick_file_name(5)]);
    }

    /// A full control queue ends the slice and loses no file: each one it
    /// refused goes once there is room.
    #[test]
    fn a_full_control_queue_keeps_every_stale_image_owed() {
        let fs = SimDisk::new();
        let mut swap = swap_with_five_owed(&fs);
        let cells = inf_foundation::CellCount::new(1).expect("one cell");
        let (control, mut inbox, _issuers, _tier) =
            crate::ControlHandle::detached::<SimDisk>(cells, 0).expect("an empty catalog boots");
        let filler = || DueUnlink::of("data/no-file".into());
        while control.request_unlink(filler()) {}
        for _ in 0..3 {
            assert_eq!(swap.gc_slice(MAX_UNLINKS_PER_SLICE, Some(&control)), 0);
        }
        assert_eq!((swap.gc_queue.len(), swap.stats.ick_orphans_removed), (5, 0));
        for _ in 0..3 {
            inbox.drain(&fs, Path::new("data")).expect("no catalog request is queued");
            swap.gc_slice(MAX_UNLINKS_PER_SLICE, Some(&control));
        }
        inbox.drain(&fs, Path::new("data")).expect("no catalog request is queued");
        assert_eq!(icks(&fs), vec![ick_file_name(5)]);
    }

    /// ADR-0178 D5: a pending block's wait is its age on the cell's clock,
    /// not at its last offer — a slice that makes no offer still ages it —
    /// and the longest ended wait survives the next block.
    #[test]
    fn a_pending_block_ages_without_an_offer() {
        let second = 1_000_000_000;
        let mut wait = BlockWait::default();
        wait.observed(Nanos(second));
        assert_eq!(wait.max_ns(), 0, "no block waits");
        wait.offered(Nanos(2 * second));
        assert_eq!(wait.max_ns(), 0, "the first offer starts the wait");
        wait.observed(Nanos(7 * second));
        assert_eq!(wait.max_ns(), 5 * second, "aged by a slice that offered nothing");
        wait.offered(Nanos(8 * second));
        wait.ended();
        assert_eq!(wait.max_ns(), 6 * second, "the ended wait is kept");
        wait.offered(Nanos(9 * second));
        wait.observed(Nanos(10 * second));
        assert_eq!(wait.max_ns(), 6 * second, "a shorter pending wait does not lower it");
    }

    /// The boot probe decides the staging mode once (ADR-0088 D3 as
    /// amended): a filesystem that refuses `O_DIRECT` selects `Buffered`
    /// and the stream is still created — on `create_meta` — instead of
    /// aborting every checkpoint; a filesystem that takes it stays
    /// `Direct`. The probe file never survives the decision.
    #[test]
    fn probe_selects_buffered_where_direct_is_refused_and_still_opens_streams() {
        let fs = SimDisk::new();
        fs.refuse_direct_meta();
        let mut ckpt = cell(&fs);
        assert_eq!(ckpt.io_mode(), CkptIoMode::Buffered);
        assert_eq!(ckpt.stats(0).io_mode_buffered, 1);
        assert!(
            fs.list_dir(Path::new("data/shard-0/ckpt")).expect("dir").is_empty(),
            "no probe file left behind"
        );
        ckpt.open_stream(1, Lsn::new(SegmentId(0), 40), vec![16], false, Nanos::ZERO)
            .expect("buffered staging file");
        assert!(matches!(ckpt.phase, CkptPhase::Stream(_)));
        assert_eq!(
            fs.list_dir(Path::new("data/shard-0/ckpt")).expect("dir"),
            vec![ick_staging_file_name(1)]
        );

        let direct = cell(&SimDisk::new());
        assert_eq!(direct.io_mode(), CkptIoMode::Direct);
        assert_eq!(direct.stats(0).io_mode_buffered, 0);
    }

    /// The probe writes (ADR-0088 D3 as amended): a filesystem that takes
    /// the `O_DIRECT` open but refuses the first direct write selects
    /// `Buffered` at boot — and the probe's own block is what catches it.
    #[test]
    fn probe_writes_a_block_so_a_refused_direct_write_selects_buffered() {
        let fs = SimDisk::new();
        fs.refuse_direct_writes_after(0);
        let ckpt = cell(&fs);
        assert_eq!(ckpt.io_mode(), CkptIoMode::Buffered);
        assert_eq!(ckpt.stats(0).io_mode_downgrades, 0, "a boot decision, not a downgrade");
        assert!(
            fs.list_dir(Path::new("data/shard-0/ckpt")).expect("dir").is_empty(),
            "no probe file left behind"
        );
        // One allowed write: the probe's block passes, the mode is Direct.
        let fs = SimDisk::new();
        fs.refuse_direct_writes_after(1);
        assert_eq!(cell(&fs).io_mode(), CkptIoMode::Direct);
    }

    /// The in-band downgrade (ADR-0088 D3 as amended): `EINVAL` on a
    /// checkpoint op under `Direct` flips the cell to `Buffered` for
    /// good, aborts without the backoff, and the next stream opens
    /// buffered — `create_meta`, which the refusing disk accepts.
    #[test]
    fn refused_direct_write_downgrades_once_and_retries_at_once() {
        let fs = SimDisk::new();
        fs.refuse_direct_writes_after(1);
        let mut ckpt = cell(&fs);
        assert!(ckpt.io_mode_direct());
        ckpt.requested = true;
        ckpt.open_stream(1, Lsn::new(SegmentId(0), 40), vec![16], false, Nanos::ZERO)
            .expect("direct stream");
        ckpt.abort_refused_direct("I/O");
        assert!(matches!(ckpt.phase, CkptPhase::Idle));
        assert!(!ckpt.io_mode_direct());
        assert_eq!(ckpt.io_mode(), CkptIoMode::Buffered);
        let stats = ckpt.stats(0);
        assert_eq!((stats.aborted, stats.io_mode_buffered, stats.io_mode_downgrades), (1, 1, 1));
        assert!(!ckpt.tick_backoff(), "no backoff: the mode changed, retry now");
        assert_eq!(
            ckpt.should_begin(0, 0, None),
            Some(CkptCause::Manual),
            "the trigger state is untouched"
        );
        ckpt.open_stream(2, Lsn::new(SegmentId(0), 80), vec![16], false, Nanos::ZERO)
            .expect("buffered stream after the downgrade");
        assert!(matches!(ckpt.phase, CkptPhase::Stream(_)));
    }

    /// N15 (batch 33, found by the `m4-tiered` `EINVAL` arm): the manual
    /// latch is consumed at begin, so an aborted checkpoint used to drop
    /// the request — `INF.CKPT WAIT` then hung until the bytes trigger
    /// (256 MiB by default; forever on an idle node). The abort hands
    /// the request back; the retry answers it.
    #[test]
    fn an_aborted_manual_checkpoint_keeps_its_request() {
        let fs = SimDisk::new();
        let mut ckpt = cell(&fs);
        ckpt.requested = true;
        ckpt.consume_request();
        assert!(!ckpt.requested, "the latch is consumed at begin");
        ckpt.open_stream(1, Lsn::new(SegmentId(0), 40), vec![16], false, Nanos::ZERO)
            .expect("stream");
        ckpt.abort("test", "injected");
        assert!(ckpt.requested, "an abort re-arms the manual request");
        while ckpt.tick_backoff() {}
        let begins = ckpt.should_begin(0, 0, None);
        assert_eq!(begins, Some(CkptCause::Manual), "the retry serves the request");
        // The in-band downgrade path too.
        let fs = SimDisk::new();
        fs.refuse_direct_writes_after(1);
        let mut ckpt = cell(&fs);
        ckpt.requested = true;
        ckpt.consume_request();
        ckpt.open_stream(2, Lsn::new(SegmentId(0), 80), vec![16], false, Nanos::ZERO)
            .expect("stream");
        ckpt.abort_refused_direct("I/O");
        let begins = ckpt.should_begin(0, 0, None);
        assert_eq!(begins, Some(CkptCause::Manual), "the downgrade retry serves the request");
        // A bytes-triggered checkpoint hands nothing back.
        let mut ckpt = cell(&SimDisk::new());
        ckpt.consume_request();
        ckpt.open_stream(1, Lsn::new(SegmentId(0), 40), vec![16], false, Nanos::ZERO)
            .expect("stream");
        ckpt.abort("test", "injected");
        assert!(!ckpt.requested, "no request, nothing to hand back");
    }

    /// A footer's sync is timed to its end durable; one still owed at the next
    /// footer, its attempt ended, to that footer, so that each asked sync has
    /// its interval in the sum.
    #[test]
    fn a_second_footer_folds_the_interval_the_first_left_open() {
        let at = |seq| Some(DurableThrough::at(seq, SegmentId(0)));
        let mut sync = EndSync::default();
        sync.pushed(ImageEnd::at(7), Nanos(100));
        sync.observed(at(6), Nanos(130));
        assert_eq!(sync.ns_sum(), 0, "its end is not durable");
        sync.pushed(ImageEnd::at(9), Nanos(150));
        assert_eq!(sync.ns_sum(), 50, "the ended attempt's, to the second footer");
        sync.observed(at(8), Nanos(160));
        assert_eq!(sync.ns_sum(), 50, "the first one's end is no longer asked");
        sync.observed(at(9), Nanos(170));
        sync.observed(at(9), Nanos(190));
        assert_eq!(sync.ns_sum(), 70, "the second's, once");
    }

    /// What began an attempt.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Began {
        Request,
        Interval,
        Both,
        Pressure,
    }

    /// A tiered table is owed a landing, beside a refused write.
    const OWED: Option<LandingOwed> = Some(LandingOwed::for_test(true, false));

    /// How it ended.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Ended {
        Abort,
        RefusedRename,
        Abandon,
        Named,
    }

    /// The automatic trigger's floor, and what the walk staged past the begin:
    /// an interval derived from the image is past it, the floor is not.
    const FLOOR: u64 = 6_000;
    const PAST_BEGIN: u64 = 7_000;
    /// The automatic trigger's record cap, and the records staged at the begin.
    const CAP_RECORDS: u64 = 100;
    const RECORDS_AT_BEGIN: u64 = 50;
    const EIO: i32 = 5;

    /// Drives `ckpt` through an attempt `began` began and `ended` ended, and
    /// answers the log's frame bytes after it.
    fn attempt(fs: &SimDisk, ckpt: &mut CkptCell<SimDisk>, began: Began, ended: Ended) -> u64 {
        let (at_begin, cause) = match began {
            Began::Request => (FLOOR / 4, CkptCause::Manual),
            Began::Interval => (FLOOR, CkptCause::Interval),
            Began::Both => (FLOOR, CkptCause::Manual),
            Began::Pressure => (FLOOR / 4, CkptCause::DiskPressure(OWED.expect("owed"))),
        };
        ckpt.requested = matches!(began, Began::Request | Began::Both);
        let owed = if began == Began::Pressure { OWED } else { None };
        assert_eq!(ckpt.should_begin(at_begin, 0, owed), Some(cause), "{began:?} begins it");
        ckpt.consume_request();
        (ckpt.bytes_at_begin, ckpt.records_at_begin) = (at_begin, RECORDS_AT_BEGIN);
        ckpt.attempt_bytes = u64::MAX;
        let need = DiskNeed { owed, ..DiskNeed::default() };
        ckpt.begun(Nanos::ZERO, cause, &need);
        assert_eq!(ckpt.attempt_bytes, 0, "the last one's bytes are not this one's");
        ckpt.open_stream(1, Lsn::new(SegmentId(0), 40), vec![16], false, Nanos::ZERO)
            .expect("stream");
        let CkptPhase::Stream(st) = &mut ckpt.phase else { panic!("the walk is out") };
        st.in_flight = None;
        st.finish = Finish::Synced(ImageEnd::at(1));
        let image_bytes = st.stream.file_bytes();
        assert!(2 * image_bytes > PAST_BEGIN.max(FLOOR), "an image of {image_bytes} bytes");
        let mut manifest = swap(fs);
        match ended {
            Ended::Abort => ckpt.abort("test", "injected"),
            Ended::RefusedRename => {
                fs.remove_file(&ckpt.dir.join(ick_staging_file_name(1))).expect("the staging file");
                assert!(ckpt.publish(0).is_none(), "nothing to rename");
                assert_eq!(ckpt.stats(0).aborted, 1, "a refused rename is an abort");
            }
            Ended::Abandon | Ended::Named => {
                let image = ckpt.publish(0).expect("renamed");
                let dir = fs.open_dir(&ckpt.dir).expect("the ckpt directory");
                let token = manifest.next_token();
                let queued = Queued::ask_dir(image, dir, token, |_| {});
                manifest.phase = SwapPhase::IckDirQueued(queued);
                if ended == Ended::Named {
                    let reaped = Completion { token, result: CompletionResult::Synced };
                    let landed = Landed::of(&reaped).expect("a landed barrier");
                    ckpt.discharge(manifest.on_synced(landed).expect("named"));
                } else {
                    let image = manifest.on_sync_error(EIO).expect("abandoned");
                    ckpt.hand_back(Some(image.begin()));
                    assert!(manifest.idle(), "the next attempt's transition");
                    assert_eq!(manifest.stats().abandoned, 1);
                    let queued: Vec<_> = manifest.gc_queue.iter().map(DueUnlink::path).collect();
                    let ick = ckpt.dir.join(ick_file_name(1));
                    assert_eq!(queued, [ick], "its `.ick` is queued for unlink");
                }
            }
        }
        // Its pace judges it by its own file, and its pause begins at its end
        // (ADR-0236 A2.2).
        assert_eq!(ckpt.attempt_bytes, image_bytes, "{began:?}, {ended:?}");
        let pressed = began == Began::Pressure;
        let aborts = u64::from(pressed && ended != Ended::Named);
        assert_eq!(ckpt.pressure.stats().aborts, aborts, "{began:?}, {ended:?}");
        ckpt.at_rest(Nanos::ZERO);
        let next = ckpt.pressure.due(Nanos::ZERO, &need);
        assert_eq!(next, None, "{began:?}, {ended:?}: the next begins with no pause");
        at_begin + PAST_BEGIN
    }

    fn swap(fs: &SimDisk) -> ManifestCell<SimDisk> {
        let dirs = create_cell_dirs(fs, Path::new("data/shard-0")).expect("dirs");
        let id = KeyHashId::from_u64(7);
        ManifestCell::new(fs.clone(), "data/shard-0".into(), dirs.ckpt, 0, id, None)
    }

    /// An attempt that ends before its name is durable hands back what began
    /// it, as that cause and no other: a request the latch, an interval its
    /// own base, with the interval cause left on and turned off (ADR-0221 D4,
    /// ADR-0180 R1, R4), disk pressure nothing: it is asked again (ADR-0236
    /// A2.3). One that is named discharges it.
    #[test]
    fn an_ended_attempt_hands_back_what_began_it() {
        for began in [Began::Request, Began::Interval, Began::Both, Began::Pressure] {
            for ended in [Ended::Abort, Ended::RefusedRename, Ended::Abandon, Ended::Named] {
                for interval_on in [true, false] {
                    let row = format!("({began:?}, {ended:?}, interval on {interval_on})");
                    let fs = SimDisk::new();
                    let dirs = create_cell_dirs(&fs, Path::new("data/shard-0")).expect("dirs");
                    let cfg = CkptConfig {
                        interval_bytes: FLOOR,
                        replay_records_per_s: CAP_RECORDS,
                        replay_budget_s: 1,
                        ..CkptConfig::default()
                    };
                    let mut ckpt = CkptCell::new(fs.clone(), dirs.ckpt, 0, cfg).expect("cell");
                    let frames = attempt(&fs, &mut ckpt, began, ended);
                    if !interval_on {
                        ckpt.cfg.interval_bytes = 0;
                    }
                    while ckpt.tick_backoff() {}
                    let owed = ended != Ended::Named;
                    let by_request = owed && matches!(began, Began::Request | Began::Both);
                    assert_eq!(ckpt.requested, by_request, "the latch, {row}");
                    let begins = by_request || (owed && interval_on);
                    let begun = ckpt.should_begin(frames, 1, None);
                    assert_eq!(begun.is_some(), begins, "what begins, {row}");
                    let pressed = ckpt.should_begin(frames, 1, OWED);
                    assert_eq!(pressed, begun.or(OWED.map(CkptCause::DiskPressure)), "{row}");
                    // The record cap alone, short of it since the begin and at it.
                    let since =
                        |records| ckpt.should_begin(0, RECORDS_AT_BEGIN + records, None).is_some();
                    assert_eq!(since(CAP_RECORDS - 1), begins, "short of the cap, {row}");
                    assert_eq!(since(CAP_RECORDS), by_request || interval_on, "the cap, {row}");
                }
            }
        }
    }

    /// An ended attempt's marker is the next attempt's while no record
    /// follows it, whatever number of attempts end there; a record spends it,
    /// and the attempt serves the request epoch of its own begin.
    #[test]
    fn an_ended_attempts_marker_begins_the_next_until_a_record_follows_it() {
        let begin_lsn = Lsn::new(SegmentId(0), 40);
        let mut ckpt = cell(&SimDisk::new());
        assert!(!ckpt.begin_at_kept_marker(1, 0), "a life's first attempt stages its own");
        ckpt.bytes_at_begin = 900;
        ckpt.records_at_begin = 7;
        for id in 1..4 {
            ckpt.req_epoch = id;
            ckpt.open_stream(id, begin_lsn, vec![16], false, Nanos::ZERO).expect("stream");
            ckpt.abort("test", "injected");
            assert!(ckpt.begin_at_kept_marker(id + 1, 7), "attempt {}", id + 1);
            assert!(
                matches!(ckpt.phase, CkptPhase::Begun { id: at, begin_lsn: lsn }
                    if at == id + 1 && lsn == begin_lsn),
                "it begins at the marker's position"
            );
            assert_eq!(ckpt.epoch_in_flight, id, "the epoch read at its own begin");
            assert_eq!((ckpt.bytes_at_begin, ckpt.records_at_begin), (900, 7), "its bases");
        }
        assert_eq!(ckpt.stats(7).marker_reuses, 3);
        ckpt.open_stream(4, begin_lsn, vec![16], false, Nanos::ZERO).expect("stream");
        ckpt.abort("test", "injected");
        assert!(!ckpt.begin_at_kept_marker(5, 8), "a record follows it");
        assert!(!ckpt.begin_at_kept_marker(5, 7), "spent: it is offered once");
    }

    /// A table's walk is ahead from an attempt's begin to the walk's own, under
    /// the attempt's id, and at no other time (ADR-0260 D10).
    #[test]
    fn a_tables_walk_is_ahead_until_it_begins_under_the_attempts_id() {
        let begin_lsn = Lsn::new(SegmentId(0), 40);
        let mut ckpt = cell(&SimDisk::new());
        for id in [2, 3] {
            let ahead = |ckpt: &CkptCell<SimDisk>| {
                [None, Some(id - 1), Some(id)].map(|walked| ckpt.walk_ahead(walked))
            };
            assert_eq!(ahead(&ckpt), [false; 3], "no attempt in flight, {id} next");
            ckpt.phase = CkptPhase::Begun { id, begin_lsn };
            assert_eq!(ahead(&ckpt), [true, true, false], "attempt {id}, begun");
            ckpt.open_stream(id, begin_lsn, vec![16], false, Nanos::ZERO).expect("stream");
            assert_eq!(ahead(&ckpt), [true, true, false], "attempt {id}, walking");
            ckpt.abort("test", "injected");
        }
    }

    /// An aborted checkpoint holds the trigger for a backoff of slices, so a
    /// persistent fault does not begin an attempt in each.
    #[test]
    fn abort_backs_off_before_the_trigger_refires() {
        let fs = SimDisk::new();
        let mut ckpt = cell(&fs);
        assert!(!ckpt.tick_backoff(), "fresh cell: no backoff");
        ckpt.requested = true;
        ckpt.open_stream(1, Lsn::new(SegmentId(0), 40), vec![16], false, Nanos::ZERO)
            .expect("stream");
        ckpt.abort("test", "injected");
        assert!(matches!(ckpt.phase, CkptPhase::Idle));
        assert_eq!(ckpt.stats(0).aborted, 1);
        let mut held = 0;
        while ckpt.tick_backoff() {
            held += 1;
        }
        assert_eq!(held, ABORT_BACKOFF_SLICES);
        let begins = ckpt.should_begin(0, 0, None);
        assert_eq!(begins, Some(CkptCause::Manual), "the manual request survives the backoff");
        assert!(!ckpt.tick_backoff(), "backoff is one-shot per abort");
    }

    /// `interval_bytes = 0` turns the interval cause off and no other: a tiered
    /// table that is owed a landing begins a checkpoint, and with none owed
    /// nothing does, whatever the log grew by (ADR-0236 A2.1).
    #[test]
    fn disk_pressure_begins_a_checkpoint_with_the_interval_off() {
        let fs = SimDisk::new();
        let dirs = create_cell_dirs(&fs, Path::new("data/shard-0")).expect("dirs");
        let cfg = CkptConfig { interval_bytes: 0, ..CkptConfig::default() };
        let mut ckpt = CkptCell::new(fs.clone(), dirs.ckpt, 0, cfg).expect("cell");
        assert_eq!(ckpt.should_begin(u64::MAX, u64::MAX, None), None, "the interval cause is off");
        let need = DiskNeed { owed: OWED, ..DiskNeed::default() };
        let owed = ckpt.pressure.due(Nanos::ZERO, &need);
        let cause = ckpt.should_begin(0, 0, owed).expect("NO CAUSE: a landing is owed");
        assert_eq!(Some(cause), OWED.map(CkptCause::DiskPressure));
        ckpt.begun(Nanos::ZERO, cause, &need);
        assert_eq!(ckpt.stats(0).pressure.attempts, 1);
    }

    /// A record cap of none is no cap: the bytes alone begin a checkpoint.
    #[test]
    fn a_record_cap_of_zero_begins_nothing() {
        let fs = SimDisk::new();
        let dirs = create_cell_dirs(&fs, Path::new("data/shard-0")).expect("dirs");
        let cfg = CkptConfig { interval_bytes: FLOOR, replay_budget_s: 0, ..CkptConfig::default() };
        let ckpt = CkptCell::new(fs.clone(), dirs.ckpt, 0, cfg).expect("cell");
        assert_eq!(ckpt.should_begin(FLOOR - 1, u64::MAX, None), None);
        assert_eq!(ckpt.should_begin(FLOOR, 0, None), Some(CkptCause::Interval));
    }

    /// A refusal that repeats is said once at its first time, then at most
    /// once a second, and the line counts what it did not say.
    #[test]
    fn a_repeating_refusal_is_said_at_most_once_a_second() {
        let mut line = RefusalLine::default();
        let second = REFUSAL_LINE_INTERVAL.0;
        let rows = [
            (5, Some(0)),
            (6, None),
            (5 + second - 1, None),
            (5 + second, Some(2)),
            (5 + second, None),
            (5 + 2 * second, Some(1)),
        ];
        for (now, want) in rows {
            assert_eq!(line.due(Nanos(now)), want, "at {now} ns");
        }
    }
}
