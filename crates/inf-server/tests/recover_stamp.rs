//! M2.5-S12 (ADR-0031) recovery policy over the v2 frame stamp, end to end
//! on the injected `MemFs` seam: mixed v1→v2 logs replay (the upgrade
//! shape); a v1 frame *after* a v2 frame refuses (no honest writer);
//! seq/attestation continuity violations between byte-adjacent validating
//! frames refuse; an epoch regression at a frame boundary ends replay as
//! discarded-life residue (never applied, never fatal); and every
//! recovery-for-append derives an epoch above everything it observed.
//! The beyond-the-data-end attestation taxonomy lives in
//! `recover_torn.rs`; scan mechanics in `inf-log/tests/tail_scan.rs`.
#![allow(
    clippy::disallowed_methods,
    reason = "test target: its fixtures' own MANIFEST (ADR-0221 D5)"
)]

use std::cell::Cell;
use std::path::PathBuf;

use inf_foundation::KeyHasher;
use inf_log::FrameLayout;
use inf_log::ckpt::SyncIckWriter;
use inf_log::fs::mem::MemFs;
use inf_log::fs::{SegmentFile, SegmentFs};
use inf_log::{
    FRAME_HEADER_LEN, FrameBuilder, FrameStamp, Lsn, NsId, RecordView, SegmentId, SegmentRotor,
    UnitFixture, create_cell_dirs, segment_file_name, write_unit,
};
use inf_store::{FsyncClass, Keyspace, NsMode, NsSpec, TierSpec};

mod support;
use support::*;

/// A tiered namespace beside the plain one (F-L14-01): its displacement
/// markers are what the end-of-replay check audits.
const TIER_NS: NsId = NsId(17);

/// `fresh_keyspace` plus a materialized tiered namespace (no MANIFEST —
/// the first-crash shape: the catalog names it, no checkpoint does).
fn tiered_keyspace() -> Keyspace {
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    let mut ks = fresh_keyspace();
    ks.ns_create(
        NsSpec {
            id: TIER_NS,
            name: b"hot".to_vec(),
            mode: NsMode::Durable,
            fsync: Some(FsyncClass::Always),
            policy: None,
            maxmemory: None,
            tier: Some(TierSpec::for_budget(8 << 20)),
            path_entries_max: None,
        },
        &census,
    )
    .expect("tiered ns");
    ks
}

/// A fresh cell dir with a preallocated `seg-000000.ilog`, frames placed
/// by hand at exact offsets — the only way to author v1 (legacy) and
/// adversarial stamp shapes no shipping writer emits.
struct HandLog {
    fs: MemFs,
    log_dir: PathBuf,
    offset: u32,
    /// The greatest epoch a frame placed here carries.
    top_epoch: Cell<u32>,
}

impl HandLog {
    fn new(fs: &MemFs) -> HandLog {
        let dirs = create_cell_dirs(fs, std::path::Path::new("data/shard-0")).expect("dirs");
        let rotor = SegmentRotor::create_fresh(fs.clone(), dirs.log.clone(), cfg().geometry)
            .expect("rotor");
        drop(rotor);
        HandLog { fs: fs.clone(), log_dir: dirs.log, offset: 0, top_epoch: Cell::new(0) }
    }

    fn poke(&self, offset: u32, bytes: &[u8]) {
        self.poke_in(SegmentId(0), offset, bytes);
    }

    fn poke_in(&self, segment: SegmentId, offset: u32, bytes: &[u8]) {
        let mut file =
            self.fs.open_write(&self.log_dir.join(segment_file_name(segment))).expect("open");
        file.write_at(u64::from(offset), bytes).expect("write");
    }

    /// Append one v2 frame (`SET key value`) with `stamp` at the current
    /// cursor; returns its base offset.
    fn v2_frame(&mut self, key: &[u8], value: &[u8], stamp: FrameStamp) -> u32 {
        let at = self.offset;
        let len = self.v2_frame_in(SegmentId(0), at, key, value, stamp);
        self.offset += len;
        at
    }

    /// Place one v2 frame at `offset` of `segment` (which must exist);
    /// returns its length.
    fn v2_frame_in(
        &self,
        segment: SegmentId,
        offset: u32,
        key: &[u8],
        value: &[u8],
        stamp: FrameStamp,
    ) -> u32 {
        self.records_in(
            segment,
            offset,
            &[RecordView::StringPostImage { ns: NS, key, value }],
            stamp,
        )
    }

    /// Place one v2 frame carrying `records` at `offset` of `segment`;
    /// returns its length.
    fn records_in(
        &self,
        segment: SegmentId,
        offset: u32,
        records: &[RecordView<'_>],
        stamp: FrameStamp,
    ) -> u32 {
        let mut b = FrameBuilder::new();
        for record in records {
            b.append(record);
        }
        let first = Lsn::new(segment, offset + FRAME_HEADER_LEN as u32);
        let bytes = b.finalize(first, stamp, FrameLayout::Packed).to_vec();
        self.poke_in(segment, offset, &bytes);
        self.top_epoch.set(self.top_epoch.get().max(stamp.epoch));
        u32::try_from(bytes.len()).expect("fits u32")
    }

    /// Preallocate `segment` (zeros, the rotor's shape) so frames can be
    /// placed in it.
    fn prealloc(&self, segment: SegmentId) {
        let file = self
            .fs
            .create_segment(&self.log_dir.join(segment_file_name(segment)), 1 << 16)
            .expect("prealloc");
        drop(file);
    }

    /// Append one legacy v1 frame (magic `IFR1`, 20-byte header, no stamp)
    /// at the current cursor; returns its base offset.
    fn v1_frame(&mut self, key: &[u8], value: &[u8]) -> u32 {
        let at = self.offset;
        self.offset += self.v1_frame_in(SegmentId(0), at, key, value);
        at
    }

    /// Place one v1 frame at `offset` of `segment`; returns its length.
    fn v1_frame_in(&self, segment: SegmentId, offset: u32, key: &[u8], value: &[u8]) -> u32 {
        let record = RecordView::StringPostImage { ns: NS, key, value };
        let mut body = Vec::new();
        record.encode_into(&mut body);
        let frame_len = u32::try_from(20 + body.len() + 4).expect("fits u32");
        let mut frame = Vec::with_capacity(frame_len as usize);
        frame.extend_from_slice(b"IFR1");
        frame.extend_from_slice(&frame_len.to_le_bytes());
        frame.extend_from_slice(&1u32.to_le_bytes());
        frame.extend_from_slice(&segment.0.to_le_bytes());
        frame.extend_from_slice(&(offset + 20).to_le_bytes());
        frame.extend_from_slice(&body);
        let crc = inf_simd::crc32c(&frame);
        frame.extend_from_slice(&crc.to_le_bytes());
        self.poke_in(segment, offset, &frame);
        frame_len
    }

    /// Place a recycled life's frame at `offset` of `segment`: whole, and
    /// stamped for segment 9, which it was written in.
    fn foreign_frame_in(&self, segment: SegmentId, offset: u32, stamp: FrameStamp) {
        let mut b = FrameBuilder::new();
        b.append(&RecordView::StringPostImage { ns: NS, key: b"foreign", value: b"stale" });
        let first = Lsn::new(SegmentId(9), offset + FRAME_HEADER_LEN as u32);
        self.poke_in(segment, offset, b.finalize(first, stamp, FrameLayout::Packed));
    }
}

#[test]
fn mixed_v1_then_v2_log_replays_and_resumes_above_the_observed_epoch() {
    // The upgrade shape (ADR-0031 D2): a log written by an alpha.1 binary
    // (v1 frames), resumed by this binary (v2 frames), replays whole; the
    // next life's epoch tops the v2 frames it saw.
    let fs = MemFs::new();
    let mut log = HandLog::new(&fs);
    log.v1_frame(b"a", b"1");
    log.v2_frame(b"b", b"2", stamp(4, 7, 0));
    log.v2_frame(b"c", b"3", stamp(4, 8, 0));

    let mut ks = fresh_keyspace();
    let (rotor, stats) = recover(&fs, &mut ks).expect("mixed-era log replays");
    assert_eq!(get(&mut ks, b"a").as_deref(), Some(&b"1"[..]));
    assert_eq!(get(&mut ks, b"b").as_deref(), Some(&b"2"[..]));
    assert_eq!(get(&mut ks, b"c").as_deref(), Some(&b"3"[..]));
    assert_eq!(stats.frames, 3);
    assert_eq!(rotor.resume_epoch(), 5, "resume tops the observed epoch 4");
}

#[test]
fn v1_frame_after_a_v2_frame_refuses_to_start() {
    // Append order makes a v1 frame after a v2 frame unreachable by any
    // honest writer (alpha.1 cannot read v2 logs — ADR-0031 D2).
    let fs = MemFs::new();
    let mut log = HandLog::new(&fs);
    log.v2_frame(b"a", b"1", stamp(1, 1, 0));
    log.v1_frame(b"b", b"2");

    let mut ks = fresh_keyspace();
    let err = recover(&fs, &mut ks).expect_err("v1-after-v2 is fail-stop");
    assert!(err.to_string().contains("format-v1 frame follows a v2 frame"), "{err}");
}

#[test]
fn seq_gap_between_adjacent_frames_refuses_to_start() {
    // Byte-adjacent validating frames with a seq hole: no honest writer
    // emits it (within a life, seq → offset is contiguous — ADR-0031 D3).
    let fs = MemFs::new();
    let mut log = HandLog::new(&fs);
    log.v2_frame(b"a", b"1", stamp(1, 1, 0));
    log.v2_frame(b"b", b"2", stamp(1, 3, 0));

    let mut ks = fresh_keyspace();
    let err = recover(&fs, &mut ks).expect_err("a prefix seq gap is fail-stop");
    let msg = err.to_string();
    assert!(msg.contains("seq 3 follows seq 1"), "{msg}");
    assert!(msg.contains("refusing to start"), "{msg}");
}

#[test]
fn epoch_step_without_seq_restart_refuses_to_start() {
    let fs = MemFs::new();
    let mut log = HandLog::new(&fs);
    log.v2_frame(b"a", b"1", stamp(1, 1, 0));
    log.v2_frame(b"b", b"2", stamp(2, 5, 0));

    let mut ks = fresh_keyspace();
    let err = recover(&fs, &mut ks).expect_err("an epoch step stamps seq 1");
    assert!(err.to_string().contains("epoch stepped 1 → 2 but seq is 5"), "{err}");
}

#[test]
fn attestation_regression_within_an_epoch_refuses_to_start() {
    // The watermark is monotone within a life; a covered_lsn regression
    // between adjacent frames is forged or corrupt evidence (ADR-0031 D3).
    let fs = MemFs::new();
    let mut log = HandLog::new(&fs);
    let first = log.v2_frame(b"a", b"1", stamp(1, 1, 0));
    let second_base_guess = log.offset;
    log.v2_frame(b"b", b"2", stamp(1, 2, u64::from(second_base_guess)));
    log.v2_frame(b"c", b"3", stamp(1, 3, u64::from(first)));

    let mut ks = fresh_keyspace();
    let err = recover(&fs, &mut ks).expect_err("attestation regression is fail-stop");
    assert!(err.to_string().contains("attestation regressed"), "{err}");
}

#[test]
fn epoch_regression_at_a_frame_boundary_ends_replay_as_stale_residue() {
    // ADR-0031 D5 (as amended 2026-08-21): a durably-whole frame from a
    // discarded life resurfacing exactly at the new life's data end must
    // never replay — its lower epoch ends replay there, and the audit
    // classifies it by epoch as **stale residue**, never a hole: no
    // truncation of this life's data, no attestation check against a
    // discarded life's watermark (a residue frame attesting past the data
    // end used to refuse an honest image), resume at the data end.
    let fs = MemFs::new();
    let mut log = HandLog::new(&fs);
    log.v2_frame(b"live", b"1", stamp(5, 1, 0));
    let residue_at = log.v2_frame(b"ghost", b"stale", stamp(2, 9, 0));
    // A second residue frame attesting the first — past this life's data
    // end — is the discarded life's watermark, not evidence about ours.
    log.v2_frame(b"ghost2", b"stale", stamp(2, 10, u64::from(residue_at)));

    let mut ks = fresh_keyspace();
    let (rotor, stats) = recover(&fs, &mut ks).expect("epoch residue ends replay, never refuses");
    assert_eq!(get(&mut ks, b"live").as_deref(), Some(&b"1"[..]));
    assert_eq!(get(&mut ks, b"ghost"), None, "discarded-life records never replay");
    assert_eq!(stats.epoch_residue_stops, 1);
    assert_eq!(stats.stale_residue_slacks, 1, "the residue is classified by epoch");
    assert_eq!(stats.beyond_frames_discarded, 0, "not a hole: nothing of this life discarded");
    assert_eq!(stats.torn_truncated_at, None, "not a torn tail");
    assert_eq!(rotor.active_written(), residue_at, "resume at this life's data end");
    assert_eq!(rotor.resume_epoch(), 6, "resume tops the live epoch, not just the residue");
}

#[test]
fn stale_residue_beyond_a_gap_is_not_a_hole_when_a_later_life_lies_beyond() {
    // The shape the `m2-mode-transition` sweep found (ADR-0031 D5 as
    // amended, the non-local half): life 1's torn tail at `gap` left a
    // validating life-1 frame beyond a zero gap; recovery truncated the
    // pointer at `gap` (bytes never rewritten); life 2 rotated onto the
    // next segment before writing anything into segment 0 (the ADR-0086
    // D4 class-upgrade rotation), so the residue sealed in. Locally the
    // prefix and the residue share a life; segment 1's epoch-2 frames
    // prove a recovery already resumed past it — replay must continue
    // there instead of refusing "covered data was lost".
    let fs = MemFs::new();
    let mut log = HandLog::new(&fs);
    let gap = {
        log.v2_frame(b"a", b"1", stamp(1, 1, 0));
        log.v2_frame(b"b", b"2", stamp(1, 2, 0));
        log.offset
    };
    // The torn frame (zeros) then the survivor of life 1 beyond it.
    let residue_at = gap + 63;
    log.v2_frame_in(SegmentId(0), residue_at, b"ghost", b"stale", stamp(1, 4, u64::from(gap)));
    // Life 2 resumed at `gap` and wrote segment 1; its frames attest
    // coverage up to segment 1 (past segment 0's data end in LSN order).
    log.prealloc(SegmentId(1));
    let first = Lsn::new(SegmentId(1), 0);
    let len = log.v2_frame_in(SegmentId(1), 0, b"c", b"3", stamp(2, 1, u64::from(gap)));
    let second_covered = first.advance(len).to_u64();
    log.v2_frame_in(SegmentId(1), len, b"d", b"4", stamp(2, 2, second_covered));

    let mut ks = fresh_keyspace();
    let (rotor, stats) = recover(&fs, &mut ks).expect("stale residue never refuses the live log");
    assert_eq!(get(&mut ks, b"a").as_deref(), Some(&b"1"[..]));
    assert_eq!(get(&mut ks, b"b").as_deref(), Some(&b"2"[..]));
    assert_eq!(get(&mut ks, b"ghost"), None, "the discarded life's frame never replays");
    assert_eq!(get(&mut ks, b"c").as_deref(), Some(&b"3"[..]), "life 2 replays");
    assert_eq!(get(&mut ks, b"d").as_deref(), Some(&b"4"[..]));
    assert_eq!(stats.segments, 2);
    assert_eq!(stats.stale_residue_slacks, 1);
    assert_eq!(stats.sealed_slack_remnants, 1, "segment 0's residue is a remnant");
    assert_eq!(stats.beyond_frames_discarded, 0);
    assert_eq!(stats.torn_truncated_at, None);
    assert_eq!(rotor.active_segment(), SegmentId(1));
    assert_eq!(rotor.resume_epoch(), 3);
}

#[test]
fn stale_residue_inside_a_sealed_segment_does_not_stop_the_live_log() {
    // The sibling shape: life 2 wrote one short frame at the resume point
    // and rotated; the discarded life's frame right behind it regresses
    // the epoch mid-segment. Replay ends that segment there (ADR-0031 D5),
    // the audit classifies the residue by epoch, and segment 1 — the live
    // log — replays instead of being written off as residue.
    let fs = MemFs::new();
    let mut log = HandLog::new(&fs);
    log.v2_frame(b"a", b"1", stamp(1, 1, 0));
    let resume = log.offset;
    // Life 2's short frame at the resume point, then life 1's survivor.
    let short = log.v2_frame(b"b", b"2", stamp(2, 1, u64::from(resume)));
    let ghost_at = log.offset;
    log.v2_frame(b"ghost", b"stale", stamp(1, 3, u64::from(short)));
    log.prealloc(SegmentId(1));
    log.v2_frame_in(SegmentId(1), 0, b"c", b"3", stamp(2, 2, u64::from(ghost_at)));

    let mut ks = fresh_keyspace();
    let (rotor, stats) = recover(&fs, &mut ks).expect("the live log replays past the residue");
    assert_eq!(get(&mut ks, b"a").as_deref(), Some(&b"1"[..]));
    assert_eq!(get(&mut ks, b"b").as_deref(), Some(&b"2"[..]));
    assert_eq!(get(&mut ks, b"ghost"), None);
    assert_eq!(get(&mut ks, b"c").as_deref(), Some(&b"3"[..]));
    assert_eq!(stats.epoch_residue_stops, 1);
    assert_eq!(stats.stale_residue_slacks, 1);
    assert_eq!(stats.torn_truncated_at, None);
    assert_eq!(rotor.active_segment(), SegmentId(1));
    assert_eq!(rotor.resume_epoch(), 3);
}

#[test]
fn a_hole_of_the_current_life_with_later_attestation_still_refuses() {
    // The lying-device shape the amendment must keep refusing: life 1
    // lost a covered frame at `gap` (zeros) while its own later frame
    // survived and attests coverage past the gap — same epoch on both
    // sides of the gap, so it is a hole, and the attestation proves the
    // loss (ADR-0031 D4).
    let fs = MemFs::new();
    let mut log = HandLog::new(&fs);
    log.v2_frame(b"a", b"1", stamp(1, 1, 0));
    let gap = log.offset;
    let beyond = gap + 63;
    log.v2_frame_in(SegmentId(0), beyond, b"b", b"2", stamp(1, 3, u64::from(beyond)));

    let mut ks = fresh_keyspace();
    let err = recover(&fs, &mut ks).expect_err("covered data lost is fail-stop");
    assert!(err.to_string().contains("covered data was lost"), "{err}");
}

#[test]
fn stale_trailing_segment_beyond_the_last_data_resumes_at_that_data_end() {
    // A trailing segment whose every frame is discarded-life residue
    // (a resurrected trailing file: unlinks carry no dir-fsync, ADR-0221 D16)
    // behind a live segment of a higher epoch. The live segment's data
    // end is the resume point; the stale file is removed. Found while
    // writing M4.5-S39b (ADR-0090): the resume offset was read from the
    // removed segment — the live segment would have been reopened at
    // offset 0 and its data overwritten.
    let fs = MemFs::new();
    let mut log = HandLog::new(&fs);
    log.v2_frame(b"a", b"1", stamp(3, 1, 0));
    let end = {
        log.v2_frame(b"b", b"2", stamp(3, 2, 0));
        log.offset
    };
    log.prealloc(SegmentId(1));
    log.v2_frame_in(SegmentId(1), 0, b"ghost", b"stale", stamp(1, 7, 0));

    let mut ks = fresh_keyspace();
    let (rotor, stats) = recover(&fs, &mut ks).expect("stale trailing residue never refuses");
    assert_eq!(get(&mut ks, b"a").as_deref(), Some(&b"1"[..]));
    assert_eq!(get(&mut ks, b"b").as_deref(), Some(&b"2"[..]));
    assert_eq!(get(&mut ks, b"ghost"), None);
    assert_eq!(stats.stale_residue_slacks, 1);
    assert_eq!(stats.torn_truncated_at, None, "residue, not a torn tail");
    assert_eq!(stats.torn_segments_removed, 1, "the stale trailing file is removed");
    assert_eq!(rotor.active_segment(), SegmentId(0), "resume in the live segment");
    assert_eq!(rotor.active_written(), end, "at its data end — never offset 0");
    assert_eq!(rotor.resume_epoch(), 4);
}

/// The lift shape of the test above, with the live log's last record a
/// tiered displacement marker and no paired mutation.
fn lifted_log_ending_with(fs: &MemFs, tail: &[RecordView<'_>]) {
    let mut log = HandLog::new(fs);
    let gap = {
        log.v2_frame(b"a", b"1", stamp(1, 1, 0));
        log.v2_frame(b"b", b"2", stamp(1, 2, 0));
        log.offset
    };
    log.v2_frame_in(SegmentId(0), gap + 63, b"ghost", b"stale", stamp(1, 4, u64::from(gap)));
    log.prealloc(SegmentId(1));
    let first = Lsn::new(SegmentId(1), 0);
    let len = log.v2_frame_in(SegmentId(1), 0, b"c", b"3", stamp(2, 1, u64::from(gap)));
    let second_covered = first.advance(len).to_u64();
    log.records_in(SegmentId(1), len, tail, stamp(2, 2, second_covered));
}

/// F-L14-01 (review of 2026-08-30): the end-of-replay checks run once,
/// after the *last* replayed record — which, on a lifted hole, is in the
/// probed-then-replayed segments, not at the hole. A log whose lifted
/// tail ends between a displacement marker and its paired mutation must
/// refuse (ADR-0057 D4); it booted before the fix because the register
/// was audited at the first probe step, while it was still empty.
#[test]
fn a_lifted_hole_replays_before_the_end_of_replay_checks_run() {
    let fs = MemFs::new();
    lifted_log_ending_with(&fs, &[RecordView::ColdDisplace { ns: TIER_NS, old_addr: 4096 }]);
    let mut ks = tiered_keyspace();
    let err = match recover(&fs, &mut ks) {
        Err(err) => err,
        Ok((rotor, stats)) => panic!(
            "booted on a log ending with an unpaired displacement marker: register {} deep, \
             c={:?}, segments {}, stale slacks {}, resume epoch {}",
            ks.displace_register_len(),
            get(&mut ks, b"c"),
            stats.segments,
            stats.stale_residue_slacks,
            rotor.resume_epoch()
        ),
    };
    let text = err.to_string();
    assert!(
        text.contains("1 unpaired displacement marker") && text.contains("ADR-0057 D4"),
        "{text}"
    );
}

/// The control: the same lifted tail with the marker paired in its
/// frame replays and serves — the lift applies tiered records too.
#[test]
fn a_lifted_hole_replays_tiered_pairs_and_serves_them() {
    let fs = MemFs::new();
    lifted_log_ending_with(
        &fs,
        &[
            RecordView::ColdDisplace { ns: TIER_NS, old_addr: 4096 },
            RecordView::StringPostImage { ns: TIER_NS, key: b"t", value: b"paired" },
        ],
    );
    let mut ks = tiered_keyspace();
    let (rotor, stats) = recover(&fs, &mut ks).expect("a paired marker is legal");
    assert_eq!(ks.displace_register_len(), 0, "drained by its paired mutation");
    assert_eq!(get(&mut ks, b"c").as_deref(), Some(&b"3"[..]), "the lifted segment replayed");
    assert_eq!(get(&mut ks, b"ghost"), None);
    let hash = ks.hasher().hash(b"t");
    let table = ks.tiered_store_mut(TIER_NS).expect("tiered");
    assert!(
        matches!(table.lookup(b"t", hash, &[]), inf_store::TieredLookup::Ram(_)),
        "the tiered record of the lifted segment is live"
    );
    assert_eq!(stats.segments, 2);
    assert_eq!(stats.stale_residue_slacks, 1);
    assert_eq!(rotor.resume_epoch(), 3);
}

/// What a boot does with one shape of the segments behind segment 0.
enum Boot {
    /// Opens, serves these keys, and discards that many frames behind the
    /// prefix's end.
    Serves(&'static [u8], u64),
    /// Refuses, and says so.
    Refuses(&'static str),
}

/// A segment's first frame is asked whether it continues the prefix
/// (ADR-0243 D6): over every step of the sequence and the epoch, an empty
/// segment, a recycled one, a torn end and a v1 log. Segment 0 holds `a` and
/// `b`, epoch 2's sequences 1 and 2, but where a row says otherwise.
#[test]
fn a_segments_first_frame_continues_the_prefix_or_is_a_gap() {
    use Boot::{Refuses, Serves};
    const S1: SegmentId = SegmentId(1);
    const S2: SegmentId = SegmentId(2);
    type Build = fn(&mut HandLog);
    let prefix = |log: &mut HandLog| {
        log.v2_frame(b"a", b"1", stamp(2, 1, 0));
        log.v2_frame(b"b", b"2", stamp(2, 2, 0));
    };
    let nothing = |_: &mut HandLog| {};
    let v1 = |log: &mut HandLog| {
        log.v1_frame(b"a", b"1");
        log.v1_frame(b"b", b"2");
    };
    let torn = |log: &mut HandLog| {
        log.v2_frame(b"a", b"1", stamp(2, 1, 0));
        log.v2_frame(b"b", b"2", stamp(2, 2, 0));
        log.poke(log.offset, &[0x99; 16]);
    };
    fn c_at(log: &HandLog, segment: SegmentId, stamp: FrameStamp) -> u32 {
        log.v2_frame_in(segment, 0, b"c", b"3", stamp)
    }
    let rows: &[(&str, Build, Build, Boot)] = &[
        ("a fresh log", nothing, nothing, Serves(b"", 0)),
        ("an empty next segment", prefix, nothing, Serves(b"ab", 0)),
        (
            "a hole's residue a later life resumed ahead of",
            prefix,
            |log| {
                let beyond = log.offset + 63;
                let ghost = stamp(2, 4, u64::from(log.offset));
                log.v2_frame_in(SegmentId(0), beyond, b"d", b"4", ghost);
                c_at(log, S1, stamp(3, 1, 0));
            },
            Serves(b"abc", 0),
        ),
        ("the next sequence", prefix, |log| _ = c_at(log, S1, stamp(2, 3, 0)), Serves(b"abc", 0)),
        ("the last one again", prefix, |log| _ = c_at(log, S1, stamp(2, 2, 0)), Serves(b"ab", 1)),
        ("one missing", prefix, |log| _ = c_at(log, S1, stamp(2, 4, 0)), Serves(b"ab", 1)),
        ("the greatest", prefix, |log| _ = c_at(log, S1, stamp(2, u64::MAX, 0)), Serves(b"ab", 1)),
        ("an epoch below", prefix, |log| _ = c_at(log, S1, stamp(1, 3, 0)), Serves(b"ab", 0)),
        ("a later life", prefix, |log| _ = c_at(log, S1, stamp(3, 1, 0)), Serves(b"abc", 0)),
        ("its first missing", prefix, |log| _ = c_at(log, S1, stamp(3, 2, 0)), Serves(b"ab", 1)),
        (
            "a later life attesting past the prefix's end",
            prefix,
            |log| {
                let covered = Lsn::new(SegmentId(0), log.offset + 1).to_u64();
                c_at(log, S1, stamp(3, 1, covered));
            },
            Refuses("covered data was lost"),
        ),
        (
            "a later life behind a gap, attesting nothing past it",
            prefix,
            |log| {
                c_at(log, S1, stamp(2, 4, 0));
                log.prealloc(S2);
                log.v2_frame_in(S2, 0, b"d", b"4", stamp(3, 1, 0));
            },
            Serves(b"ab", 2),
        ),
        (
            "a later life behind a gap, attesting past it",
            prefix,
            |log| {
                let end = c_at(log, S1, stamp(2, 4, 0));
                log.prealloc(S2);
                log.v2_frame_in(S2, 0, b"d", b"4", stamp(3, 1, Lsn::new(S1, end).to_u64()));
            },
            Refuses("covered data was lost"),
        ),
        (
            "the gap's own segment attesting past it",
            prefix,
            |log| {
                let end = c_at(log, S1, stamp(2, 4, 0));
                let covered = Lsn::new(S1, end).to_u64();
                log.v2_frame_in(S1, end, b"d", b"4", stamp(2, 5, covered));
            },
            Refuses("covered data was lost"),
        ),
        (
            "an empty segment between",
            prefix,
            |log| {
                log.prealloc(S2);
                c_at(log, S2, stamp(2, 3, 0));
            },
            Serves(b"abc", 0),
        ),
        (
            "an empty segment between and one frame missing",
            prefix,
            |log| {
                log.prealloc(S2);
                c_at(log, S2, stamp(2, 4, 0));
            },
            Serves(b"ab", 1),
        ),
        (
            "a gap behind an empty segment, attesting the prefix's end",
            prefix,
            |log| {
                let covered = Lsn::new(SegmentId(0), log.offset).to_u64();
                log.prealloc(S2);
                c_at(log, S2, stamp(2, 4, covered));
            },
            Serves(b"ab", 1),
        ),
        (
            "a gap behind an empty segment, attesting past the prefix's end",
            prefix,
            |log| {
                let covered = Lsn::new(SegmentId(0), log.offset + 1).to_u64();
                log.prealloc(S2);
                c_at(log, S2, stamp(2, 4, covered));
            },
            Refuses("covered data was lost"),
        ),
        (
            // The stamp of a ledger that took an empty segment's start for
            // the end of a byte. The same stamp is true where the segment
            // ahead lost its covered tail, so the opener answers for both.
            "a gap behind an empty segment, attesting that segment's start",
            prefix,
            |log| {
                log.prealloc(S2);
                c_at(log, S2, stamp(2, 4, Lsn::new(S1, 0).to_u64()));
            },
            Refuses("covered data was lost"),
        ),
        (
            "an empty first segment",
            nothing,
            |log| _ = c_at(log, S1, stamp(1, 1, 0)),
            Serves(b"c", 0),
        ),
        (
            "an empty first segment and the second's first missing",
            nothing,
            |log| _ = c_at(log, S1, stamp(1, 2, 0)),
            Serves(b"", 1),
        ),
        (
            "a recycled segment's old frames behind the live ones",
            prefix,
            |log| {
                let end = c_at(log, S1, stamp(2, 3, 0));
                log.foreign_frame_in(S1, end, stamp(1, 7, 0));
                log.prealloc(S2);
                log.v2_frame_in(S2, 0, b"d", b"4", stamp(2, 4, 0));
            },
            Serves(b"abcd", 0),
        ),
        (
            "a frame lost ahead of a recycled segment's old ones",
            prefix,
            |log| {
                let end = c_at(log, S1, stamp(2, 3, 0));
                log.foreign_frame_in(S1, end, stamp(1, 7, 0));
                log.prealloc(S2);
                log.v2_frame_in(S2, 0, b"d", b"4", stamp(2, 5, 0));
            },
            Serves(b"abc", 1),
        ),
        ("a torn last frame", torn, |log| _ = c_at(log, S1, stamp(2, 4, 0)), Serves(b"ab", 1)),
        (
            "bytes behind the last frame, none missing",
            torn,
            |log| _ = c_at(log, S1, stamp(2, 3, 0)),
            Serves(b"abc", 0),
        ),
        (
            "a torn last frame a later life resumed past",
            torn,
            |log| _ = c_at(log, S1, stamp(3, 1, 0)),
            Serves(b"abc", 0),
        ),
        ("a v1 log, then a life", v1, |log| _ = c_at(log, S1, stamp(1, 1, 0)), Serves(b"abc", 0)),
        (
            "a v1 log, its first missing",
            v1,
            |log| _ = c_at(log, S1, stamp(1, 2, 0)),
            Serves(b"ab", 1),
        ),
        (
            "a v1 log over two segments",
            v1,
            |log| _ = log.v1_frame_in(S1, 0, b"c", b"3"),
            Serves(b"abc", 0),
        ),
        (
            "a v1 frame after a v2 one",
            prefix,
            |log| _ = log.v1_frame_in(S1, 0, b"c", b"3"),
            Refuses("format-v1 frame follows a v2 frame"),
        ),
    ];
    for (what, first, rest, want) in rows {
        let fs = MemFs::new();
        let mut log = HandLog::new(&fs);
        first(&mut log);
        log.prealloc(S1);
        rest(&mut log);
        let mut ks = fresh_keyspace();
        let booted = recover(&fs, &mut ks);
        match (booted, want) {
            (Ok((rotor, stats)), Serves(keys, discarded)) => {
                for key in [b'a', b'b', b'c', b'd'] {
                    let there = get(&mut ks, &[key]).is_some();
                    assert_eq!(there, keys.contains(&key), "{what}: {}", char::from(key));
                }
                assert_eq!(get(&mut ks, b"foreign"), None, "{what}");
                assert_eq!(stats.beyond_frames_discarded, *discarded, "{what}");
                // A discarded frame that comes back is of a dead life: no
                // epoch the log held is taken again.
                assert_eq!(rotor.resume_epoch(), log.top_epoch.get() + 1, "{what}");
                if *discarded > 0 && !keys.contains(&b'c') {
                    // The log goes on at the prefix's end, ahead of the gap.
                    assert_eq!(rotor.active_segment(), SegmentId(0), "{what}");
                    assert_eq!(rotor.active_written(), log.offset, "{what}");
                }
            }
            (Err(err), Refuses(why)) => assert!(err.to_string().contains(why), "{what}: {err}"),
            (Ok((_, stats)), Refuses(why)) => panic!("{what}: opened, not {why:?}: {stats:?}"),
            (Err(err), Serves(..)) => panic!("{what}: refused: {err}"),
        }
    }
}

/// The recovery unit's first segment is any life's middle: the checkpoint's
/// floor took what came before it, and its first frame is asked nothing. A
/// frame missing behind it is a gap as anywhere.
#[test]
fn the_unit_first_segment_begins_at_any_sequence() {
    for (missing, keys) in [(false, &b"cd"[..]), (true, b"c")] {
        let fs = MemFs::new();
        let mut log = HandLog::new(&fs);
        log.v2_frame(b"a", b"1", stamp(2, 1, 0));
        log.prealloc(SegmentId(1));
        let records = [
            RecordView::CkptBegin { ns: NS, ckpt_id: 1 },
            RecordView::StringPostImage { ns: NS, key: b"c", value: b"3" },
        ];
        log.records_in(SegmentId(1), 0, &records, stamp(2, 7, 0));
        log.prealloc(SegmentId(2));
        let next = if missing { 9 } else { 8 };
        log.v2_frame_in(SegmentId(2), 0, b"d", b"4", stamp(2, next, 0));
        let begin = Lsn::new(SegmentId(1), FRAME_HEADER_LEN as u32);
        let shard = std::path::Path::new("data/shard-0");
        SyncIckWriter::create(
            fs.clone(),
            &shard.join("ckpt"),
            &cfg().ckpt,
            CELL,
            1,
            begin,
            &[NS.0],
        )
        .and_then(SyncIckWriter::finish)
        .expect("the image");
        let manifest = UnitFixture::new(1, begin, KeyHasher::default().identity());
        write_unit(&fs, shard, &manifest).expect("the manifest");

        let mut ks = fresh_keyspace();
        let (rotor, stats) = recover(&fs, &mut ks).expect("the unit opens");
        for key in [b'a', b'c', b'd'] {
            assert_eq!(get(&mut ks, &[key]).is_some(), keys.contains(&key), "{missing}: {key}");
        }
        assert_eq!(stats.beyond_frames_discarded, u64::from(missing));
        assert_eq!(rotor.active_segment(), SegmentId(if missing { 1 } else { 2 }));
    }
}

/// A kill between two removals of the boot's (ADR-0243 D6): the next one
/// finds a log with no segment missing inside, wherever the kill fell.
#[test]
fn a_kill_inside_the_boots_removals_leaves_a_log_that_opens() {
    let mut partly = 0;
    for ops in 0..200 {
        let fs = MemFs::new();
        let mut log = HandLog::new(&fs);
        log.v2_frame(b"a", b"1", stamp(1, 1, 0));
        let behind = log.offset + 63;
        log.v2_frame_in(SegmentId(0), behind, b"c", b"3", stamp(1, 3, 0));
        for id in [1, 2, 3] {
            log.prealloc(SegmentId(id));
        }
        fs.fail_after_ops(ops);
        let killed = recover(&fs, &mut fresh_keyspace()).is_err();
        fs.clear_op_fault();
        let there = |id| fs.contents(&log.log_dir.join(segment_file_name(SegmentId(id)))).is_some();
        partly += u32::from(killed && [1, 2, 3].map(there).contains(&false));
        let mut ks = fresh_keyspace();
        let (rotor, _) = recover(&fs, &mut ks)
            .unwrap_or_else(|err| panic!("refused after a kill at operation {ops}: {err}"));
        assert_eq!(rotor.active_segment(), SegmentId(0));
        assert_eq!(get(&mut ks, b"a"), Some(b"1".to_vec()));
        if !killed {
            break;
        }
    }
    assert!(partly >= 2, "VACUOUS: {partly} kills between two removals");
}
