//! The M2-S18 simulated disk (ADR-0020 D6, master plan §17.1): a
//! [`SegmentFs`] whose un-fsynced state **loses, tears, and reorders** on
//! a power cut — fsync is the only barrier honored, conservatively
//! modeling what real filesystems permit (POSIX; ext4/XFS journaling
//! semantics as studied in Pillai et al., OSDI '14).
//!
//! Two layers per file:
//! - the **OS view** — what reads, `list_dir`, `file_size` see: durable
//!   state plus every pending effect applied in issue order (the page
//!   cache outlives nothing);
//! - the **durable image** — what survives a power cut.
//!
//! The model:
//! - **Data** is volatile until `sync_data` on that file (fdatasync
//!   class — persists the file's data *and* length). Files are inodes:
//!   an open handle follows its inode across renames, and syncing
//!   through a handle syncs the inode (POSIX fd semantics).
//! - **Metadata** (create / rename / remove) is a per-directory pending
//!   op queue, volatile until `sync_dir` on the parent. A power cut
//!   keeps a seeded **prefix** of each directory's queue — journal
//!   commits are atomic and ordered within a directory — while
//!   directories are mutually independent (POSIX promises no cross-file
//!   ordering without fsync). A file whose create did not survive
//!   vanishes with all its data, fdatasync'd or not (the classic
//!   fsync-the-directory lesson); a remove that did not survive
//!   resurrects the file (ADR-0221 D16's boot-GC re-collection).
//! - `create_segment`'s prealloc **length** is durable-if-the-name-
//!   survives (`StdSegmentFs` syncs the file at create; the blocks are
//!   holes — ADR-0119 D1); `create_segment_unsynced`'s length is pending
//!   until a barrier on the fd, like its bytes (F-L04-05, ADR-0119 A2);
//!   `create_meta` carries no durability side effects (ADR-0221 D15).
//! - A `Direct` tier file (`create_tier`/`open_tier`) and a `Direct`
//!   segment assert the `O_DIRECT` alignment contract on every write
//!   (offset and length on the 4 KiB block) — the sim catches what tmpfs
//!   swallows (F-L04-14, ADR-0119 A1).
//! - **Power cut** ([`SimDisk::power_cut`]): per surviving inode, each
//!   pending write is split into **sectors** (`sector_bytes` grid,
//!   absolute file offsets); each sector independently survives a
//!   seeded coin, and surviving pieces apply in a seeded **permutation**
//!   of the writes (reorder — an *older* version of a range may survive
//!   a newer one: writeback may have flushed the old bytes before the
//!   overwrite, and the cut lands between). Unwritten gaps read as
//!   zeros — exactly the `AllZero`/`Garbage` residue the M2-S14
//!   taxonomy classifies. All draws come from one seeded `SplitMix64`
//!   over canonical (`BTreeMap`) iteration: same seed over the same op
//!   sequence ⇒ byte-identical surviving image (L7 — the S18 CI
//!   assert).
//! - **Cut scheduling**: [`SimDisk::cut_after_ops`] arms a dead switch —
//!   after `n` further mutating ops every operation fails with a named
//!   error until `power_cut` materializes the surviving image and
//!   revives the disk (the `MemFs::fail_after_ops` shape). Chosen-LSN /
//!   boundary schedules compose from this plus the named fault points
//!   (ADR-0019: the S19 sweep's currency).
//!
//! Recorded simplifications (ADR-0020): directories themselves are
//! durable at creation (file *entries* are the modeled thing), but for one
//! made under a parent whose `DirSync` then failed, which the next cut takes
//! with all it holds, whatever later sync answered `Ok` (ADR-0255 D8); the
//! per-sector survival coin is fixed at 1/2 (sweep diversity comes from
//! seeds); no capacity/ENOSPC modeling (`MemFs` owns that discipline);
//! renames are same-directory only (every caller's protocol is —
//! cross-directory renames are rejected loudly).
//!
//! Driver tier: [`SimDisk`] hands out fake fds (`raw_fd`, high base) so
//! the `inf-sim` driver executes `LogWrite`/`Fdatasync` against the same
//! disk ([`SimDisk::driver_write_at`] / [`SimDisk::driver_fdatasync`] —
//! ADR-0020 D7). A `SimDisk` must only ever pair with the sim driver: a
//! real driver on a fake fd fails loudly with `EBADF`, never corrupts.
//!
//! **Write-through** (M4.5-S34, ADR-0086 D8): [`SimDisk::driver_write_
//! through`] models a FUA-class write — the bytes reach the durable image
//! at completion, earlier pending writes overlapping the range are
//! superseded (a device cannot resurrect a cached write over a later
//! FUA-acknowledged one to the same sectors), and later plain writes to
//! the range are ordinary pending writes again. `Direct`-mode segments are
//! created **empty** with a preallocation target so the rotor's driver
//! zero-fill, its barrier, and the lost-barrier reopen all run here.
//!
//! **Allocation** (review 2026-08-30, F-L04-01 — ADR-0119): every inode
//! tracks which sectors are backed by written storage, in two layers
//! like the bytes. `written` is the OS view (`st_blocks`: a block counts
//! from the write on, a hole never does); `committed` is what a cut
//! keeps — a barrier commits every written sector's mapping, and the
//! cut's own coin commits the surviving pieces. `fully_allocated()` is
//! full `written` coverage of the file's length at its preallocation
//! target — the `st_blocks × 512 ≥ st_size` fact the std tier reads — so
//! a torn zero-fill (full length, holes underneath) reads `false` here
//! as it does on the device. A write-through is durable at completion with
//! its own mapping (ADR-0253 D3), as `RWF_DSYNC` on a direct write is. Into
//! a hole it costs an extent commit and loses nothing, so what a rotor that
//! *assumes* pre-zeroing shows is a count, [`SimDisk::throughs_unmapped`].
//!
//! **Per-file faults** (F-L04-02): [`SimDisk::inject`] arms `EIO` on the
//! next `n` reads or writes of one file — the single-op device failure
//! the dead switch (every op, every file) cannot express. The fault is
//! consumed by whichever tier issues the op (blocking or driver) and
//! touches no byte; [`SimDisk::faults_fired`] is the engagement witness.
//!
//! **Call log** ([`SimDisk::call_cursor`]): the disk logs each checkpoint
//! staging create, each rename onto a `MANIFEST` and the calls a step
//! trace is written from (`calls.rs` lists them) from inside the call,
//! with its result and the harness's last [`SimDisk::mark`], so an oracle
//! reads what the cell asked of the disk and when, never the cell's
//! counters. A reader holds a [`CallCursor`]; the harness releases what
//! every cursor has passed once a step ([`SimDisk::release_calls`]).

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use inf_foundation::rng::{Entropy, SplitMix64};
use inf_foundation::{FileOffset, hash64};

use super::{
    BatchEnd, DirStream, NameBatch, OpenedDir, ResumeKey, SegmentDir, SegmentFile, SegmentFs,
    SegmentIoMode, TierIoMode,
};

mod calls;
mod pending;
mod tier_ops;

use calls::CallLog;
pub use calls::{CallCursor, CallResult, DiskCall, DiskFile, DiskMark, DiskPhase, LoggedCall};
use pending::Pending;
pub use pending::SyncMark;

/// Fake-fd base for file handles (dir handles sit above it). High
/// enough that no simulated socket fd space collides. One fd per
/// *open* (F-L04-07): two handles on one inode are two fds, as the
/// kernel's open file descriptions are.
const FILE_FD_BASE: i64 = 0x4000_0000;
const DIR_FD_BASE: i64 = 0x6000_0000;

/// Sector granularity of power-cut tears.
pub const DEFAULT_SECTOR_BYTES: u32 = 512;

#[derive(Copy, Clone, Debug)]
pub struct SimDiskConfig {
    /// Tear granularity: pending writes survive per-sector on this grid.
    pub sector_bytes: u32,
    /// ADR-0202 D5, drawn per seed by the DST: at its next batch, a listing
    /// returns once more, before any new name, each name of its last batch
    /// removed since — clause (b)'s repeat, which a stream may make, so each
    /// boot consumer's `Gone` arm runs on this disk: the dropped sweep's
    /// under the simulator's draw, the live map's in the store's and the
    /// server's tests (ADR-0202 A1). A repeat moves no resume key, counts
    /// toward the batch's two bounds and is not repeated again;
    /// [`SimDisk::listing_repeats_served`] is its engagement counter.
    pub listing_repeats_removed: bool,
}

impl Default for SimDiskConfig {
    fn default() -> Self {
        SimDiskConfig { sector_bytes: DEFAULT_SECTOR_BYTES, listing_repeats_removed: false }
    }
}

/// Device service-time model (M2.5-S14): base heavy-tailed fsync latency
/// plus seeded stall episodes, drawn from one `SplitMix64` over the
/// deterministic per-fsync call order. Closes the model gap the S22
/// campaign exposed — sim fsyncs completed in zero virtual time, so the
/// group-commit batching pathology only expressed on a real 5 ms-fsync
/// device (commit.rs, ADR-0022 D3). A disk without a model armed is the
/// legacy instant device: every existing trace stays byte-identical.
#[derive(Clone, Debug)]
pub struct StallConfig {
    /// Floor service time every fsync pays (ns). ~50–200 µs models a
    /// warm NVMe fdatasync; 0 recovers the instant device.
    pub base_ns: u64,
    /// Heavy tail: with probability `tail_permille/1000` an fsync pays
    /// an extra `0..base_ns * tail_mult` ns (a second seeded draw).
    /// Models GC pauses / write-cache flush spikes.
    pub tail_permille: u32,
    pub tail_mult: u64,
    /// Stall episodes: roughly every `episode_gap_ns` (± gap/4 seeded
    /// jitter) the device wedges for `episode_ms_min..=episode_ms_max`;
    /// every fsync whose service window straddles the episode inherits
    /// the remaining stall (the device drains its queue in order).
    pub episode_gap_ns: u64,
    pub episode_ms_min: u64,
    pub episode_ms_max: u64,
    /// Write-through (FUA-class) service time (ns, M4.5-S34 / ADR-0086
    /// D8): a per-write barrier that does **not** queue on the serial
    /// flush timeline — the modeled difference between the classes. Same
    /// heavy tail as fsyncs (`tail_permille`/`tail_mult` over this base).
    /// 0 completes inline (every pre-S34 trace stays byte-identical).
    pub through_base_ns: u64,
    /// Plain (barrier-less) write service time (ns, M4.5-S35 / ADR-0087
    /// D7): the page-cache copy, or under `O_DIRECT` the device write
    /// without a barrier. Drawn independently per write, never on the
    /// serial flush timeline — so with K frames in flight plain writes
    /// complete in any order and a write can land **after** an fdatasync
    /// issued later, the shape the linked-sync drain rule must survive.
    /// Same heavy tail and stall-episode inheritance as the other
    /// classes. 0 completes inline (every pre-S35 trace byte-identical).
    pub write_base_ns: u64,
    /// Device bandwidth (M4.5-S36, ADR-0088 D8): every write — plain,
    /// write-through, zero-fill, checkpoint, tier — and every `TierRead`
    /// takes `len × 1e9 / rate` on a **shared per-disk byte timeline**
    /// (FIFO) in addition to its own off-timeline base draw; completion
    /// = max(base due, timeline finish). Large background writes now
    /// delay the foreground frame behind them — the contention the
    /// device budget exists for. 0 = unlimited (every existing trace
    /// byte-identical; reads stay inline).
    pub write_bytes_per_s: u64,
    pub read_bytes_per_s: u64,
    /// Wedged plain writes (ADR-0087 D2 as amended): every
    /// `wedge_every_writes`-th plain write (0 = never) completes
    /// `wedge_ns` later than its draw — one write held at the front of
    /// the pipeline while every later frame lands behind it, the shape
    /// that fills the completion ledger's reorder window. Off the flush
    /// timeline like every plain write: nothing else waits on it, only
    /// the written prefix does. 0 keeps every existing trace
    /// byte-identical.
    pub wedge_every_writes: u64,
    pub wedge_ns: u64,
}

impl StallConfig {
    /// The instant device: every op completes inline, in submission
    /// order — byte-identical to the pre-S14 sim. Name it when a scenario
    /// deliberately runs order-preserving (F-L04-06); the driver tier's
    /// durable boots refuse it.
    #[must_use]
    pub const fn instant() -> StallConfig {
        StallConfig {
            base_ns: 0,
            tail_permille: 0,
            tail_mult: 1,
            episode_gap_ns: u64::MAX,
            episode_ms_min: 0,
            episode_ms_max: 0,
            through_base_ns: 0,
            write_base_ns: 0,
            write_bytes_per_s: 0,
            read_bytes_per_s: 0,
            wedge_every_writes: 0,
            wedge_ns: 0,
        }
    }

    /// The smallest device that opens the ADR-0087 D7 window (F-L04-06):
    /// plain writes pay ~8 µs off the flush timeline, so a write can land
    /// after an fdatasync issued later; fsyncs, write-throughs and reads
    /// stay instant, no stall episodes, no bandwidth term. For driver-tier
    /// scenarios whose oracles are not about device timing.
    #[must_use]
    pub const fn write_reorder() -> StallConfig {
        StallConfig { write_base_ns: 8_000, ..StallConfig::instant() }
    }

    /// True when plain writes can complete out of submission order
    /// against a later fsync — `write_base_ns` or `write_bytes_per_s`
    /// non-zero, the exact condition [`SimDisk::schedule_write`] defers on.
    #[must_use]
    pub const fn opens_write_reorder_window(&self) -> bool {
        self.write_base_ns != 0 || self.write_bytes_per_s != 0
    }
}

impl Default for StallConfig {
    fn default() -> Self {
        StallConfig::instant()
    }
}

/// The armed model: one serial completion timeline (`device_free_at`)
/// keeps fsyncs FIFO — a stalled head delays everything queued behind it.
#[derive(Clone, Debug)]
struct StallModel {
    cfg: StallConfig,
    rng: SplitMix64,
    /// Serial device timeline: the next fsync starts no earlier than this.
    device_free_at: u64,
    /// The byte timeline (ADR-0088 D8): the next transfer starts no
    /// earlier than this; shared by every write and read class.
    bandwidth_free_at: u64,
    /// Next scheduled stall episode starts here...
    next_episode_at: u64,
    /// ...and lasts this long (memoized with the start, one draw each).
    episode_dur_ns: u64,
    /// Plain writes drawn so far — the wedge cadence's counter.
    plain_writes: u64,
    /// No barrier, and no write of the kinds `still` names, begins before this
    /// ([`SimDisk::stand_still_until`]).
    stands_until: u64,
    still: Still,
}

/// What a device that stands still leaves unanswered ([`SimDisk::stand_still_until`]).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Still {
    /// Its barriers, an fdatasync and a write-through write: a drive that takes
    /// writes into its cache and answers no flush.
    Barriers,
    /// Its plain writes too.
    WritesToo,
}

impl StallModel {
    fn new(cfg: StallConfig, seed: u64) -> StallModel {
        let mut model = StallModel {
            cfg,
            rng: SplitMix64::new(seed),
            device_free_at: 0,
            bandwidth_free_at: 0,
            next_episode_at: 0,
            episode_dur_ns: 0,
            plain_writes: 0,
            stands_until: 0,
            still: Still::Barriers,
        };
        model.arm_next_episode();
        model
    }

    /// One fsync's absolute completion time (virtual ns). Pure function
    /// of the seeded stream, the call order, and the injected `now_ns` —
    /// no ambient time or entropy (L7).
    fn schedule(&mut self, now_ns: u64) -> u64 {
        let start = now_ns.max(self.device_free_at).max(self.stands_until);
        let mut service_ns = self.cfg.base_ns;
        if self.cfg.tail_permille > 0
            && self.rng.next_below(1_000) < u64::from(self.cfg.tail_permille)
        {
            service_ns += self.rng.next_below(self.cfg.base_ns.max(1) * self.cfg.tail_mult);
        }
        // Advance fully-elapsed episodes into the present (the schedule
        // exists whether or not anyone fsynced through it), then let a
        // straddling fsync inherit the episode's remainder.
        while self.next_episode_at.saturating_add(self.episode_dur_ns) <= start {
            self.arm_next_episode();
        }
        if start.saturating_add(service_ns) >= self.next_episode_at {
            let episode_end = self.next_episode_at.saturating_add(self.episode_dur_ns);
            service_ns = service_ns.max(episode_end.saturating_sub(start));
            self.arm_next_episode();
        }
        let finish = start + service_ns;
        debug_assert!(finish >= self.device_free_at, "device timeline is monotone (FIFO)");
        self.device_free_at = finish;
        finish
    }

    /// One write-through barrier's absolute completion time (virtual ns,
    /// ADR-0086 D8). Drawn on the same seeded stream in call order; never
    /// advances `device_free_at` — a FUA write persists itself without
    /// the flush unit. A stall episode still wedges it (the whole device
    /// is wedged), which is what keeps the model honest about tails.
    fn schedule_through(&mut self, now_ns: u64, len: u64) -> u64 {
        let now_ns = now_ns.max(self.stands_until);
        let due = self.schedule_off_timeline(now_ns, self.cfg.through_base_ns);
        due.max(self.schedule_transfer(now_ns, len, self.cfg.write_bytes_per_s))
    }

    /// One plain write's absolute completion time (ADR-0087 D7): the same
    /// off-timeline draw as write-through over `write_base_ns`, then the
    /// byte timeline (ADR-0088 D8).
    fn schedule_write(&mut self, now_ns: u64, len: u64) -> u64 {
        let now_ns = match self.still {
            Still::Barriers => now_ns,
            Still::WritesToo => now_ns.max(self.stands_until),
        };
        let due = self.schedule_off_timeline(now_ns, self.cfg.write_base_ns);
        let due = due.max(self.schedule_transfer(now_ns, len, self.cfg.write_bytes_per_s));
        self.plain_writes += 1;
        if self.cfg.wedge_every_writes > 0
            && self.plain_writes.is_multiple_of(self.cfg.wedge_every_writes)
        {
            return due.saturating_add(self.cfg.wedge_ns);
        }
        due
    }

    /// One tier read's absolute completion time (ADR-0088 D8): the byte
    /// timeline alone (reads have no base draw — with the rate at 0 the
    /// driver keeps completing them inline).
    fn schedule_read(&mut self, now_ns: u64, len: u64) -> u64 {
        self.schedule_transfer(now_ns, len, self.cfg.read_bytes_per_s)
    }

    /// The shared byte timeline: `len × 1e9 / rate` of transfer, FIFO
    /// behind whatever is already queued. `now_ns` when the rate is 0.
    fn schedule_transfer(&mut self, now_ns: u64, len: u64, rate: u64) -> u64 {
        if rate == 0 {
            return now_ns;
        }
        let transfer_ns =
            u64::try_from(u128::from(len) * 1_000_000_000 / u128::from(rate)).unwrap_or(u64::MAX);
        let start = now_ns.max(self.bandwidth_free_at);
        let finish = start.saturating_add(transfer_ns);
        self.bandwidth_free_at = finish;
        finish
    }

    /// A per-op service time that does not queue on the serial flush
    /// timeline: base + the seeded heavy tail, inheriting a straddled
    /// stall episode's remainder (the device wedges for every class).
    fn schedule_off_timeline(&mut self, now_ns: u64, base_ns: u64) -> u64 {
        let mut service_ns = base_ns;
        if self.cfg.tail_permille > 0
            && self.rng.next_below(1_000) < u64::from(self.cfg.tail_permille)
        {
            service_ns += self.rng.next_below(base_ns.max(1) * self.cfg.tail_mult);
        }
        while self.next_episode_at.saturating_add(self.episode_dur_ns) <= now_ns {
            self.arm_next_episode();
        }
        if now_ns.saturating_add(service_ns) >= self.next_episode_at {
            let episode_end = self.next_episode_at.saturating_add(self.episode_dur_ns);
            service_ns = service_ns.max(episode_end.saturating_sub(now_ns));
        }
        now_ns + service_ns
    }

    fn arm_next_episode(&mut self) {
        let gap = self.cfg.episode_gap_ns;
        // gap ± gap/4: `gap - gap/4 + uniform(0 .. gap/2)`.
        let jitter = if gap >= 4 { self.rng.next_below(gap / 2) } else { 0 };
        self.next_episode_at =
            self.next_episode_at.saturating_add(gap - gap / 4).saturating_add(jitter);
        let span_ms = self.cfg.episode_ms_max.saturating_sub(self.cfg.episode_ms_min);
        let dur_ms = self.cfg.episode_ms_min
            + if span_ms > 0 { self.rng.next_below(span_ms + 1) } else { 0 };
        self.episode_dur_ns = dur_ms.saturating_mul(1_000_000);
    }
}

/// A per-file device fault (F-L04-02): one file, one op class, a count.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum DeviceFault {
    /// The next reads answer `EIO` (a latent sector error).
    ReadEio,
    /// The next writes answer `EIO` and land nothing.
    WriteEio,
    /// The next data barriers answer `EIO` and make nothing durable; the
    /// writes stay pending, so a later barrier may still cover them.
    SyncEio,
    /// The next data barriers answer `EIO` and mark their writes clean, as
    /// the kernel does once it has reported the error: a reader is served
    /// them, a later barrier answers `Ok` and writes none of them, and a cut
    /// takes them. Bytes written again are ordinary writes; the kernel would
    /// write the rest of their page with them, and the model does not.
    SyncEioClean,
}

/// The bytes of a file a harness reads back ([`SimDisk::read_back`]).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Layer {
    /// What a live reader is served.
    Written,
    /// What the file's barriers and its write-throughs made durable.
    Durable,
}

/// `EIO` as the kernel returns it (`raw_os_error() == Some(5)`).
fn eio() -> io::Error {
    io::Error::from_raw_os_error(libc::EIO)
}

#[cfg(test)]
thread_local! {
    /// Bytes the model copied wholesale — `Inode::sync` images and
    /// `image()` clones — the perf witness for the sync / digest rows.
    static COPIED_BYTES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn note_copied(bytes: usize) {
    COPIED_BYTES.with(|c| c.set(c.get() + bytes as u64));
}

#[cfg(not(test))]
#[inline(always)]
fn note_copied(_bytes: usize) {}

/// Sector coverage of one inode — a bitset over the tear grid.
#[derive(Clone, Debug, Default)]
struct SectorMap {
    bits: Vec<u64>,
}

impl SectorMap {
    fn contains(&self, sector: u64) -> bool {
        let word = usize::try_from(sector / 64).expect("sector index fits usize");
        self.bits.get(word).is_some_and(|w| w & (1 << (sector % 64)) != 0)
    }

    /// Marks every sector in `[from, to)`.
    fn set_range(&mut self, from: u64, to: u64) {
        for sector in from..to {
            let word = usize::try_from(sector / 64).expect("sector index fits usize");
            if word >= self.bits.len() {
                self.bits.resize(word + 1, 0);
            }
            self.bits[word] |= 1 << (sector % 64);
        }
    }

    /// True when every sector in `[0, to)` is marked.
    fn covers(&self, to: u64) -> bool {
        (0..to).all(|sector| self.contains(sector))
    }

    /// Drops every sector at or past `to`.
    fn truncate(&mut self, to: u64) {
        for sector in to..(self.bits.len() as u64 * 64) {
            let word = usize::try_from(sector / 64).expect("sector index fits usize");
            self.bits[word] &= !(1 << (sector % 64));
        }
    }
}

#[derive(Clone, Debug, Default)]
struct Inode {
    /// Survives any power cut (fsync-covered bytes + length).
    durable: Vec<u8>,
    /// The OS view: durable + pending applied in issue order.
    os: Vec<u8>,
    /// The effects no barrier has committed.
    pending: Pending,
    /// Preallocation target of a `Direct`-mode segment (ADR-0086 D8 as
    /// amended by ADR-0119): `fully_allocated` ⇔ the OS length reached
    /// it **and** `written` covers it. 0 for every other file (its own
    /// length is the target).
    prealloc_target: u64,
    /// The allocation grid — the disk's `sector_bytes`.
    sector: u64,
    /// Sectors backed by written storage in the OS view (`st_blocks`).
    written: SectorMap,
    /// Sectors whose mapping a barrier, a write-through or a cut committed
    /// (ADR-0253 D1).
    committed: SectorMap,
    /// Per-file faults armed (F-L04-02): the next `n` reads / writes on
    /// this inode answer `EIO` and touch nothing.
    read_faults_left: u64,
    write_faults_left: u64,
    sync_faults_left: u64,
    sync_clean_faults_left: u64,
    /// Direct-meta refusal budget (ADR-0088 D3 as amended): `Some(n)` on
    /// a `create_meta_direct` inode while the disk's refusal is armed —
    /// `n` more direct writes to *this file* succeed, every later one
    /// answers `InvalidInput`. `None` on every other inode.
    direct_writes_left: Option<u64>,
}

/// One open file description (F-L04-07): the fd's inode and the mode
/// of *this* open. `O_DIRECT` lives here, as in the kernel — a segment
/// created `Direct` and reopened `Buffered` (ADR-0086 D7's packed tail)
/// has one checked and one unchecked fd on the same inode. Dropping the
/// [`SimFile`] closes the fd: a driver op naming it answers `EBADF`, as
/// the kernel would — a staged op outliving its handle is a
/// use-after-close the model refuses to serve (F-L01-02).
#[derive(Debug, Clone, Copy)]
struct OpenFile {
    ino: u64,
    /// Opened `O_DIRECT` (segments, tier files, v3 checkpoints): every
    /// write through this fd must be [`crate::ckpt::ICK_BLOCK_ALIGN`]-
    /// aligned in offset and length, asserted so the simulator catches
    /// what tmpfs swallows (ADR-0088 D3).
    direct: bool,
    /// The family of the name this open was made by, when the call log
    /// holds that family's writes or barriers (`calls.rs`): the log reads
    /// the file's name only for such an fd.
    logged: Option<DiskFile>,
    /// This open created the file: its writer's descriptor. An open of a name
    /// that stood is a reader's, or a tail's reopened to append.
    created: bool,
    owner: FdOwner,
}

/// Whose a descriptor of the table is, and so what ends it.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum FdOwner {
    /// A [`SimFile`]'s: its last drop closes it.
    Handle,
    /// The driver's answer to a `TierCreate`: it reads and writes, and a
    /// `Close` operation ends it, or a cut.
    Created,
    /// The driver's answer to a `TierOpen`: as [`Self::Created`], and it
    /// serves reads alone.
    Opened,
}

impl Inode {
    /// The direct-write gate: counts this inode's budget down, then
    /// refuses with `InvalidInput` (the kernel's `EINVAL`).
    fn direct_write_gate(&mut self) -> io::Result<()> {
        match self.direct_writes_left {
            None => Ok(()),
            Some(0) => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "SimDisk: O_DIRECT write refused (refuse_direct_writes_after)",
            )),
            Some(ref mut n) => {
                *n -= 1;
                Ok(())
            }
        }
    }

    /// Consumes one armed read fault: `true` when this op must fail.
    fn take_read_fault(&mut self) -> bool {
        let fire = self.read_faults_left > 0;
        if fire {
            self.read_faults_left -= 1;
        }
        fire
    }

    fn take_write_fault(&mut self) -> bool {
        let fire = self.write_faults_left > 0;
        if fire {
            self.write_faults_left -= 1;
        }
        fire
    }

    /// The file's bytes in `layer`; a reader with none reads the OS view.
    fn layer(&self, layer: Option<Layer>) -> &[u8] {
        match layer {
            None | Some(Layer::Written) => &self.os,
            Some(Layer::Durable) => &self.durable,
        }
    }

    /// Consumes one armed barrier fault at the end of the barrier sent at
    /// `mark`: `true` when it must fail.
    fn take_sync_fault(&mut self, mark: SyncMark) -> bool {
        if self.sync_clean_faults_left > 0 {
            self.sync_clean_faults_left -= 1;
            self.pending.mark_clean(mark);
            return true;
        }
        let fire = self.sync_faults_left > 0;
        if fire {
            self.sync_faults_left -= 1;
        }
        fire
    }

    /// Sectors `[first, last)` touching the byte range `[offset, end)`.
    fn sectors(&self, offset: u64, end: u64) -> (u64, u64) {
        (offset / self.sector, end.div_ceil(self.sector))
    }

    /// Whether the mapping of every sector of `[offset, end)` is committed, so
    /// that a write-through there commits no extent of its own. None is while
    /// a truncate waits for its barrier.
    fn maps(&self, offset: u64, end: u64) -> bool {
        if self.pending.truncated() {
            return false;
        }
        let (first, last) = self.sectors(offset, end);
        (first..last).all(|sector| self.committed.contains(sector))
    }

    /// The disk's `issued`th effect: bytes in the page cache.
    fn write(&mut self, issued: u64, offset: u64, data: &[u8]) {
        self.show(offset, data);
        self.pending.write(issued, offset, data.to_vec());
    }

    /// Puts bytes in the OS view, with the storage behind them.
    fn show(&mut self, offset: u64, data: &[u8]) {
        let from = usize::try_from(offset).expect("offset fits usize");
        let end = from + data.len();
        if end > self.os.len() {
            self.os.resize(end, 0);
        }
        self.os[from..end].copy_from_slice(data);
        let (first, last) = self.sectors(offset, end as u64);
        self.written.set_range(first, last);
    }

    /// The disk's `issued`th effect: the file's length. The OS view honors it
    /// at once; the durable image takes it at the next barrier. A cut before
    /// then may keep the truncate or lose it, and where it is lost the writes
    /// beyond it may land (writeback that reached media before the journal's
    /// commit). That is why ADR-0056 D5 syncs before any new flush.
    fn truncate(&mut self, issued: u64, len: u64) {
        self.os.resize(usize::try_from(len).expect("length fits usize"), 0);
        self.pending.truncate(issued, len);
        // A shrink deallocates in the OS view; a grow is a hole.
        let (_, keep) = self.sectors(0, len);
        self.written.truncate(keep);
    }
}

/// One pending metadata op of a directory, issued as the disk's `issued`th
/// effect.
#[derive(Clone, Debug)]
struct QueuedMeta {
    issued: u64,
    op: MetaOp,
}

/// Per-directory pending metadata ops (issue order — the journal queue).
#[derive(Clone, Debug)]
enum MetaOp {
    Create { name: PathBuf, ino: u64 },
    Rename { from: PathBuf, to: PathBuf },
    Remove { name: PathBuf },
}

fn apply_meta(names: &mut BTreeMap<PathBuf, u64>, op: &MetaOp) {
    match op {
        MetaOp::Create { name, ino } => {
            names.insert(name.clone(), *ino);
        }
        MetaOp::Rename { from, to } => {
            if let Some(ino) = names.remove(from) {
                names.insert(to.clone(), ino);
            }
        }
        MetaOp::Remove { name } => {
            names.remove(name);
        }
    }
}

/// Which barriers a hold keeps from the device.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum HoldScope {
    /// Standalone fdatasyncs alone ([`SimDisk::hold_syncs`]).
    Standalone,
    /// Every barrier: standalone fdatasyncs, writes with a linked
    /// fdatasync and write-through writes ([`SimDisk::hold_barriers`]).
    EveryBarrier,
}

impl HoldScope {
    /// Whether a hold of this scope keeps a barrier of `kind`.
    #[must_use]
    pub fn admits(self, kind: BarrierKind) -> bool {
        match self {
            HoldScope::EveryBarrier => true,
            HoldScope::Standalone => match kind {
                BarrierKind::Standalone => true,
                BarrierKind::Linked | BarrierKind::WriteThrough => false,
            },
        }
    }
}

/// The barrier one driver op carries to the device, as a hold reads it.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum BarrierKind {
    /// A standalone fdatasync.
    Standalone,
    /// A write with its linked fdatasync.
    Linked,
    /// A write-through write: the write is the barrier.
    WriteThrough,
}

/// The disk's one hold: the files its predicate names and the barriers its
/// scope keeps. Arming a hold replaces the one armed before.
#[derive(Copy, Clone, Debug)]
struct SyncHold {
    named: fn(&Path) -> bool,
    scope: HoldScope,
}

/// The directories whose `open_dir` is refused, and with what: `EMFILE` or
/// `ENFILE` where the process or the box has no descriptor left.
#[derive(Copy, Clone, Debug)]
pub struct RefusedDirs {
    pub named: fn(&Path) -> bool,
    pub errno: i32,
}

#[derive(Clone, Debug, Default)]
struct DiskState {
    cfg: SimDiskConfig,
    /// Simplification: directories are durable at creation, until a failed
    /// sync of the parent forgets them.
    dirs: BTreeSet<PathBuf>,
    /// The directories no sync of their parent has covered, by the effect
    /// that made each.
    unsynced_dirs: BTreeMap<PathBuf, u64>,
    /// Those a failed sync of the parent dropped: a cut takes each.
    forgotten_dirs: BTreeSet<PathBuf>,
    /// Whether a cut takes `unsynced_dirs` too, as `fsync(2)` allows
    /// ([`SimDisk::cut_unsynced_dirs`]).
    unsynced_dirs_go: bool,
    /// Whose `open_dir` is refused, and with what
    /// ([`SimDisk::refuse_dir_opens`]).
    dir_opens_refused: Option<RefusedDirs>,
    /// OS-view namespace: name → inode.
    os_names: BTreeMap<PathBuf, u64>,
    /// Dir-fsync-committed namespace (what a cut starts from).
    durable_names: BTreeMap<PathBuf, u64>,
    /// Per-directory pending metadata ops, issue order.
    pending_meta: BTreeMap<PathBuf, Vec<QueuedMeta>>,
    /// Effects issued so far, on every file and directory. A cut does not
    /// reset it, so a mark of the dead life covers no effect of the next.
    issued: u64,
    inodes: BTreeMap<u64, Inode>,
    next_ino: u64,
    /// Open file descriptions by fd index (`raw_fd − FILE_FD_BASE`);
    /// an index below `next_file_fd` and absent here is a closed fd.
    open_files: BTreeMap<u64, OpenFile>,
    next_file_fd: u64,
    /// Driver ops that named a closed file descriptor (the `EBADF` arm of
    /// `open_file_mut`): on Linux the number would be reused, so each is an
    /// op landing on another file. The custody oracle reads it, and a
    /// correct node keeps it at zero.
    closed_fd_ops: u64,
    /// Dir-handle fd → directory (driver dir-fsync routing).
    dir_fds: BTreeMap<i64, PathBuf>,
    next_dir_fd: i64,
    /// The number an injected refusal of a driver's open or create answers
    /// with ([`SimDisk::answer_opens_with`]).
    open_errno: Option<i32>,
    /// `Some(n)`: n more mutating ops succeed, then everything fails
    /// until [`SimDisk::power_cut`] (the dead switch).
    ops_until_cut: Option<u64>,
    /// `create_meta_direct` answers `Unsupported` — a filesystem without
    /// `O_DIRECT` (ADR-0088 D3 as amended): the checkpoint's probed
    /// buffered fallback under the reactor tier.
    refuse_direct_meta: bool,
    /// `Some(n)`: every `create_meta_direct` file from now on takes `n`
    /// direct writes and answers `InvalidInput` (the kernel's `EINVAL`
    /// for a direct write the filesystem cannot take) to every later one
    /// — ADR-0088 D3 as amended: `Some(0)` fails the boot probe's own
    /// block (the open passed), `Some(1)` passes the one-block probe and
    /// refuses the checkpoint file's second block, the in-band
    /// downgrade's shape. Meta files only — the model is a ckpt
    /// directory whose filesystem cannot take direct writes; `Direct`
    /// log segments are untouched. `None` = every direct write succeeds.
    direct_meta_writes_allowed: Option<u64>,
    /// Cumulative **blocking** `SegmentFs::sync_dir` calls (M2.5-S01):
    /// the boot-storm oracle's observable — the ready path must issue
    /// zero of these (driver-ridden barrier syncs on dir handles do not
    /// count; they cannot block a reactor).
    sync_dir_calls: u64,
    /// Device service-time model (M2.5-S14). `None` = instant fsyncs,
    /// the pre-S14 behavior — every legacy trace stays byte-identical.
    stall: Option<StallModel>,
    /// The bytes the files of `cold/` directories may hold together: a write
    /// that would pass them lands nothing and answers `StorageFull`. `None`
    /// is a disk with room ([`SimDisk::set_cold_capacity`]).
    cold_capacity: Option<u64>,
    /// Per-file faults consumed (F-L04-02): the engagement witness.
    faults_fired: u64,
    /// Write-throughs whose mapping was not all committed ([`Inode::maps`]).
    throughs_unmapped: u64,
    /// `Some`: the barriers its scope admits, on files whose name its
    /// predicate accepts, are held by the driver until the hold lifts
    /// ([`SimDisk::hold_syncs`], [`SimDisk::hold_barriers`]).
    hold: Option<SyncHold>,
    /// `Some`: tier reads on files whose name the predicate accepts are
    /// held by the driver until the hold lifts ([`SimDisk::hold_reads`]).
    hold_reads: Option<fn(&Path) -> bool>,
    /// The directories whose `DirSync`s are held
    /// ([`SimDisk::hold_directory_syncs`]), and the files whose `TierCreate`s
    /// are ([`SimDisk::hold_creates`]).
    hold_directories: Option<fn(&Path) -> bool>,
    hold_creates: Option<fn(&Path) -> bool>,
    /// Listings opened on a present directory (ADR-0202 D5).
    listings_opened: u64,
    /// `next_batch` calls served.
    listing_batches: u64,
    /// Removed names a listing returned again (the repeat mode's
    /// engagement witness).
    listing_repeats_served: u64,
    /// The call log an oracle reads (`calls.rs`).
    calls: CallLog,
    /// The layer the harness reads ([`SimDisk::read_back`]); `None` while
    /// the code under test reads.
    reading_back: Option<Layer>,
}

impl DiskState {
    fn tick_op(&mut self) -> io::Result<()> {
        match self.ops_until_cut {
            None => Ok(()),
            Some(0) => {
                // Every call fails from here to the cut: none is logged.
                self.calls.dead(true);
                Err(io::Error::other("injected fault: power lost (sim disk dead)"))
            }
            Some(ref mut n) => {
                *n -= 1;
                Ok(())
            }
        }
    }

    /// The next effect's place in the disk's issue order.
    fn issue(&mut self) -> u64 {
        self.issued += 1;
        self.issued - 1
    }

    /// The mark of a barrier sent now.
    fn mark(&self) -> SyncMark {
        SyncMark(self.issued)
    }

    /// Queues `op` on `dir`'s journal, for that directory's barrier.
    fn queue_meta(&mut self, dir: PathBuf, op: MetaOp) {
        let issued = self.issue();
        self.pending_meta.entry(dir).or_default().push(QueuedMeta { issued, op });
    }

    fn dead_check(&self) -> io::Result<()> {
        if self.ops_until_cut == Some(0) {
            return Err(io::Error::other("injected fault: power lost (sim disk dead)"));
        }
        Ok(())
    }

    /// The open file description behind a driver file fd and its inode,
    /// refusing a closed one with `EBADF`, one never issued with
    /// `NotFound`, and one whose inode a power cut discarded with
    /// `NotFound` (the dead life's handle).
    fn open_file_mut(&mut self, fd: i32) -> io::Result<(OpenFile, &mut Inode)> {
        let index = file_fd_index(fd)?;
        if index >= self.next_file_fd {
            return Err(io::Error::new(io::ErrorKind::NotFound, format!("bad sim fd {fd}")));
        }
        let Some(open) = self.open_files.get(&index).copied() else {
            self.closed_fd_ops += 1;
            return Err(io::Error::from_raw_os_error(libc::EBADF));
        };
        let inode = self
            .inodes
            .get_mut(&open.ino)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("bad sim fd {fd}")))?;
        Ok((open, inode))
    }

    /// Issues an fd for a new open of `ino` in `direct` mode.
    fn open_fd(&mut self, open: OpenFile) -> u64 {
        let index = self.next_file_fd;
        self.next_file_fd += 1;
        self.open_files.insert(index, open);
        index
    }

    /// One write through an open file description, after its fd resolved:
    /// the direct gate, an armed fault, then the bytes. The call log
    /// holds it, with its result, when the file is the tail's or a root's.
    fn write_open(
        &mut self,
        open: OpenFile,
        offset: u64,
        data: &[u8],
        through: bool,
    ) -> io::Result<()> {
        if open.owner == FdOwner::Opened {
            return Err(io::Error::from_raw_os_error(libc::EBADF));
        }
        let result = self.write_inode(open, offset, data, through);
        if let Some((path, file)) = self.logged_name(open).filter(|(_, file)| file.logs_writes()) {
            let end_bytes = offset.saturating_add(data.len() as u64);
            let call = DiskCall::Write { file, offset_bytes: offset, end_bytes, through };
            self.calls.record(call, &path, CallResult::of(&result));
        }
        result
    }

    fn write_inode(
        &mut self,
        open: OpenFile,
        offset: u64,
        data: &[u8],
        through: bool,
    ) -> io::Result<()> {
        if self.cold_full(open.ino, offset.saturating_add(data.len() as u64)) {
            self.faults_fired += 1;
            return Err(io::Error::new(io::ErrorKind::StorageFull, "the disk is full"));
        }
        let issued = self.issue();
        let inode = self.inodes.get_mut(&open.ino).expect("open handle pins its inode");
        // Both tiers see the same direct-write physics (ADR-0088 D3 as
        // amended): alignment asserted, the refusal gate consulted.
        assert_direct_aligned(open.direct, offset, data.len());
        if open.direct {
            inode.direct_write_gate()?;
        }
        if inode.take_write_fault() {
            self.faults_fired += 1;
            return Err(eio());
        }
        if through {
            if !inode.maps(offset, offset + data.len() as u64) {
                self.throughs_unmapped += 1;
            }
            inode.write_through(issued, offset, data);
        } else {
            inode.write(issued, offset, data);
        }
        Ok(())
    }

    /// Whether a write that ends at `end` in inode `ino`, a file of a `cold/`
    /// directory, would take those directories' files past their capacity.
    fn cold_full(&self, ino: u64, end: u64) -> bool {
        let Some(capacity) = self.cold_capacity else { return false };
        let in_cold = |name: &Path| name.parent().is_some_and(|dir| dir.ends_with("cold"));
        let (mut held, mut grown) = (0u64, None);
        for (_, named) in self.os_names.iter().filter(|(name, _)| in_cold(name)) {
            let len = self.inodes[named].os.len() as u64;
            held += len;
            if *named == ino {
                grown = Some(end.saturating_sub(len));
            }
        }
        grown.is_some_and(|more| more > 0 && held.saturating_add(more) > capacity)
    }

    /// The end of a data barrier through an open file description: every
    /// write made before it was sent, at `mark`, is durable, or none newly is
    /// when an armed fault fails it. The call log holds it, with its result,
    /// when the file is of a logged family.
    fn sync_open(&mut self, open: OpenFile, mark: SyncMark) -> io::Result<()> {
        let inode = self.inodes.get_mut(&open.ino).expect("open handle pins its inode");
        let result = if inode.take_sync_fault(mark) {
            self.faults_fired += 1;
            Err(eio())
        } else {
            inode.sync(mark);
            Ok(())
        };
        if let Some((path, file)) = self.logged_name(open) {
            let left_bytes = self.inodes[&open.ino].pending.volatile_span();
            let call = DiskCall::Sync { file, left_bytes };
            self.calls.record(call, &path, CallResult::of(&result));
        }
        result
    }

    /// For an fd opened by a logged family's name: the first name that
    /// reaches its inode now, empty when none does, and the family of that
    /// name (the open's when the file has no name left, or one of no
    /// family). One pass over the OS names, made for such an fd alone.
    fn logged_name(&self, open: OpenFile) -> Option<(PathBuf, DiskFile)> {
        let opened = open.logged?;
        let named = self.os_names.iter().find(|&(_, &named)| named == open.ino);
        let path = named.map(|(name, _)| name.clone()).unwrap_or_default();
        let file = DiskFile::of(&path).unwrap_or(opened);
        Some((path, file))
    }

    /// The description file handle `fd` holds; a handle's fd stays in the
    /// table until its drop.
    fn handle_open(&self, fd: u64, ino: u64, direct: bool) -> OpenFile {
        let open = self.open_files.get(&fd);
        let logged = open.and_then(|open| open.logged);
        let created = open.is_some_and(|open| open.created);
        OpenFile { ino, direct, logged, created, owner: FdOwner::Handle }
    }

    /// The end of a directory's barrier sent at `mark`, logged by the call.
    fn sync_directory(&mut self, dir: &Path, mark: SyncMark) {
        self.commit_dir(dir, mark);
        self.calls.record(DiskCall::DirectorySync, dir, CallResult::Ok);
    }

    /// Commits the metadata ops of `dir` issued before `mark` to the durable
    /// namespace (the dir barrier), then frees every inode the commit
    /// orphaned.
    fn commit_dir(&mut self, dir: &Path, mark: SyncMark) {
        self.unsynced_dirs
            .retain(|made, issued| made.parent() != Some(dir) || !mark.covers(*issued));
        let mut ops = self.pending_meta.remove(dir).unwrap_or_default();
        let later = ops.split_off(ops.partition_point(|queued| mark.covers(queued.issued)));
        if !later.is_empty() {
            self.pending_meta.insert(dir.to_path_buf(), later);
        }
        let mut displaced = Vec::new();
        for QueuedMeta { op, .. } in &ops {
            let victim = match op {
                MetaOp::Create { .. } => None,
                MetaOp::Rename { to, .. } => self.durable_names.get(to).copied(),
                MetaOp::Remove { name } => self.durable_names.get(name).copied(),
            };
            apply_meta(&mut self.durable_names, op);
            displaced.extend(victim);
        }
        for ino in displaced {
            self.release_if_orphan(ino);
        }
    }

    /// A failed sync of `dir`: no later one proves a directory made in it
    /// that none had covered.
    fn forget_dirs_of(&mut self, dir: &Path) {
        let unsynced = std::mem::take(&mut self.unsynced_dirs);
        let split = |made: &PathBuf| made.parent() == Some(dir);
        for (made, issued) in unsynced {
            if split(&made) {
                self.forgotten_dirs.insert(made);
            } else {
                self.unsynced_dirs.insert(made, issued);
            }
        }
    }

    /// A cut takes the forgotten directories, each with all it holds.
    fn cut_forgotten_dirs(&mut self) {
        let unsynced = std::mem::take(&mut self.unsynced_dirs);
        if self.unsynced_dirs_go {
            self.forgotten_dirs.extend(unsynced.into_keys());
        }
        for gone in std::mem::take(&mut self.forgotten_dirs) {
            self.dirs.retain(|dir| !dir.starts_with(&gone));
            self.pending_meta.retain(|dir, _| !dir.starts_with(&gone));
            self.durable_names.retain(|name, _| !name.starts_with(&gone));
        }
    }

    /// Frees `ino` once nothing can reach it (F-L04-04): no name in the
    /// OS or durable namespace, no pending create a cut could still
    /// commit (ADR-0020 D6 resurrection), no open handle. A removed or
    /// clobbered file otherwise keeps its full image for the life of the
    /// sim.
    /// Removes the name `path`: its directory's journal queues the op for
    /// its barrier, and the inode goes once no name or handle holds it.
    fn remove_name(&mut self, path: &Path) -> io::Result<()> {
        self.tick_op()?;
        let Some(ino) = self.os_names.remove(path) else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("no file {}", path.display()),
            ));
        };
        let parent = parent_dir(path);
        self.queue_meta(parent, MetaOp::Remove { name: path.to_path_buf() });
        self.release_if_orphan(ino);
        Ok(())
    }

    fn release_if_orphan(&mut self, ino: u64) {
        let named = self.os_names.values().any(|&i| i == ino)
            || self.durable_names.values().any(|&i| i == ino);
        if named {
            return;
        }
        let creatable = self
            .pending_meta
            .values()
            .flatten()
            .any(|queued| matches!(queued.op, MetaOp::Create { ino: made, .. } if made == ino));
        if creatable || self.open_files.values().any(|open| open.ino == ino) {
            return;
        }
        self.inodes.remove(&ino);
    }

    fn ino_of(&self, path: &Path) -> io::Result<u64> {
        self.os_names.get(path).copied().ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, format!("no file {}", path.display()))
        })
    }
}

/// The simulated disk (shared handle — clones share state, like `MemFs`).
#[derive(Clone, Default)]
pub struct SimDisk {
    state: Rc<RefCell<DiskState>>,
}

impl std::fmt::Debug for SimDisk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = self.state.borrow();
        f.debug_struct("SimDisk")
            .field("files", &state.os_names.keys().collect::<Vec<_>>())
            .field("pending_dirs", &state.pending_meta.len())
            .finish()
    }
}

impl SimDisk {
    #[must_use]
    pub fn new() -> SimDisk {
        SimDisk::default()
    }

    #[must_use]
    pub fn with_config(cfg: SimDiskConfig) -> SimDisk {
        let disk = SimDisk::default();
        disk.state.borrow_mut().cfg = cfg;
        disk
    }

    /// Arms the device service-time model (M2.5-S14). `stall_seed` is
    /// derived from the scenario seed so the device timeline replays
    /// byte-identically (L7).
    #[must_use]
    pub fn with_stall(cfg: SimDiskConfig, stall: StallConfig, stall_seed: u64) -> SimDisk {
        let disk = SimDisk::with_config(cfg);
        disk.state.borrow_mut().stall = Some(StallModel::new(stall, stall_seed));
        disk
    }

    /// Draws one fsync's absolute completion time (virtual ns) from the
    /// service-time model. `None` when no model is armed — the caller
    /// completes inline (the legacy instant-device path).
    #[must_use]
    pub fn schedule_fsync(&self, now_ns: u64) -> Option<u64> {
        self.state.borrow_mut().stall.as_mut().map(|model| model.schedule(now_ns))
    }

    /// The device answers nothing `still` names that is asked of it from now
    /// on before `until_ns`: a stall whose instant the test names, where an
    /// episode's is drawn. What was asked before ends as it was drawn. It
    /// needs an armed model, and a class the model times at 0 passes.
    ///
    /// # Panics
    /// Panics on a disk with no model.
    pub fn stand_still_until(&self, until_ns: u64, still: Still) {
        let mut state = self.state.borrow_mut();
        let model = state.stall.as_mut().expect("an armed device");
        (model.stands_until, model.still) = (until_ns, still);
    }

    /// Draws one write-through barrier's absolute completion time
    /// (ADR-0086 D8). `None` when no model is armed **or** the model's
    /// `through_base_ns` is 0 — inline completion, byte-identical traces.
    #[must_use]
    pub fn schedule_write_through(&self, now_ns: u64, len: u64) -> Option<u64> {
        let mut state = self.state.borrow_mut();
        let model = state.stall.as_mut()?;
        if model.cfg.through_base_ns == 0 && model.cfg.write_bytes_per_s == 0 {
            return None;
        }
        Some(model.schedule_through(now_ns, len))
    }

    /// Draws one tier read's absolute completion time (ADR-0088 D8).
    /// `None` when no model is armed or `read_bytes_per_s` is 0 — inline
    /// completion, byte-identical traces.
    #[must_use]
    pub fn schedule_read(&self, now_ns: u64, len: u64) -> Option<u64> {
        let mut state = self.state.borrow_mut();
        let model = state.stall.as_mut()?;
        if model.cfg.read_bytes_per_s == 0 {
            return None;
        }
        Some(model.schedule_read(now_ns, len))
    }

    /// Draws one plain write's absolute completion time (ADR-0087 D7).
    /// `None` when no model is armed **or** `write_base_ns` is 0 — inline
    /// completion, byte-identical traces.
    #[must_use]
    pub fn schedule_write(&self, now_ns: u64, len: u64) -> Option<u64> {
        let mut state = self.state.borrow_mut();
        let model = state.stall.as_mut()?;
        if model.cfg.write_base_ns == 0 && model.cfg.write_bytes_per_s == 0 {
            return None;
        }
        Some(model.schedule_write(now_ns, len))
    }

    /// Whether the write-vs-fsync reorder window is open on this disk
    /// (F-L04-06): a stall model armed with a non-zero plain-write base
    /// or bandwidth. `SimDisk::new()` answers `false` — the instant,
    /// submission-ordered device — and a driver-tier durable scenario
    /// must not boot on it unless it says so.
    #[must_use]
    pub fn write_reorder_armed(&self) -> bool {
        self.state.borrow().stall.as_ref().is_some_and(|m| m.cfg.opens_write_reorder_window())
    }

    /// Write-throughs that committed an extent of their own: over a hole, a
    /// zero-fill no barrier has ended on, or behind a truncate that waits.
    /// Each is durable and costs the device a journal commit. A rotor writes
    /// through behind its fill's barrier, so it makes none, but for a segment
    /// a boot resumes in after a kill (no cut) ahead of that barrier
    /// (ADR-0253 D4).
    #[must_use]
    pub fn throughs_unmapped(&self) -> u64 {
        self.state.borrow().throughs_unmapped
    }

    /// Driver ops that named a closed file descriptor (the state's
    /// `closed_fd_ops`): zero on a correct node.
    #[must_use]
    pub fn closed_fd_ops(&self) -> u64 {
        self.state.borrow().closed_fd_ops
    }

    /// Under each `shard-N` directory, the distinct `ns-<id>` directories
    /// holding a file an open description names (a tier file, an extent):
    /// the lifetime oracle's count, read from the disk's own tables, never
    /// from a cell. One pass over the names and one over the open
    /// descriptions; a file no name reaches counts under no directory.
    #[must_use]
    pub fn open_ns_dirs(&self) -> BTreeMap<String, usize> {
        let state = self.state.borrow();
        let open: BTreeSet<u64> = state.open_files.values().map(|f| f.ino).collect();
        let mut dirs: BTreeSet<(String, String)> = BTreeSet::new();
        for (path, ino) in &state.os_names {
            if !open.contains(ino) {
                continue;
            }
            let mut shard = None;
            for part in path.components() {
                let part = part.as_os_str().to_string_lossy();
                if part.starts_with("shard-") {
                    shard = Some(part.into_owned());
                } else if part.starts_with("ns-")
                    && let Some(shard) = shard.take()
                {
                    dirs.insert((shard, part.into_owned()));
                    break;
                }
            }
        }
        let mut counts = BTreeMap::new();
        for (shard, _) in dirs {
            *counts.entry(shard).or_insert(0) += 1;
        }
        counts
    }

    /// Inodes resident in the model (F-L04-04): a removed or clobbered
    /// file's inode is freed once no name in either namespace, no pending
    /// create and no open handle reaches it.
    #[must_use]
    pub fn inode_count(&self) -> usize {
        self.state.borrow().inodes.len()
    }

    /// Open directory handles (F-L04-04): dropped handles leave the table.
    #[must_use]
    pub fn open_dir_count(&self) -> usize {
        self.state.borrow().dir_fds.len()
    }

    /// Open file descriptors whose inode carries an OS name `named`
    /// accepts: a scenario's count of one family of handles, read from the
    /// model's own descriptor table (two opens of one file are two).
    #[must_use]
    pub fn open_files_named(&self, named: fn(&Path) -> bool) -> usize {
        self.count_open(named, |_| true)
    }

    /// Those of [`open_files_named`](Self::open_files_named) that created their
    /// file: the family's writers. The rest opened a name that stood.
    #[must_use]
    pub fn open_creators_named(&self, named: fn(&Path) -> bool) -> usize {
        self.count_open(named, |open| open.created)
    }

    fn count_open(&self, named: fn(&Path) -> bool, counts: impl Fn(&OpenFile) -> bool) -> usize {
        let state = self.state.borrow();
        let inos: BTreeSet<u64> =
            state.os_names.iter().filter(|(name, _)| named(name)).map(|(_, &ino)| ino).collect();
        state.open_files.values().filter(|open| inos.contains(&open.ino) && counts(open)).count()
    }

    /// The OS-view names `named` accepts, in name order.
    #[must_use]
    pub fn names_where(&self, named: fn(&Path) -> bool) -> Vec<PathBuf> {
        self.state.borrow().os_names.keys().filter(|name| named(name)).cloned().collect()
    }

    /// The bytes the OS view's files whose names `named` accepts hold: what
    /// `stat` would say of one family of files.
    #[must_use]
    pub fn bytes_where(&self, named: fn(&Path) -> bool) -> u64 {
        let state = self.state.borrow();
        let files = state.os_names.iter().filter(|(name, _)| named(name));
        files.map(|(_, ino)| state.inodes[ino].os.len() as u64).sum()
    }

    /// Whether `name` is in the durable image: its directory's barrier covered
    /// its creation, whatever the OS view holds.
    #[must_use]
    pub fn name_durable(&self, name: &Path) -> bool {
        self.state.borrow().durable_names.contains_key(name)
    }

    /// Holds every standalone fdatasync on a file whose OS name `named`
    /// accepts until the hold is lifted with `None`: a device that keeps one
    /// class of barrier in its queue, the driver submitting the op only once
    /// the hold lifts. It was sent when the loop submitted it, so it covers no
    /// write made while it was held. A write's linked sync and a write-through
    /// write pass, and so does a directory's sync, whose hold is its own
    /// ([`Self::hold_directory_syncs`]).
    /// Arming replaces any hold armed before; with none armed every trace is
    /// unchanged.
    pub fn hold_syncs(&self, named: Option<fn(&Path) -> bool>) {
        self.arm_hold(named, HoldScope::Standalone);
    }

    /// Holds every barrier on a file whose OS name `named` accepts until the
    /// hold is lifted with `None`: a standalone fdatasync, a write with its
    /// linked fdatasync and a write-through write are each kept whole, the
    /// driver submitting the op only once the hold lifts, so nothing of it
    /// is observed or drawn while it is held. A write with no barrier
    /// passes. Arming replaces any hold armed before.
    pub fn hold_barriers(&self, named: Option<fn(&Path) -> bool>) {
        // Premise plant: the hold keeps standalone syncs alone, the hold the
        // driver test's oracle reads as too narrow.
        let scope = if cfg!(inf_canary_barrier_hold_standalone_only) {
            HoldScope::Standalone
        } else {
            HoldScope::EveryBarrier
        };
        self.arm_hold(named, scope);
    }

    fn arm_hold(&self, named: Option<fn(&Path) -> bool>, scope: HoldScope) {
        self.state.borrow_mut().hold = named.map(|named| SyncHold { named, scope });
    }

    /// Holds every tier read on a file whose OS name `named` accepts until
    /// the hold is lifted with `None`: a device that keeps one class of read
    /// in its queue, the driver submitting the op, against the descriptor
    /// it names, only once the hold lifts. A read whose descriptor closes
    /// while it is held names no file, so the driver submits it at once and
    /// the closed descriptor answers `EBADF`. With no hold armed every trace
    /// is unchanged.
    pub fn hold_reads(&self, named: Option<fn(&Path) -> bool>) {
        self.state.borrow_mut().hold_reads = named;
    }

    /// Whether a tier read on the driver file fd `fd` is held now: a hold is
    /// armed and its predicate accepts a name of the fd's open inode.
    #[must_use]
    pub fn read_held(&self, fd: i32) -> bool {
        let Some(named) = self.state.borrow().hold_reads else { return false };
        self.fd_named(fd, named)
    }

    /// Whether a barrier of `kind` on the driver file fd `fd` is held now: a
    /// hold is armed, its scope admits the kind and its predicate accepts a
    /// name of the fd's inode. With no hold armed it reads nothing more.
    #[must_use]
    pub fn barrier_held(&self, fd: i32, kind: BarrierKind) -> bool {
        let Some(hold) = self.state.borrow().hold else { return false };
        hold.scope.admits(kind) && self.fd_named(fd, hold.named)
    }

    /// Whether the driver file fd `fd` is open on an inode that has an OS
    /// name `named` accepts: an op's file family, read from the model's own
    /// descriptor table. A directory fd, or a closed one, names no file.
    #[must_use]
    pub fn fd_named(&self, fd: i32, named: fn(&Path) -> bool) -> bool {
        let state = self.state.borrow();
        file_fd_names_in(&state, fd).any(|name| named(name))
    }

    /// The OS names of the inode the driver file fd `fd` is open on, in
    /// name order: the file an op names, read from the model's own
    /// descriptor table by the lookup [`SimDisk::fd_named`] makes. Empty for
    /// a directory fd, a closed one, or one the model never issued. One
    /// pass over the OS names.
    #[must_use]
    pub fn file_fd_names(&self, fd: i32) -> Vec<PathBuf> {
        let state = self.state.borrow();
        file_fd_names_in(&state, fd).cloned().collect()
    }

    /// Model a filesystem without `O_DIRECT`: every `create_meta_direct`
    /// answers `Unsupported` from now on (ADR-0088 D3 as amended).
    pub fn refuse_direct_meta(&self) {
        self.state.borrow_mut().refuse_direct_meta = true;
    }

    /// Model a ckpt-dir filesystem that takes the `O_DIRECT` open but
    /// refuses direct writes (ADR-0088 D3 as amended): every
    /// `create_meta_direct` file from now on takes `n` direct writes and
    /// refuses every later one with `InvalidInput`. `0` fails the boot
    /// probe's own block; `1` lets the one-block probe pass and refuses
    /// the checkpoint file's second block — the in-band downgrade.
    pub fn refuse_direct_writes_after(&self, n: u64) {
        self.state.borrow_mut().direct_meta_writes_allowed = Some(n);
    }

    /// Arms the dead switch: `n` more mutating ops succeed, then every
    /// operation fails with a named error until [`Self::power_cut`].
    pub fn cut_after_ops(&self, n: u64) {
        let mut state = self.state.borrow_mut();
        state.ops_until_cut = Some(n);
        state.calls.dead(n == 0);
    }

    /// Arms `count` `EIO` answers on the next reads or writes of the file
    /// at `path` (F-L04-02): blocking and driver tiers alike, every other
    /// file and op class untouched, no byte moved by a failing op — the
    /// single-op device failure the dead switch cannot express. Counts
    /// accumulate across calls.
    ///
    /// # Errors
    /// `NotFound` when no file has that name in the OS view.
    pub fn inject(&self, path: &Path, fault: DeviceFault, count: u64) -> io::Result<()> {
        let mut state = self.state.borrow_mut();
        let ino = state.ino_of(path)?;
        let inode = state.inodes.get_mut(&ino).expect("ino_of resolved the inode");
        match fault {
            DeviceFault::ReadEio => inode.read_faults_left += count,
            DeviceFault::WriteEio => inode.write_faults_left += count,
            DeviceFault::SyncEio => inode.sync_faults_left += count,
            DeviceFault::SyncEioClean => inode.sync_clean_faults_left += count,
        }
        Ok(())
    }

    /// Listings opened on a present directory so far (ADR-0202 D5).
    #[must_use]
    pub fn listings_opened(&self) -> u64 {
        self.state.borrow().listings_opened
    }

    /// `next_batch` calls served so far, every listing's.
    #[must_use]
    pub fn listing_batches(&self) -> u64 {
        self.state.borrow().listing_batches
    }

    /// Removed names the repeat mode returned again so far: a run that
    /// draws the mode and reads 0 here never ran a consumer's `Gone` arm
    /// (`VACUOUS`).
    #[must_use]
    pub fn listing_repeats_served(&self) -> u64 {
        self.state.borrow().listing_repeats_served
    }

    /// The bytes the tier files and extents of every `cold/` directory may
    /// hold together, `None` for a disk with room. A write past them answers
    /// `StorageFull` and counts among [`faults_fired`](Self::faults_fired).
    pub fn set_cold_capacity(&self, bytes: Option<u64>) {
        self.state.borrow_mut().cold_capacity = bytes;
    }

    /// Injected faults consumed so far (an armed fault that never fired
    /// is a vacuous run, not a green one — batch 34's rule).
    #[must_use]
    pub fn faults_fired(&self) -> u64 {
        self.state.borrow().faults_fired
    }

    /// Disarms every per-file fault; returns how many were never consumed
    /// (a scenario's arm must not leak into the phases after its oracle).
    pub fn clear_faults(&self) -> u64 {
        let mut state = self.state.borrow_mut();
        let mut left = 0;
        for inode in state.inodes.values_mut() {
            for armed in [
                &mut inode.read_faults_left,
                &mut inode.write_faults_left,
                &mut inode.sync_faults_left,
                &mut inode.sync_clean_faults_left,
            ] {
                left += std::mem::take(armed);
            }
        }
        left
    }

    /// Cumulative blocking `sync_dir` calls (M2.5-S01 boot-storm oracle):
    /// a recovery ready-path window must show a zero delta.
    #[must_use]
    pub fn sync_dir_calls(&self) -> u64 {
        self.state.borrow().sync_dir_calls
    }

    /// Sets the mark every call logged from now on carries: the phase the
    /// harness runs and the injected time it gave it.
    pub fn mark(&self, phase: DiskPhase, at: inf_foundation::time::Nanos) {
        self.state.borrow_mut().calls.mark(DiskMark { phase, at });
    }

    /// A cursor past the last call logged: its reader takes each later
    /// entry once, and the log keeps them until it does.
    #[must_use]
    pub fn call_cursor(&self) -> CallCursor {
        CallCursor::open(&self.state, false)
    }

    /// A cursor at the oldest entry the log holds: every call since the
    /// disk was made, while no release has run.
    #[must_use]
    pub fn call_cursor_oldest(&self) -> CallCursor {
        CallCursor::open(&self.state, true)
    }

    /// Drops the logged calls every open cursor has passed, all of them
    /// when none is open. The harness calls it once a step, so the log
    /// holds unread entries only.
    pub fn release_calls(&self) {
        self.state.borrow_mut().calls.release();
    }

    /// The entries the log holds now: logged and not released.
    #[must_use]
    pub fn calls_held(&self) -> usize {
        self.state.borrow().calls.held()
    }

    /// Calls the log could not hold: a log a reader finds incomplete.
    #[must_use]
    pub fn calls_unlogged(&self) -> u64 {
        self.state.borrow().calls.unlogged()
    }

    /// The power cut (ADR-0020 D6): per directory, a seeded prefix of
    /// its pending metadata ops survives; per surviving inode, pending
    /// writes lose/tear/reorder at sector granularity. Clears the dead
    /// switch — the disk then serves the surviving image (the reboot).
    pub fn power_cut(&self, seed: u64) {
        let mut state = self.state.borrow_mut();
        let mut rng = SplitMix64::new(seed);

        // 1. Metadata: seeded per-directory prefix (journal truncation).
        state.cut_forgotten_dirs();
        let pending = std::mem::take(&mut state.pending_meta);
        for (_dir, ops) in pending {
            let keep = rng.next_below(ops.len() as u64 + 1) as usize;
            for QueuedMeta { op, .. } in &ops[..keep] {
                apply_meta(&mut state.durable_names, op);
            }
        }

        // 2. Data: only inodes reachable from the surviving namespace;
        //    everything else vanishes with its create.
        let reachable: BTreeSet<u64> = state.durable_names.values().copied().collect();
        let inodes = std::mem::take(&mut state.inodes);
        state.inodes = inodes
            .into_iter()
            .filter(|(ino, _)| reachable.contains(ino))
            .map(|(ino, mut inode)| {
                inode.cut(&mut rng);
                (ino, inode)
            })
            .collect();

        // 3. The OS view IS the durable image now.
        state.os_names = state.durable_names.clone();
        state.dir_fds.clear();
        // A handle's descriptor leaves with the handle, which outlives the
        // cut; the driver's are the dead process's, and nobody drops them.
        state.open_files.retain(|_, open| open.owner == FdOwner::Handle);
        state.ops_until_cut = None;
        state.calls.dead(false);

        // 4. The rebooted device starts idle, but the seeded episode
        //    stream continues — the stall RNG never resets across a cut
        //    (documented determinism: one seed, one device timeline).
        if let Some(stall) = &mut state.stall {
            (stall.device_free_at, stall.stands_until) = (0, 0);
        }
    }

    /// A cut takes each directory made from now on that no sync of its parent
    /// covered, with all it holds: `fsync(2)` proves no entry of a parent. A
    /// switch, for by default a directory is durable at its creation, and a
    /// fixture that makes its own syncs no parent.
    pub fn cut_unsynced_dirs(&self) {
        let mut state = self.state.borrow_mut();
        state.unsynced_dirs.clear();
        state.unsynced_dirs_go = true;
    }

    /// From now on `open_dir` of each directory `refused` names answers its
    /// number; `None` ends it.
    pub fn refuse_dir_opens(&self, refused: Option<RefusedDirs>) {
        self.state.borrow_mut().dir_opens_refused = refused;
    }

    /// What a power cut at `seed` would leave now, as a disk of its own:
    /// this one runs on, so a rig cuts one run at each of its steps under
    /// many draws. The copy holds no open file and an empty call log.
    #[must_use]
    pub fn cut_copy(&self, seed: u64) -> SimDisk {
        let mut state = self.state.borrow().clone();
        state.open_files.clear();
        state.calls = CallLog::default();
        let copy = SimDisk { state: Rc::new(RefCell::new(state)) };
        copy.power_cut(seed);
        copy
    }

    /// Canonical surviving image: `(path, bytes)` in path order — the
    /// determinism-assert currency (byte-identical across same-seed runs).
    #[must_use]
    pub fn image(&self) -> Vec<(PathBuf, Vec<u8>)> {
        let state = self.state.borrow();
        state
            .os_names
            .iter()
            .map(|(path, ino)| {
                note_copied(state.inodes[ino].os.len());
                (path.clone(), state.inodes[ino].os.clone())
            })
            .collect()
    }

    /// Chained `hash64` over [`Self::image`].
    #[must_use]
    pub fn image_digest(&self) -> u64 {
        // Hashed in place over the resident image — no second copy of the
        // disk (L04 perf row); the same chain `image()` would feed.
        let state = self.state.borrow();
        let mut acc = 0xD15C_0BAD_5EED_0001;
        for (path, ino) in &state.os_names {
            acc = hash64(path.as_os_str().as_encoded_bytes(), acc);
            acc = hash64(&state.inodes[ino].os, acc);
        }
        acc
    }

    /// Runs `read` as the harness's own look at `layer` of the disk, for a
    /// trace that reads back what a logged call wrote: a disk the dead
    /// switch stopped serves it, and no armed read fault is spent on it, so
    /// the run it observes is the run it would have been. `read` changes no
    /// file.
    pub fn read_back<T>(&self, layer: Layer, read: impl FnOnce(&SimDisk) -> T) -> T {
        let ops_until_cut = {
            let mut state = self.state.borrow_mut();
            state.reading_back = Some(layer);
            state.ops_until_cut.take()
        };
        let out = read(self);
        let mut state = self.state.borrow_mut();
        state.reading_back = None;
        state.ops_until_cut = ops_until_cut;
        out
    }

    /// OS-view contents of a file (test assertions).
    #[must_use]
    pub fn contents(&self, path: &Path) -> Option<Vec<u8>> {
        let state = self.state.borrow();
        let ino = state.os_names.get(path)?;
        Some(state.inodes[ino].os.clone())
    }

    /// Driver tier (ADR-0020 D7): execute a `LogWrite` payload against a
    /// fake file fd. Page-cache semantics — NOT durable. The position is a
    /// `LogWrite`'s `FileOffset` (ADR-0167 D2).
    ///
    /// # Errors
    /// `EBADF`-class errors for unknown fds; the dead-switch error when
    /// the disk is dead.
    pub fn driver_write_at(&self, fd: i32, offset: FileOffset, data: &[u8]) -> io::Result<()> {
        let mut state = self.state.borrow_mut();
        state.tick_op()?;
        let (open, _) = state.open_file_mut(fd)?;
        state.write_open(open, offset.bytes(), data, false)
    }

    /// Driver tier (M4.5-S34, ADR-0086 D8): execute a write-through
    /// `LogWrite` against a fake file fd — durable at completion, earlier
    /// overlapping pending writes superseded.
    ///
    /// # Errors
    /// As [`Self::driver_write_at`].
    pub fn driver_write_through(&self, fd: i32, offset: FileOffset, data: &[u8]) -> io::Result<()> {
        let mut state = self.state.borrow_mut();
        state.tick_op()?;
        let (open, _) = state.open_file_mut(fd)?;
        state.write_open(open, offset.bytes(), data, true)
    }

    /// Driver tier (M4-S04): execute a `TierRead` against a fake file fd
    /// — reads the OS (page-cache) view, exactly what a live kernel
    /// serves. Returns the bytes copied; a read past EOF returns the
    /// available prefix (pread(2) semantics — the driver's op contract
    /// turns an incomplete fill into `EIO`).
    ///
    /// # Errors
    /// As [`Self::driver_write_at`].
    pub fn driver_read_at(&self, fd: i32, offset: FileOffset, buf: &mut [u8]) -> io::Result<usize> {
        let mut state = self.state.borrow_mut();
        state.tick_op()?;
        let (open, inode) = state.open_file_mut(fd)?;
        assert_direct_aligned(open.direct, offset.bytes(), buf.len());
        if inode.take_read_fault() {
            state.faults_fired += 1;
            return Err(eio());
        }
        let offset = usize::try_from(offset.bytes()).expect("offset fits usize");
        if offset >= inode.os.len() {
            return Ok(0);
        }
        let n = buf.len().min(inode.os.len() - offset);
        buf[..n].copy_from_slice(&inode.os[offset..offset + n]);
        Ok(n)
    }

    /// The mark of a barrier the driver sends now: what it covers when it
    /// ends ([`Self::driver_fdatasync_sent`]).
    #[must_use]
    pub fn sync_mark(&self) -> SyncMark {
        self.state.borrow().mark()
    }

    /// Driver tier: an `Fdatasync` against a fake fd, sent and ended now.
    ///
    /// # Errors
    /// As [`Self::driver_write_at`].
    pub fn driver_fdatasync(&self, fd: i32) -> io::Result<()> {
        self.driver_fdatasync_sent(fd, self.sync_mark())
    }

    /// Driver tier: the end of an `Fdatasync` sent at `mark`. What was
    /// issued on the file since then stays volatile. At a directory's number
    /// it answers `Ok` and makes no name durable: `fsync(2)` promises an entry
    /// for a full sync of its directory alone
    /// ([`Self::driver_sync_directory_sent`]), and the disk is harsher than
    /// the kernels, which keep it either way (ADR-0261 D1).
    ///
    /// # Errors
    /// As [`Self::driver_write_at`].
    pub fn driver_fdatasync_sent(&self, fd: i32, mark: SyncMark) -> io::Result<()> {
        let mut state = self.state.borrow_mut();
        state.tick_op()?;
        if state.dir_fds.contains_key(&i64::from(fd)) {
            return Ok(());
        }
        if i64::from(fd) >= DIR_FD_BASE {
            // A dropped directory handle: closed, as the kernel sees it.
            return Err(io::Error::from_raw_os_error(libc::EBADF));
        }
        let (open, _) = state.open_file_mut(fd)?;
        state.sync_open(open, mark)
    }

    fn create_inode(&self, path: &Path, os: Vec<u8>, durable: Vec<u8>) -> io::Result<SimFile> {
        self.create_inode_full(path, os, durable, 0, false, false)
    }

    fn create_inode_targeted(
        &self,
        path: &Path,
        os: Vec<u8>,
        durable: Vec<u8>,
        prealloc_target: u64,
    ) -> io::Result<SimFile> {
        self.create_inode_full(path, os, durable, prealloc_target, true, false)
    }

    fn create_inode_full(
        &self,
        path: &Path,
        os: Vec<u8>,
        durable: Vec<u8>,
        prealloc_target: u64,
        direct: bool,
        meta: bool,
    ) -> io::Result<SimFile> {
        let mut state = self.state.borrow_mut();
        state.tick_op()?;
        let sector = u64::from(state.cfg.sector_bytes.max(1));
        let parent = parent_dir(path);
        if !state.dirs.contains(&parent) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("no dir {}", parent.display()),
            ));
        }
        if state.os_names.contains_key(path) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} exists", path.display()),
            ));
        }
        // A length the create did not sync waits for the file's first barrier.
        let mut pending = Pending::default();
        if os.len() > durable.len() {
            pending.extend(state.issue(), os.len() as u64);
        }
        state.next_ino += 1;
        let ino = state.next_ino;
        let direct_writes_left =
            if direct && meta { state.direct_meta_writes_allowed } else { None };
        state.inodes.insert(
            ino,
            Inode {
                durable,
                os,
                pending,
                prealloc_target,
                sector,
                // Born sparse: a prealloc'd length is `set_len` on the std
                // tier — holes until written (F-L04-01).
                written: SectorMap::default(),
                committed: SectorMap::default(),
                read_faults_left: 0,
                write_faults_left: 0,
                sync_faults_left: 0,
                sync_clean_faults_left: 0,
                direct_writes_left,
            },
        );
        state.os_names.insert(path.to_path_buf(), ino);
        state.queue_meta(parent, MetaOp::Create { name: path.to_path_buf(), ino });
        let logged = DiskFile::of(path);
        let fd =
            state.open_fd(OpenFile { ino, direct, logged, created: true, owner: FdOwner::Handle });
        Ok(SimFile { state: Rc::clone(&self.state), target: Target::File { ino, fd, direct } })
    }

    /// Opens an existing file in `direct` mode — its own file
    /// description (F-L04-07).
    fn open_handle(&self, path: &Path, direct: bool) -> io::Result<SimFile> {
        let mut state = self.state.borrow_mut();
        state.dead_check()?;
        let ino = state.ino_of(path)?;
        let logged = DiskFile::of(path);
        let fd =
            state.open_fd(OpenFile { ino, direct, logged, created: false, owner: FdOwner::Handle });
        Ok(SimFile { state: Rc::clone(&self.state), target: Target::File { ino, fd, direct } })
    }

    /// A create the call log records when it makes a checkpoint's staging
    /// file: its result and whether the name exists after it. Every other
    /// create runs unlogged. `ckpt_create_fail` fires here, before the
    /// create, so a refused create leaves no file, and the log records the
    /// refusal as it records every other result.
    fn create_logged(
        &self,
        path: &Path,
        create: impl FnOnce() -> io::Result<SimFile>,
    ) -> io::Result<SimFile> {
        if !calls::is_checkpoint_staging(path) {
            return create();
        }
        let (created, result) = if inf_foundation::fault::fire(crate::fault::CKPT_CREATE_FAIL) {
            let point = crate::fault::CKPT_CREATE_FAIL;
            (Err(crate::fault::injected(point)), CallResult::Injected(point))
        } else {
            let created = create();
            let result = CallResult::of(&created);
            (created, result)
        };
        let mut state = self.state.borrow_mut();
        let call = DiskCall::CheckpointCreate { left_file: state.os_names.contains_key(path) };
        state.calls.record(call, path, result);
        drop(state);
        created
    }

    /// A create the call log records when it makes a tail segment's file
    /// (a `seg-NNNNNN.ilog` name): its result and whether the name exists
    /// after it. A create on any other name runs unlogged.
    fn segment_create_logged(
        &self,
        path: &Path,
        create: impl FnOnce() -> io::Result<SimFile>,
    ) -> io::Result<SimFile> {
        let created = create();
        if DiskFile::of(path) == Some(DiskFile::Segment) {
            let mut state = self.state.borrow_mut();
            let call = DiskCall::SegmentCreate { left_file: state.os_names.contains_key(path) };
            state.calls.record(call, path, CallResult::of(&created));
        }
        created
    }

    /// The rename itself: the OS names move at once, the directory's
    /// journal queues the op for its barrier.
    fn rename_names(&self, from: &Path, to: &Path) -> io::Result<()> {
        let mut state = self.state.borrow_mut();
        state.tick_op()?;
        let parent = parent_dir(to);
        if parent_dir(from) != parent {
            // Same-directory only: every caller's swap protocol is, and a
            // cross-directory rename would need two-journal ordering the
            // model deliberately does not define.
            return Err(io::Error::other(format!(
                "sim disk models same-directory renames only ({} -> {})",
                from.display(),
                to.display()
            )));
        }
        if !state.dirs.contains(&parent) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("no dir {}", parent.display()),
            ));
        }
        let ino = state.os_names.remove(from).ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, format!("no file {}", from.display()))
        })?;
        // Replaces an existing destination atomically, like POSIX rename.
        let clobbered = state.os_names.insert(to.to_path_buf(), ino);
        state.queue_meta(parent, MetaOp::Rename { from: from.to_path_buf(), to: to.to_path_buf() });
        if let Some(old) = clobbered {
            state.release_if_orphan(old);
        }
        Ok(())
    }
}

/// A direct open takes only aligned blocks — the `O_DIRECT` contract
/// the kernel enforces with `EINVAL`, enforced here as an invariant so a
/// misaligned block is a sim failure, never a device-only one.
fn assert_direct_aligned(direct: bool, offset: u64, len: usize) {
    if direct {
        let align = crate::ckpt::ICK_BLOCK_ALIGN as u64;
        assert_eq!(offset % align, 0, "direct offset {offset} is not {align}-aligned");
        assert_eq!(len as u64 % align, 0, "direct length {len} is not {align}-aligned");
    }
}

fn parent_dir(path: &Path) -> PathBuf {
    path.parent().unwrap_or_else(|| Path::new("")).to_path_buf()
}

fn file_fd_index(fd: i32) -> io::Result<u64> {
    let fd = i64::from(fd);
    if (FILE_FD_BASE..DIR_FD_BASE).contains(&fd) {
        Ok((fd - FILE_FD_BASE) as u64)
    } else {
        Err(io::Error::new(io::ErrorKind::InvalidInput, format!("not a sim file fd: {fd}")))
    }
}

/// A descriptor of the disk's table as a driver op carries it.
fn fd_number(fd: i64) -> std::os::fd::RawFd {
    i32::try_from(fd).expect("sim fd fits i32")
}

/// [`SimDisk::file_fd_names`] over a borrowed state, by reference; no name
/// is read when no file is open on `fd`.
fn file_fd_names_in(state: &DiskState, fd: i32) -> impl Iterator<Item = &PathBuf> {
    let open = file_fd_index(fd).ok().and_then(|index| state.open_files.get(&index));
    let ino = open.map(|open| open.ino);
    ino.into_iter().flat_map(move |ino| {
        state.os_names.iter().filter(move |&(_, &name_ino)| name_ino == ino).map(|(name, _)| name)
    })
}

/// One open handle — one open file description with its own fd and
/// mode (F-L04-07): follows its inode across renames (POSIX fd
/// semantics); dir handles map `sync_data` to the directory barrier.
#[derive(Debug)]
pub struct SimFile {
    state: Rc<RefCell<DiskState>>,
    target: Target,
}

#[derive(Debug)]
enum Target {
    File { ino: u64, fd: u64, direct: bool },
    Dir(PathBuf, i64),
}

impl Drop for SimFile {
    fn drop(&mut self) {
        let mut state = self.state.borrow_mut();
        match &self.target {
            // Closes the fd; the inode stays while a name or another
            // handle reaches it (a power cut may already have discarded
            // it — the dead process's handles drop after the cut).
            Target::File { ino, fd, .. } => {
                state.open_files.remove(fd);
                state.release_if_orphan(*ino);
            }
            Target::Dir(_, fd) => {
                state.dir_fds.remove(fd);
            }
        }
    }
}

impl SimFile {
    /// This handle's final close (a retired tier file's, ADR-0156 D3): its
    /// fd leaves the disk's open table as the handle's drop does, then
    /// `tier_close_fail` fires and reports `EIO`, Linux's order (the number
    /// is gone before the error is reported), and the disk logs the close
    /// under the harness's mark with the first name reaching its inode.
    ///
    /// # Errors
    /// `EIO` when `tier_close_fail` fires; the handle is closed either way.
    pub fn close_reporting(self) -> io::Result<()> {
        let state = Rc::clone(&self.state);
        let path = match &self.target {
            Target::File { ino, .. } => {
                let disk = state.borrow();
                let named = disk.os_names.iter().find(|&(_, &named)| named == *ino);
                named.map(|(name, _)| name.clone()).unwrap_or_default()
            }
            Target::Dir(dir, _) => dir.clone(),
        };
        drop(self);
        let (result, logged) = if inf_foundation::fault::fire(crate::fault::TIER_CLOSE_FAIL) {
            let point = crate::fault::TIER_CLOSE_FAIL;
            (Err(eio()), CallResult::Injected(point))
        } else {
            (Ok(()), CallResult::Ok)
        };
        state.borrow_mut().calls.record(DiskCall::FinalClose, &path, logged);
        result
    }
}

impl SegmentFile for SimFile {
    fn write_at(&mut self, offset: u64, data: &[u8]) -> io::Result<()> {
        let mut state = self.state.borrow_mut();
        state.tick_op()?;
        match &self.target {
            Target::File { ino, fd, direct } => {
                let open = state.handle_open(*fd, *ino, *direct);
                state.write_open(open, offset, data, false)
            }
            Target::Dir(dir, _) => {
                Err(io::Error::other(format!("write on dir handle {}", dir.display())))
            }
        }
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let mut state = self.state.borrow_mut();
        state.dead_check()?;
        match &self.target {
            Target::File { ino, .. } => {
                let layer = state.reading_back;
                let inode = state.inodes.get_mut(ino).expect("open handle pins its inode");
                if layer.is_none() && inode.take_read_fault() {
                    state.faults_fired += 1;
                    return Err(eio());
                }
                let bytes = state.inodes[ino].layer(layer);
                let offset = usize::try_from(offset).expect("offset fits usize");
                if offset >= bytes.len() {
                    return Ok(0);
                }
                let n = buf.len().min(bytes.len() - offset);
                buf[..n].copy_from_slice(&bytes[offset..offset + n]);
                Ok(n)
            }
            Target::Dir(..) => Ok(0),
        }
    }

    fn file_size(&self) -> io::Result<u64> {
        let state = self.state.borrow();
        state.dead_check()?;
        match &self.target {
            Target::File { ino, .. } => {
                Ok(state.inodes[ino].layer(state.reading_back).len() as u64)
            }
            Target::Dir(..) => Ok(0),
        }
    }

    fn truncate(&mut self, len: u64) -> io::Result<()> {
        let mut state = self.state.borrow_mut();
        state.tick_op()?;
        match &self.target {
            Target::File { ino, .. } => {
                let issued = state.issue();
                let inode = state.inodes.get_mut(ino).expect("open handle pins its inode");
                inode.truncate(issued, len);
                Ok(())
            }
            Target::Dir(dir, _) => {
                Err(io::Error::other(format!("truncate on dir handle {}", dir.display())))
            }
        }
    }

    fn sync_data(&mut self) -> io::Result<()> {
        let mut state = self.state.borrow_mut();
        state.tick_op()?;
        match &self.target {
            Target::File { ino, fd, direct } => {
                let open = state.handle_open(*fd, *ino, *direct);
                let mark = state.mark();
                state.sync_open(open, mark)
            }
            Target::Dir(dir, _) => {
                Err(io::Error::other(format!("a file's sync on dir handle {}", dir.display())))
            }
        }
    }

    fn raw_fd(&self) -> Option<std::os::fd::RawFd> {
        let fd = match &self.target {
            Target::File { fd, .. } => FILE_FD_BASE + *fd as i64,
            Target::Dir(_, fd) => *fd,
        };
        Some(fd_number(fd))
    }

    fn fully_allocated(&self) -> io::Result<bool> {
        let state = self.state.borrow();
        state.dead_check()?;
        match &self.target {
            Target::File { ino, .. } => {
                // `st_blocks × 512 ≥ st_size` at the target (F-L04-01):
                // every sector of the length written, in the OS view.
                let inode = &state.inodes[ino];
                let len = inode.os.len() as u64;
                let (_, sectors) = inode.sectors(0, len);
                Ok(len >= inode.prealloc_target && inode.written.covers(sectors))
            }
            Target::Dir(..) => Ok(true),
        }
    }
}

/// The simulated disk's open listing (ADR-0202 D5): the disk's own handle
/// (it borrows the state only inside a call), the directory's path and the
/// greatest name returned, so each batch takes the OS view's names after it
/// in ascending byte order. Both calls answer the dead switch as every read
/// does.
#[derive(Debug)]
pub struct SimDirStream {
    state: Rc<RefCell<DiskState>>,
    dir: PathBuf,
    key: ResumeKey,
    /// Under the repeat mode, the new names of the last batch, by path:
    /// the ones removed since are returned once more at the next batch.
    last: Vec<PathBuf>,
}

impl DirStream for SimDirStream {
    fn next_batch(&mut self, batch: &mut NameBatch) -> io::Result<BatchEnd> {
        batch.clear();
        let filled = self.fill(batch);
        if filled.is_err() {
            batch.clear();
        }
        filled
    }
}

impl SimDirStream {
    fn fill(&mut self, batch: &mut NameBatch) -> io::Result<BatchEnd> {
        let mut state = self.state.borrow_mut();
        state.dead_check()?;
        if inf_foundation::fault::fire(crate::fault::DIR_LISTING_NEXT_FAIL) {
            return Err(crate::fault::injected(crate::fault::DIR_LISTING_NEXT_FAIL));
        }
        state.listing_batches += 1;
        let repeat = state.cfg.listing_repeats_removed;
        let mut repeats = 0u64;
        if repeat {
            // Bound: the last batch's names, each taken again at most once;
            // a subset of a batch fits an empty one.
            for path in self.last.drain(..) {
                if state.os_names.contains_key(&path)
                    || !path.file_name().is_some_and(|name| batch.push(name.as_bytes()))
                {
                    continue;
                }
                repeats += 1;
            }
        }
        state.listing_repeats_served += repeats;
        // The planted canary lets a repeat take a fresh name's place: a call
        // that served one moves its key past the next name, never returned.
        if cfg!(inf_canary_listing_repeat_skips) && repeats > 0 {
            skip_next_name(&state.os_names, &self.dir, &mut self.key);
        }
        let repeated = batch.len();
        let end = super::fill_after(&state.os_names, &self.dir, &mut self.key, batch)?;
        // After `End` every call answers an empty `End`: the stream repeats
        // nothing past it.
        if repeat && end == BatchEnd::More {
            let names = (repeated..batch.len()).filter_map(|i| batch.name(i));
            self.last.extend(names.map(|name| self.dir.join(name)));
        }
        Ok(end)
    }
}

/// The planted canary's skip: moves `key` past the next name of `dir`
/// after it, as if that name had been returned.
fn skip_next_name<V>(names: &BTreeMap<PathBuf, V>, dir: &Path, key: &mut ResumeKey) {
    use std::ops::Bound;
    let next = {
        let from = match &*key {
            ResumeKey::First => dir,
            ResumeKey::After(path) => path.as_path(),
            ResumeKey::Ended => return,
        };
        names
            .range::<Path, _>((Bound::Excluded(from), Bound::Unbounded))
            .map(|(path, _)| path)
            .take_while(|path| path.starts_with(dir))
            .find(|path| path.parent() == Some(dir))
            .cloned()
    };
    if let Some(path) = next {
        *key = ResumeKey::After(path);
    }
}

impl SegmentFs for SimDisk {
    type File = SimFile;
    type DirStream = SimDirStream;

    fn open_listing(&self, dir: &Path) -> io::Result<OpenedDir<SimDirStream>> {
        let mut state = self.state.borrow_mut();
        state.dead_check()?;
        if inf_foundation::fault::fire(crate::fault::DIR_LISTING_OPEN_FAIL) {
            return Err(crate::fault::injected(crate::fault::DIR_LISTING_OPEN_FAIL));
        }
        if !state.dirs.contains(dir) {
            // `Absent` is the directory's own ENOENT; a file at the path is
            // ENOTDIR, an `Err`, as the std tier answers.
            if state.os_names.contains_key(dir) {
                return Err(io::Error::from_raw_os_error(libc::ENOTDIR));
            }
            return Ok(OpenedDir::Absent);
        }
        state.listings_opened += 1;
        Ok(OpenedDir::Open(SimDirStream {
            state: Rc::clone(&self.state),
            dir: dir.to_path_buf(),
            key: ResumeKey::First,
            last: Vec::new(),
        }))
    }

    fn create_dir_all(&self, dir: &Path) -> io::Result<()> {
        let mut state = self.state.borrow_mut();
        state.tick_op()?;
        let mut current = PathBuf::new();
        for part in dir.components() {
            current.push(part);
            if state.dirs.insert(current.clone()) {
                let issued = state.issue();
                state.unsynced_dirs.insert(current.clone(), issued);
            }
        }
        Ok(())
    }

    fn sync_dir(&self, dir: &Path) -> io::Result<()> {
        let mut state = self.state.borrow_mut();
        state.tick_op()?;
        if !state.dirs.contains(dir) {
            let missing = io::ErrorKind::NotFound;
            state.calls.record(DiskCall::DirectorySync, dir, CallResult::Failed(missing));
            return Err(io::Error::new(missing, format!("no dir {}", dir.display())));
        }
        // Counted once served: a barrier the dead switch refused never
        // blocked the ready path (M2.5-S01 oracle; L04 style row).
        state.sync_dir_calls += 1;
        let mark = state.mark();
        state.sync_directory(dir, mark);
        Ok(())
    }

    fn create_segment(&self, path: &Path, prealloc_bytes: u64) -> io::Result<Self::File> {
        // StdSegmentFs syncs the file at create: the prealloc length is
        // durable-if-the-name-survives (the blocks are holes — ADR-0119
        // D1); the name still needs the dir barrier.
        let len = usize::try_from(prealloc_bytes).expect("prealloc fits usize");
        self.segment_create_logged(path, || self.create_inode(path, vec![0; len], vec![0; len]))
    }

    fn create_segment_unsynced(&self, path: &Path, prealloc_bytes: u64) -> io::Result<Self::File> {
        // No create-time sync (M2.5-S01): the OS sees the `set_len` length,
        // the journal has not committed it — a cut before the caller's
        // barrier leaves the file at 0 or at the end of whichever pending
        // piece survived, never at the prealloc length (F-L04-05,
        // ADR-0119 A2). A barrier on the fd makes the length durable.
        let len = usize::try_from(prealloc_bytes).expect("prealloc fits usize");
        self.segment_create_logged(path, || self.create_inode(path, vec![0; len], Vec::new()))
    }

    /// A tier file's create, logged with its result and whether its name
    /// exists after the call. Both create points fire inside this call, so
    /// the log holds every injected create failure: `tier_create_fail`
    /// before the inode exists (`create_new` refused, `EMFILE`'s shape),
    /// `tier_create_post_fail` after it is made and named (a later step of
    /// the same call failed: `set_len`, the `O_DIRECT` probe's `/proc`
    /// open or `sync_all`), its handle then closed and the file left.
    fn create_tier(&self, path: &Path, mode: TierIoMode) -> io::Result<Self::File> {
        // Synced at create like the std tier (empty either way); `Direct`
        // flags the inode so every tier write is alignment-asserted — the
        // `O_DIRECT` contract the fault points broke unseen while the sim
        // took the mode-blind default (F-L04-14, ADR-0119 A1).
        let (created, logged) = if inf_foundation::fault::fire(crate::fault::TIER_CREATE_FAIL) {
            let point = crate::fault::TIER_CREATE_FAIL;
            (Err(crate::fault::injected(point)), CallResult::Injected(point))
        } else {
            match self.create_inode_full(
                path,
                Vec::new(),
                Vec::new(),
                0,
                mode == TierIoMode::Direct,
                false,
            ) {
                Ok(file) if inf_foundation::fault::fire(crate::fault::TIER_CREATE_POST_FAIL) => {
                    drop(file);
                    let point = crate::fault::TIER_CREATE_POST_FAIL;
                    (Err(crate::fault::injected(point)), CallResult::Injected(point))
                }
                created => {
                    let logged = CallResult::of(&created);
                    (created, logged)
                }
            }
        };
        let mut state = self.state.borrow_mut();
        let call = DiskCall::CreateTier { left_file: state.os_names.contains_key(path) };
        state.calls.record(call, path, logged);
        drop(state);
        created
    }

    /// The mode of *this* open, as [`open_segment_append`](Self::open_segment_append).
    fn open_tier(&self, path: &Path, mode: TierIoMode) -> io::Result<Self::File> {
        self.open_handle(path, mode == TierIoMode::Direct)
    }

    fn create_segment_direct(&self, path: &Path, prealloc_bytes: u64) -> io::Result<Self::File> {
        // Empty, volatile, with a target (ADR-0086 D8): the rotor's driver
        // zero-fill grows it and its barrier makes the length durable —
        // exactly the real sparse-then-written shape, so the not-ready
        // rotation and the lost-barrier reopen are reachable here.
        self.segment_create_logged(path, || {
            self.create_inode_targeted(path, Vec::new(), Vec::new(), prealloc_bytes)
        })
    }

    fn create_meta(&self, path: &Path) -> io::Result<Self::File> {
        // No durability side effects (ADR-0221 D15): all volatile.
        self.create_logged(path, || self.create_inode(path, Vec::new(), Vec::new()))
    }

    fn create_meta_direct(&self, path: &Path) -> io::Result<Self::File> {
        self.create_logged(path, || {
            if self.state.borrow().refuse_direct_meta {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "SimDisk: O_DIRECT refused (refuse_direct_meta)",
                ));
            }
            // Volatile like `create_meta`, flagged direct: every driver
            // write to it is alignment-asserted (ADR-0088 D3) and gated by
            // the meta refusal budget (D3 as amended).
            self.create_inode_full(path, Vec::new(), Vec::new(), 0, true, true)
        })
    }

    fn open_dir(&self, dir: &Path) -> io::Result<SegmentDir<Self::File>> {
        let mut state = self.state.borrow_mut();
        state.dead_check()?;
        if let Some(RefusedDirs { named, errno }) = state.dir_opens_refused
            && named(dir)
        {
            return Err(io::Error::from_raw_os_error(errno));
        }
        if !state.dirs.contains(dir) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("no dir {}", dir.display()),
            ));
        }
        state.next_dir_fd += 1;
        let fd = DIR_FD_BASE + state.next_dir_fd;
        state.dir_fds.insert(fd, dir.to_path_buf());
        let target = Target::Dir(dir.to_path_buf(), fd);
        Ok(SegmentDir::new(SimFile { state: Rc::clone(&self.state), target }))
    }

    fn open_write(&self, path: &Path) -> io::Result<Self::File> {
        self.open_handle(path, false)
    }

    fn open_read(&self, path: &Path) -> io::Result<Self::File> {
        self.open_write(path)
    }

    /// The reopened tail takes the mode of *this* open (ADR-0086 D4 as
    /// amended): `O_DIRECT` is a property of the open file description,
    /// not the inode (F-L04-07), so a segment created direct and
    /// reopened `Buffered` (the FUA → FLUSH transition, packed frames at
    /// the v3 tail's aligned end) takes packed writes on the new fd while
    /// any still-open direct fd stays alignment-checked, and a buffered
    /// segment reopened `Direct` asserts alignment on the new fd only.
    fn open_segment_append(&self, path: &Path, mode: SegmentIoMode) -> io::Result<Self::File> {
        self.open_handle(path, mode == SegmentIoMode::Direct)
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        let renamed = self.rename_names(from, to);
        let result = CallResult::of(&renamed);
        if calls::is_manifest(to) {
            self.state.borrow_mut().calls.record(DiskCall::ManifestRename, to, result);
        } else if DiskFile::of(from).or(DiskFile::of(to)).is_some() {
            let mut state = self.state.borrow_mut();
            state.calls.record_from(DiskCall::Rename, to, Some(from), result);
        }
        renamed
    }

    /// A name's removal; one on a tier file's name is logged as the tier
    /// unlinks are, so an oracle counts every tier-file unlink whichever
    /// call made it, and one on any other logged family's name as a
    /// remove of that family.
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        let mut state = self.state.borrow_mut();
        let removed = state.remove_name(path);
        let logged = CallResult::of(&removed);
        match DiskFile::of(path) {
            Some(DiskFile::Tier) => state.calls.record(DiskCall::RemoveTier, path, logged),
            Some(file) => state.calls.record(DiskCall::Remove { file }, path, logged),
            None => {}
        }
        removed
    }

    /// A retired tier file's unlink (ADR-0156 D3): `tier_unlink_fail` fires
    /// here, under the disk's own borrow, before the name is touched, and
    /// the call log records every attempt with its result, so an oracle
    /// anchors on the disk's entry, never on the caller's report.
    fn unlink_tier(&self, path: &Path) -> io::Result<()> {
        let mut state = self.state.borrow_mut();
        let (result, logged) = if inf_foundation::fault::fire(crate::fault::TIER_UNLINK_FAIL) {
            let point = crate::fault::TIER_UNLINK_FAIL;
            (Err(crate::fault::injected(point)), CallResult::Injected(point))
        } else {
            let removed = state.remove_name(path);
            let logged = CallResult::of(&removed);
            (removed, logged)
        };
        state.calls.record(DiskCall::UnlinkTier, path, logged);
        result
    }
}

#[cfg(test)]
mod stall_tests {
    use super::*;

    fn armed_cfg() -> StallConfig {
        StallConfig {
            base_ns: 120_000,
            tail_permille: 30,
            tail_mult: 8,
            episode_gap_ns: 1_500_000_000,
            episode_ms_min: 50,
            episode_ms_max: 90,
            through_base_ns: 0,
            write_base_ns: 0,
            write_bytes_per_s: 0,
            read_bytes_per_s: 0,
            wedge_every_writes: 0,
            wedge_ns: 0,
        }
    }

    /// ADR-0087 D2 as amended: every Nth plain write is wedged by a fixed
    /// term on top of its draw; the writes around it are untouched and
    /// the flush timeline never sees it.
    #[test]
    fn wedge_delays_every_nth_plain_write_only() {
        let mut cfg = armed_cfg();
        cfg.write_base_ns = 8_000;
        cfg.tail_permille = 0;
        cfg.wedge_every_writes = 3;
        cfg.wedge_ns = 150_000_000;
        let disk = SimDisk::with_stall(SimDiskConfig::default(), cfg, 7);
        let w1 = disk.schedule_write(1_000, 4096).expect("armed");
        let w2 = disk.schedule_write(1_000, 4096).expect("armed");
        let w3 = disk.schedule_write(1_000, 4096).expect("armed");
        let w4 = disk.schedule_write(1_000, 4096).expect("armed");
        assert_eq!(w1, 9_000);
        assert_eq!(w2, 9_000);
        assert_eq!(w3, 9_000 + 150_000_000, "the third write is wedged");
        assert_eq!(w4, 9_000, "the next one is not");
        let sync = disk.schedule_fsync(1_000).expect("armed");
        assert!(sync < w3, "the wedge never rides the flush timeline");
    }

    #[test]
    fn plain_writes_defer_only_when_armed_and_off_the_flush_timeline() {
        // ADR-0087 D7: `write_base_ns = 0` keeps plain writes inline
        // (every pre-S35 trace byte-identical); armed, each write draws
        // its own service time without advancing the serial flush
        // timeline, so a write issued after an fsync can be due before
        // or after it — the reorder the written prefix must survive.
        let off = SimDisk::with_stall(SimDiskConfig::default(), armed_cfg(), 7);
        assert_eq!(off.schedule_write(1_000, 4096), None);
        let mut cfg = armed_cfg();
        cfg.write_base_ns = 8_000;
        let on = SimDisk::with_stall(SimDiskConfig::default(), cfg, 7);
        let sync_due = on.schedule_fsync(1_000).expect("armed");
        let write_due = on.schedule_write(1_000, 4096).expect("armed");
        assert!(write_due >= 1_000 + 8_000, "base service time");
        assert!(write_due < sync_due, "a plain write does not queue behind the flush unit");
        let next_sync = on.schedule_fsync(1_000).expect("armed");
        assert!(next_sync >= sync_due, "the flush timeline stays serial");
    }

    /// ADR-0088 D8: with a byte rate armed, every write and read queues
    /// FIFO on one shared byte timeline by its length; with the rate at
    /// 0 nothing changes (reads stay inline, writes keep their draws).
    #[test]
    fn bandwidth_term_queues_every_class_on_one_byte_timeline() {
        let mut cfg = armed_cfg();
        cfg.write_bytes_per_s = 1_000_000_000; // 1 byte per ns
        cfg.read_bytes_per_s = 1_000_000_000;
        let disk = SimDisk::with_stall(SimDiskConfig::default(), cfg, 11);
        // A 1 MiB plain write takes ~1 ms of transfer (base is 0).
        let w1 = disk.schedule_write(1_000, 1 << 20).expect("rate armed");
        assert!(w1 >= 1_000 + (1 << 20), "transfer time at the rate");
        // A 4 KiB write-through issued at the same instant queues behind it.
        let w2 = disk.schedule_write_through(1_000, 4096).expect("rate armed");
        assert!(w2 >= w1 + 4096, "FIFO behind the in-flight transfer");
        // A read shares the same timeline.
        let r = disk.schedule_read(1_000, 8192).expect("read rate armed");
        assert!(r >= w2 + 8192);
        // Idle timeline: a later op starts at `now`.
        let later = disk.schedule_write(r + 1_000_000, 4096).expect("rate armed");
        assert_eq!(later, r + 1_000_000 + 4096);
        // The unarmed rate keeps reads inline.
        let off = SimDisk::with_stall(SimDiskConfig::default(), armed_cfg(), 11);
        assert_eq!(off.schedule_read(1_000, 8192), None);
    }

    #[test]
    fn unarmed_disk_schedules_nothing() {
        // The legacy instant device: no model, no draw, no deferral.
        let disk = SimDisk::new();
        assert_eq!(disk.schedule_fsync(1_000), None);
    }

    #[test]
    fn schedule_is_deterministic_and_fifo() {
        // Same seed over the same (now) sequence ⇒ identical completion
        // times (L7), and the serial timeline never goes backwards.
        let a = SimDisk::with_stall(SimDiskConfig::default(), armed_cfg(), 42);
        let b = SimDisk::with_stall(SimDiskConfig::default(), armed_cfg(), 42);
        let mut last = 0;
        for step in 0..2_000u64 {
            let now = step * 1_000_000;
            let due_a = a.schedule_fsync(now).expect("armed");
            let due_b = b.schedule_fsync(now).expect("armed");
            assert_eq!(due_a, due_b);
            assert!(due_a >= now + 120_000, "every fsync pays at least the base");
            assert!(due_a >= last, "device timeline is FIFO");
            last = due_a;
        }
    }

    #[test]
    fn episodes_wedge_the_device_for_tens_of_ms() {
        // Walking virtual time across several episode gaps must hit at
        // least one 50–90 ms stall (the S14 model's whole point).
        let disk = SimDisk::with_stall(SimDiskConfig::default(), armed_cfg(), 7);
        let mut worst_service = 0u64;
        for step in 0..6_000u64 {
            let now = step * 1_000_000;
            let due = disk.schedule_fsync(now).expect("armed");
            worst_service = worst_service.max(due.saturating_sub(now));
        }
        assert!(
            worst_service >= 50_000_000,
            "no episode engaged across ~6 sim-seconds (worst {worst_service} ns)"
        );
    }

    #[test]
    fn a_device_that_stands_still_ends_nothing_it_names_before_its_time() {
        let cfg = StallConfig {
            base_ns: 100,
            write_base_ns: 10,
            through_base_ns: 20,
            ..StallConfig::instant()
        };
        let disk = SimDisk::with_stall(SimDiskConfig::default(), cfg, 7);
        assert_eq!(disk.schedule_fsync(0), Some(100), "before the stall");
        disk.stand_still_until(5_000, Still::Barriers);
        assert_eq!(disk.schedule_write(1_000, 1), Some(1_010), "a write passes");
        disk.stand_still_until(5_000, Still::WritesToo);
        assert_eq!(disk.schedule_write(1_000, 1), Some(5_010));
        assert_eq!(disk.schedule_write_through(1_000, 1), Some(5_020));
        assert_eq!(disk.schedule_fsync(1_000), Some(5_100));
        assert_eq!(disk.schedule_fsync(1_000), Some(5_200), "the next waits behind it");
        assert_eq!(disk.schedule_write(6_000, 1), Some(6_010), "behind the stall");
        disk.stand_still_until(9_000, Still::WritesToo);
        disk.power_cut(0xDEAD);
        assert_eq!(disk.schedule_write(7_000, 1), Some(7_010), "a cut ends the stall");
        assert_eq!(disk.schedule_fsync(7_000), Some(7_100));
    }

    #[test]
    fn power_cut_resets_the_timeline_but_not_the_stream() {
        // Post-cut the device starts idle (`device_free_at` cleared); the
        // seeded episode stream continues so replay stays byte-identical.
        let disk = SimDisk::with_stall(SimDiskConfig::default(), armed_cfg(), 9);
        for step in 0..100u64 {
            let _ = disk.schedule_fsync(step * 1_000_000);
        }
        disk.power_cut(0xDEAD);
        let due = disk.schedule_fsync(200_000_000).expect("armed");
        assert!(due >= 200_000_000 + 120_000);
        // Idle device: base + tail only, unless an episode straddles.
        assert!(due <= 200_000_000 + 120_000 * 9 + 90_000_000);
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, reason = "test-only: a simulated disk's own names")]
mod model_tests {
    use super::*;

    fn copied() -> u64 {
        COPIED_BYTES.with(|c| c.replace(0))
    }

    fn disk_with(name: &str, len: usize) -> (SimDisk, SimFile) {
        let disk = SimDisk::new();
        disk.create_dir_all(Path::new("d")).expect("dirs");
        let file = disk.create_segment(&Path::new("d").join(name), len as u64).expect("create");
        disk.sync_dir(Path::new("d")).expect("commit");
        (disk, file)
    }

    /// The capacity counts the files of every `cold/` directory as they
    /// stand and what a write adds to them: a write to its last byte fits,
    /// one past it is refused and counted, and neither bytes already there
    /// nor another directory's ask for room.
    #[test]
    fn a_write_past_the_cold_capacity_is_refused() {
        let disk = SimDisk::new();
        let mut files =
            [("a/cold", "one"), ("b/cold", "two"), ("b/log", "seg")].map(|(dir, name)| {
                disk.create_dir_all(Path::new(dir)).expect("dirs");
                disk.create_tier(&Path::new(dir).join(name), TierIoMode::Buffered).expect("a file")
            });
        disk.set_cold_capacity(Some(100));
        files[0].write_at(0, &[1; 60]).expect("fits");
        let refused = files[1].write_at(0, &[2; 41]).expect_err("one byte past");
        assert_eq!((refused.kind(), disk.faults_fired()), (io::ErrorKind::StorageFull, 1));
        files[1].write_at(0, &[2; 40]).expect("to the last byte");
        files[0].write_at(0, &[3; 60]).expect("over its own bytes");
        files[0].write_at(30, &[4; 31]).expect_err("a byte more, from the middle");
        files[2].write_at(0, &[5; 900]).expect("not a `cold/` file");
        disk.set_cold_capacity(Some(50));
        files[0].write_at(0, &[6; 60]).expect("a full disk still takes bytes it holds");
        disk.set_cold_capacity(None);
        files[1].write_at(0, &[7; 500]).expect("a disk with room");
        assert_eq!(disk.faults_fired(), 2);
    }

    /// Perf row (L04): an fdatasync costs the dirty bytes, not the file —
    /// 1000 barriers over two 2 KiB writes on a 64 MiB segment copy 4 MB,
    /// not 64 GB.
    #[test]
    fn fdatasync_copies_dirty_bytes_not_the_file() {
        let (_disk, mut file) = disk_with("seg-000000.ilog", 64 << 20);
        copied();
        for i in 0..1000u64 {
            file.write_at(i * 4096, &[7u8; 2048]).expect("write");
            file.write_at(i * 4096 + 2048, &[7u8; 2048]).expect("write");
            file.sync_data().expect("fsync");
        }
        assert_eq!(copied(), 1000 * 4096, "a barrier copies its writes' bytes, each once");
    }

    /// A driver file fd reads the OS names of its own inode alone, beside
    /// another namespace's open tier file, and the new name after a rename;
    /// a directory fd, a closed fd and one never issued read none.
    #[test]
    fn a_file_fd_reads_the_names_of_its_inode() {
        let disk = SimDisk::new();
        let dir = Path::new("shard-0").join("ns-7").join("cold");
        let other_dir = Path::new("shard-0").join("ns-8").join("cold");
        disk.create_dir_all(&dir).expect("dirs");
        disk.create_dir_all(&other_dir).expect("other dirs");
        let (first, second) = (dir.join("tier-000000.itier"), dir.join("tier-000001.itier"));
        let other_name = other_dir.join("tier-000000.itier");
        let tier = disk.create_tier(&first, TierIoMode::Buffered).expect("tier");
        let other = disk.create_tier(&other_name, TierIoMode::Buffered).expect("other tier");
        let (fd, other_fd) = (tier.raw_fd().expect("fd"), other.raw_fd().expect("other fd"));
        assert_eq!(disk.file_fd_names(fd), vec![first.clone()], "an fd names its own inode alone");
        assert_eq!(disk.file_fd_names(other_fd), vec![other_name.clone()]);
        disk.rename(&first, &second).expect("rename");
        assert_eq!(disk.file_fd_names(fd), vec![second], "the fd follows its inode");
        assert_eq!(disk.file_fd_names(other_fd), vec![other_name], "no other fd's name moved");
        let dir_fd = disk.open_dir(&dir).expect("dir").0.raw_fd().expect("dir fd");
        assert!(disk.file_fd_names(dir_fd).is_empty(), "a directory fd names no file");
        assert!(disk.file_fd_names(-1).is_empty(), "a fd the model never issued names nothing");
        drop(tier);
        assert!(disk.file_fd_names(fd).is_empty(), "a closed fd names nothing");
    }

    /// The family accessors read the model's own tables: open descriptors
    /// by the name of their inode, names by the predicate, and a barrier
    /// held by the name behind its fd and the hold's scope until it lifts.
    #[test]
    fn a_named_family_counts_its_open_files_and_holds_its_syncs() {
        fn is_blob(name: &Path) -> bool {
            name.extension().is_some_and(|ext| ext == "iblob")
        }
        let disk = SimDisk::new();
        disk.create_dir_all(Path::new("d")).expect("dirs");
        let one = disk.create_tier(&Path::new("d").join("blob-1.iblob"), TierIoMode::Buffered);
        let two = disk.create_tier(&Path::new("d").join("blob-2.iblob"), TierIoMode::Buffered);
        let seg = disk.create_segment(&Path::new("d").join("seg-0.ilog"), 4096).expect("seg");
        let (one, two) = (one.expect("blob 1"), two.expect("blob 2"));
        assert_eq!(disk.open_files_named(is_blob), 2);
        assert_eq!(disk.names_where(is_blob).len(), 2);
        let (blob_fd, seg_fd) = (one.raw_fd().expect("fd"), seg.raw_fd().expect("fd"));
        let held = |fd, kind| disk.barrier_held(fd, kind);
        assert!(!held(blob_fd, BarrierKind::Standalone), "no hold armed");
        disk.hold_syncs(Some(is_blob));
        assert!(held(blob_fd, BarrierKind::Standalone));
        assert!(!held(seg_fd, BarrierKind::Standalone), "the hold names one family");
        assert!(!held(blob_fd, BarrierKind::Linked), "a sync hold keeps standalone syncs alone");
        assert!(!held(blob_fd, BarrierKind::WriteThrough), "and passes a write-through write");
        let read = disk.open_tier(&Path::new("d").join("blob-1.iblob"), TierIoMode::Buffered);
        let counts = || (disk.open_files_named(is_blob), disk.open_creators_named(is_blob));
        assert_eq!(counts(), (3, 2), "an open of a standing name is no creator");
        drop((two, read));
        assert_eq!(counts(), (1, 1), "a closed handle leaves both counts");
        disk.hold_syncs(None);
        assert!(!held(blob_fd, BarrierKind::Standalone), "the hold lifted");
        disk.hold_barriers(Some(is_blob));
        for kind in [BarrierKind::Standalone, BarrierKind::Linked, BarrierKind::WriteThrough] {
            assert!(held(blob_fd, kind), "a barrier hold keeps a {kind:?} barrier");
        }
        assert!(!held(seg_fd, BarrierKind::Linked), "a barrier hold names one family");
        disk.hold_syncs(Some(is_blob));
        assert!(!held(blob_fd, BarrierKind::Linked), "arming a sync hold replaces it");
        disk.hold_syncs(None);
        assert!(disk.fd_named(blob_fd, is_blob), "an fd names its inode's family");
        assert!(!disk.fd_named(seg_fd, is_blob), "and no other");
        assert!(!disk.fd_named(-1, is_blob), "a fd the model never issued names nothing");
    }

    /// A read hold names one family by the name behind its fd: held while
    /// armed, not once lifted, and never on a closed descriptor, whose read
    /// the driver then submits and the model answers `EBADF`, counted.
    #[test]
    fn a_named_family_holds_its_reads_until_the_hold_lifts_or_its_fd_closes() {
        fn is_tier(name: &Path) -> bool {
            name.extension().is_some_and(|ext| ext == "itier")
        }
        let disk = SimDisk::new();
        disk.create_dir_all(Path::new("d")).expect("dirs");
        let tier = disk.create_tier(&Path::new("d").join("tier-1.itier"), TierIoMode::Buffered);
        let tier = tier.expect("tier");
        let seg = disk.create_segment(&Path::new("d").join("seg-0.ilog"), 4096).expect("seg");
        let (tier_fd, seg_fd) = (tier.raw_fd().expect("fd"), seg.raw_fd().expect("fd"));
        assert!(!disk.read_held(tier_fd), "no hold armed");
        disk.hold_reads(Some(is_tier));
        assert!(disk.read_held(tier_fd));
        assert!(!disk.read_held(seg_fd), "the hold names one family");
        disk.hold_reads(None);
        assert!(!disk.read_held(tier_fd), "the hold lifted");
        disk.hold_reads(Some(is_tier));
        drop(tier);
        assert!(!disk.read_held(tier_fd), "a closed descriptor is never held");
        let mut buf = [0u8; 8];
        let at = FileOffset::new(0).expect("offset 0");
        let read = disk.driver_read_at(tier_fd, at, &mut buf);
        assert_eq!(read.err().and_then(|err| err.raw_os_error()), Some(libc::EBADF));
        assert_eq!(disk.closed_fd_ops(), 1, "the closed descriptor's read is counted");
        disk.hold_reads(None);
    }

    /// Perf row (L04): the determinism digest hashes the resident image
    /// in place — no second copy of the disk.
    #[test]
    fn image_digest_copies_nothing() {
        let (disk, mut file) = disk_with("seg-000000.ilog", 8 << 20);
        file.write_at(0, b"hello").expect("write");
        copied();
        let digest = disk.image_digest();
        assert_eq!(copied(), 0, "image_digest materialized a copy of the disk");
        // The digest is the chained hash over `image()`, unchanged.
        let mut acc = 0xD15C_0BAD_5EED_0001;
        for (path, bytes) in disk.image() {
            acc = hash64(path.as_os_str().as_encoded_bytes(), acc);
            acc = hash64(&bytes, acc);
        }
        assert_eq!(digest, acc);
    }

    /// A barrier leaves the image of its sending, on every op mix: plain
    /// writes, write-throughs, truncates and cuts, with up to three barriers
    /// at the device at once and ended in any order. The reference is the OS
    /// view cloned as each is sent; bytes a write-through made durable since
    /// are put on it.
    #[test]
    fn a_barrier_leaves_the_image_of_its_sending() {
        let (mut late, mut empty) = (0, 0);
        for seed in 0..64u64 {
            let mut rng = SplitMix64::new(seed ^ 0x5C1E_0000);
            let mut inode = Inode { sector: 512, ..Inode::default() };
            let mut issued = 0;
            // Odd seeds start as an unsynced create: a length the OS sees
            // and no barrier has committed (ADR-0119 A2).
            if seed % 2 == 1 {
                inode.os = vec![0; 4096];
                inode.pending.extend(issued, 4096);
                issued += 1;
            }
            let mut sent: Vec<(SyncMark, Vec<u8>)> = Vec::new();
            let mut ended = SyncMark(0);
            for step in 0..300u32 {
                let at = format!("seed {seed} step {step}");
                match rng.next_below(12) {
                    0..=4 => {
                        let off = rng.next_below(8192);
                        let len = 1 + rng.next_below(2048) as usize;
                        let byte = (rng.next_below(256)) as u8;
                        inode.write(issued, off, &vec![byte; len]);
                        issued += 1;
                    }
                    5 => {
                        let off = rng.next_below(8192);
                        let len = 1 + rng.next_below(2048);
                        let (from, to) = (off as usize, (off + len) as usize);
                        for (_, image) in &mut sent {
                            image.resize(image.len().max(to), 0);
                            image[from..to].fill(0xA5);
                        }
                        inode.write_through(issued, off, &vec![0xA5; len as usize]);
                        assert!(inode.durable[from..to].iter().all(|&b| b == 0xA5), "{at}");
                        issued += 1;
                    }
                    6 => {
                        let len = rng.next_below(10_240);
                        inode.truncate(issued, len);
                        issued += 1;
                    }
                    7 | 8 if sent.len() < 3 => sent.push((SyncMark(issued), inode.os.clone())),
                    9 | 10 if !sent.is_empty() => {
                        let one = rng.next_below(sent.len() as u64) as usize;
                        let (mark, image) = sent.swap_remove(one);
                        inode.sync(mark);
                        // A barrier sent before one that has ended adds nothing.
                        if mark >= ended {
                            assert_eq!(inode.durable, image, "{at}: barrier");
                            ended = mark;
                        }
                        late += u32::from(inode.pending.volatile_span().is_some());
                        empty += u32::from(inode.pending.volatile_span().is_none());
                    }
                    11 => {
                        inode.cut(&mut rng);
                        assert_eq!(inode.durable, inode.os, "{at}: cut");
                        assert!(inode.pending.volatile_span().is_none(), "{at}: cut");
                        sent.clear();
                    }
                    _ => {}
                }
            }
        }
        assert!(late > 100 && empty > 100, "ends with bytes left {late}, with none {empty}");
    }
}
