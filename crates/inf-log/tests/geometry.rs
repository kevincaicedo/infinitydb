//! The log's geometry (ADR-0191): a staging configuration and a segment
//! configuration are one checked pair, and a segment holds two of the largest frame
//! the ring can seal as it lies on the device — `capacity_bytes` packed under
//! `Buffered`, `align_up(capacity_bytes, 4096)` under `Direct`.
//!
//! Oracle: every refusal is compared with literals derived from the format's
//! constants, never with `max_sealed_frame_bytes`; the bound itself is judged
//! against the writer's own byte count — a real ring seals a frame and the
//! sealed bytes are measured. Canary: `--cfg inf_canary_log_geometry_unchecked`
//! skips the segment row, and the first test reads the missing refusal
//! (`scripts/sim-canaries.sh`).

use std::path::PathBuf;

use inf_log::fs::mem::MemFs;
use inf_log::fs::{SegmentFs, SegmentIoMode};
use inf_log::{
    DEFAULT_MAX_FRAME_LEN, FRAME_ALIGN, FRAME_HEADER_LEN, FRAME_TRAILER_LEN, FrameLayout,
    LogGeometry, LogGeometryError, MIN_FRAME_LEN, MutationEffect, NsId, PoolWaitBound,
    PreallocPolicy, SegmentConfig, SegmentRotor, StagingConfig, StagingRing, least_segment_bytes,
    max_sealed_frame_bytes, max_staging_capacity_bytes,
};

const FRAME_OVERHEAD: u32 = (FRAME_HEADER_LEN + FRAME_TRAILER_LEN) as u32;
const MIB: u32 = 1 << 20;
/// The least legal segment beside a 4 MiB ring: `Buffered`, where nothing
/// waits, and `Direct` under the default quarter wait.
const LEAST_4_MIB: u64 = 8_392_704;
const LEAST_4_MIB_QUARTER: u64 = 11_190_272;
const MODES: [SegmentIoMode; 2] = [SegmentIoMode::Buffered, SegmentIoMode::Direct];
/// The largest `u32` segment size that ends on a block: 4 GiB − 4 KiB.
const TOP_BLOCK: u32 = u32::MAX - (FRAME_ALIGN - 1);

fn staging(capacity_bytes: u32) -> StagingConfig {
    StagingConfig::with_capacity(capacity_bytes)
}

fn segment(segment_bytes: u32, io_mode: SegmentIoMode) -> SegmentConfig {
    SegmentConfig { segment_bytes, io_mode, ..SegmentConfig::DEFAULT }
}

fn layout(io_mode: SegmentIoMode) -> FrameLayout {
    match io_mode {
        SegmentIoMode::Buffered => FrameLayout::Packed,
        SegmentIoMode::Direct => FrameLayout::Aligned,
    }
}

fn judge(capacity_bytes: u32, segment_bytes: u32, io_mode: SegmentIoMode) -> Result<(), String> {
    LogGeometry::new(staging(capacity_bytes), segment(segment_bytes, io_mode))
        .map(|_| ())
        .map_err(|refused| format!("{refused:?}"))
}

fn below(
    segment_bytes: u32,
    least: u64,
    frame: u32,
    capacity: u32,
    io_mode: SegmentIoMode,
) -> String {
    let refused = LogGeometryError::SegmentBelowFrame {
        segment_bytes,
        least_segment_bytes: least,
        frame_bytes: frame,
        capacity_bytes: capacity,
        layout: layout(io_mode),
    };
    format!("{refused:?}")
}

fn unaligned(segment_bytes: u32) -> String {
    format!("{:?}", LogGeometryError::SegmentNotAligned { segment_bytes, align: FRAME_ALIGN })
}

/// The pair the simulator first met — 4 MiB of staging beside 64 KiB
/// segments — booted and served until one LOG step sealed a 68,140-byte
/// frame (40 + 68,096 + 4) the rotor refused. It is refused at construction
/// now, in both modes, with the same numbers (the capacity is a multiple of
/// 4096).
#[test]
fn segment_below_the_largest_frame_is_refused() {
    for (io_mode, least) in MODES.into_iter().zip([LEAST_4_MIB, LEAST_4_MIB_QUARTER]) {
        let refused = LogGeometry::new(StagingConfig::default(), segment(65_536, io_mode))
            .expect_err("expected SegmentBelowFrame: a 64 KiB segment beside 4 MiB of staging");
        assert_eq!(
            refused,
            LogGeometryError::SegmentBelowFrame {
                segment_bytes: 65_536,
                least_segment_bytes: least,
                frame_bytes: 4 * MIB,
                capacity_bytes: 4 * MIB,
                layout: layout(io_mode),
            },
            "{io_mode:?}"
        );
    }
}

/// One row of the least legal segment, stated as a literal: a ring of
/// `capacity` beside segments of `io_mode` under a pool wait of `prealloc`.
struct Least {
    capacity: u32,
    io_mode: SegmentIoMode,
    prealloc: PreallocPolicy,
    frame: u32,
    least: u32,
}

/// Every policy and mode at the capacity's edges. `2·F + 4096` where nothing
/// waits; under `Direct` the least multiple of 4096 whose rest, less a
/// quarter or an eighth, still holds that.
fn least_rows() -> Vec<Least> {
    let quarter = PreallocPolicy::WaitForPool { bound: PoolWaitBound::Quarter };
    let eighth = PreallocPolicy::WaitForPool { bound: PoolWaitBound::Eighth };
    let off = PreallocPolicy::Immediate;
    let (packed, direct) = (SegmentIoMode::Buffered, SegmentIoMode::Direct);
    [
        (48, packed, quarter, 48, 4_192),
        (48, direct, off, 4_096, 12_288),
        (48, direct, eighth, 4_096, 16_384),
        (48, direct, quarter, 4_096, 16_384),
        (4_097, packed, off, 4_097, 12_290),
        (4_097, direct, off, 8_192, 20_480),
        (4 * MIB, packed, quarter, 4 * MIB, 8_392_704),
        (4 * MIB, direct, off, 4 * MIB, 8_392_704),
        (4 * MIB, direct, eighth, 4 * MIB, 9_592_832),
        (4 * MIB, direct, quarter, 4 * MIB, 11_190_272),
        (64 * MIB, packed, quarter, 64 * MIB, 134_221_824),
        (64 * MIB, direct, eighth, 64 * MIB, 153_399_296),
        (64 * MIB, direct, quarter, 64 * MIB, 178_962_432),
    ]
    .into_iter()
    .map(|(capacity, io_mode, prealloc, frame, least)| Least {
        capacity,
        io_mode,
        prealloc,
        frame,
        least,
    })
    .collect()
}

/// The row at its limit: 0, one unit, the least less one unit (a block under
/// `Direct`, where an unaligned value is row 4's), the least and one more.
/// Every refusal names the least, and the two functions that solve the row
/// agree with the literals.
#[test]
fn the_least_legal_segment_holds_and_one_unit_less_is_refused() {
    for Least { capacity, io_mode, prealloc, frame, least } in least_rows() {
        let at = |segment_bytes| SegmentConfig { prealloc, ..segment(segment_bytes, io_mode) };
        let judge = |segment_bytes| {
            LogGeometry::new(staging(capacity), at(segment_bytes))
                .map(|_| ())
                .map_err(|refused| format!("{refused:?}"))
        };
        let unit = match io_mode {
            SegmentIoMode::Buffered => 1,
            SegmentIoMode::Direct => FRAME_ALIGN,
        };
        for short in [0, unit, least - unit] {
            let refused = below(short, u64::from(least), frame, capacity, io_mode);
            assert_eq!(judge(short), Err(refused), "{capacity} {io_mode:?} {prealloc}");
        }
        for enough in [least, least + unit, TOP_BLOCK] {
            assert_eq!(judge(enough), Ok(()), "{capacity} {io_mode:?} {prealloc} {enough}");
        }
        assert_eq!(least_segment_bytes(staging(capacity), at(0)), u64::from(least));
        assert!(max_staging_capacity_bytes(at(least)) >= capacity, "{capacity} {io_mode:?}");
        assert!(max_staging_capacity_bytes(at(least - unit)) < capacity, "{capacity} {io_mode:?}");
    }
}

/// One unaligned pair, two answers: 4,193 bytes hold two packed 48-byte
/// frames and a block, and are no `Direct` segment at all.
#[test]
fn the_two_modes_part_at_one_unaligned_pair() {
    assert_eq!(judge(48, 4_193, SegmentIoMode::Buffered), Ok(()));
    assert_eq!(judge(48, 4_193, SegmentIoMode::Direct), Err(unaligned(4_193)));
}

/// The staging edges: 0 and 47 below one minimal frame, 48 and 64 MiB legal,
/// one past the decoder bound and the integer maximum above it — the
/// maximum meets row 2 before the aligned length could saturate.
#[test]
fn the_staging_edges_are_rows_one_and_two() {
    let min = |capacity_bytes| {
        format!("{:?}", LogGeometryError::StagingBelowMinimalFrame { capacity_bytes, min: 48 })
    };
    let max = |capacity_bytes| {
        let refused = LogGeometryError::StagingAboveDecoderBound {
            capacity_bytes,
            max: DEFAULT_MAX_FRAME_LEN,
        };
        format!("{refused:?}")
    };
    assert_eq!(MIN_FRAME_LEN, 48);
    assert_eq!(DEFAULT_MAX_FRAME_LEN, 64 * MIB);
    for io_mode in MODES {
        assert_eq!(judge(0, 64 * MIB, io_mode), Err(min(0)));
        assert_eq!(judge(47, 64 * MIB, io_mode), Err(min(47)));
        assert_eq!(judge(64 * MIB + 1, TOP_BLOCK, io_mode), Err(max(64 * MIB + 1)));
        assert_eq!(judge(u32::MAX, TOP_BLOCK, io_mode), Err(max(u32::MAX)));
        assert_eq!(judge(64 * MIB, 256 * MIB, io_mode), Ok(()));
    }
    assert_eq!(judge(48, 4_192, SegmentIoMode::Buffered), Ok(()));
    assert_eq!(judge(48, 16_384, SegmentIoMode::Direct), Ok(()));
}

/// The depth edges: 0 and 9 and 255 are outside `1..=8`.
#[test]
fn the_depth_edges_are_row_three() {
    for (frames_in_flight, legal) in [(0, false), (1, true), (8, true), (9, false), (255, false)] {
        let cfg = StagingConfig { capacity_bytes: 4 * MIB, frames_in_flight };
        let judged = LogGeometry::new(cfg, SegmentConfig::DEFAULT);
        if legal {
            assert!(judged.is_ok(), "{frames_in_flight}: {judged:?}");
        } else {
            let refused = judged.expect_err("outside 1..=8");
            assert_eq!(
                refused,
                LogGeometryError::FramesInFlightOutOfRange { frames_in_flight, max: 8 }
            );
        }
    }
}

/// Alignment binds `Direct` only: at 48 bytes of staging every value holds
/// the packed frame, and only multiples of 4096 are `Direct` segments; at
/// 4 MiB of staging the aligned values below the floor meet row 5.
#[test]
fn alignment_is_row_four_under_direct_alone() {
    for segment_bytes in [16_383, 16_384, 20_479, 20_480] {
        assert_eq!(judge(48, segment_bytes, SegmentIoMode::Buffered), Ok(()));
        let direct = judge(48, segment_bytes, SegmentIoMode::Direct);
        if segment_bytes % 4096 == 0 {
            assert_eq!(direct, Ok(()));
        } else {
            assert_eq!(direct, Err(unaligned(segment_bytes)));
        }
        assert_eq!(
            judge(4 * MIB, segment_bytes, SegmentIoMode::Buffered),
            Err(below(segment_bytes, LEAST_4_MIB, 4 * MIB, 4 * MIB, SegmentIoMode::Buffered))
        );
        let direct = judge(4 * MIB, segment_bytes, SegmentIoMode::Direct);
        if segment_bytes % 4096 == 0 {
            let least = LEAST_4_MIB_QUARTER;
            let refused = below(segment_bytes, least, 4 * MIB, 4 * MIB, SegmentIoMode::Direct);
            assert_eq!(direct, Err(refused));
        } else {
            assert_eq!(direct, Err(unaligned(segment_bytes)));
        }
    }
}

/// Stages `bytes` of records into `ring` in one step: deletes whose key
/// lengths sum the records to exactly `bytes` (each at least the 4-byte
/// minimal record).
fn stage_exactly(ring: &mut StagingRing, bytes: u32) {
    let key = vec![0x5A; 8 << 10];
    let encoded =
        |len: usize| MutationEffect::Delete { ns: NsId(0), key: &key[..len] }.encoded_len();
    let mut left = bytes as usize;
    while left > 0 {
        let piece = if left > (8 << 10) + 256 {
            8 << 10
        } else if left > 128 {
            left - 64
        } else {
            left
        };
        let mut len = piece.min(key.len());
        while encoded(len) > piece {
            len -= 1;
        }
        let effect = MutationEffect::Delete { ns: NsId(0), key: &key[..len] };
        ring.stage(&effect).expect("the ring has room for the frame's records");
        left -= effect.encoded_len();
    }
    assert_eq!(ring.pending_frame_len(), FRAME_OVERHEAD + bytes, "the records sum exactly");
}

/// I4: the bound is the writer's. For every capacity edge and each mode, a
/// real ring seals a frame of exactly its capacity (`C − 44` bytes of
/// records) and a frame of one minimal record; laid out under the mode's
/// layout, each frame's sealed bytes are at most `max_sealed_frame_bytes`,
/// and the full frame meets it exactly.
#[test]
fn a_sealed_frame_never_passes_the_largest_sealable_frame() {
    let edges = [48, 49, 4095, 4096, 4097, 64 << 10, 4 * MIB, 64 * MIB];
    for capacity in edges {
        for io_mode in MODES {
            let geometry = LogGeometry::with_staging(staging(capacity)).expect("a legal capacity");
            let bound = max_sealed_frame_bytes(geometry.staging(), io_mode);
            for records in [capacity - FRAME_OVERHEAD, 4] {
                let mut ring = StagingRing::new(geometry);
                stage_exactly(&mut ring, records);
                let lease =
                    ring.seal(inf_log::Lsn::new(inf_log::SegmentId(0), 40), 0, layout(io_mode));
                let sealed = ring.leased_frame(&lease).len() as u32;
                assert_eq!(sealed, layout(io_mode).padded_len(FRAME_OVERHEAD + records));
                assert!(sealed <= bound, "{capacity} {io_mode:?}: {sealed} > {bound}");
                if records == capacity - FRAME_OVERHEAD {
                    assert_eq!(
                        sealed, bound,
                        "{capacity} {io_mode:?}: the full frame is the bound"
                    );
                }
                ring.release(lease);
            }
        }
    }
}

/// What the least legal segment leaves, on a real ring and rotor: past the
/// wait's bound and one full frame, a second full frame is reserved without
/// rotation, and a block is left for a marker's frame.
#[test]
fn the_least_segment_takes_the_wait_two_full_frames_and_a_block() {
    for Least { capacity, io_mode, prealloc, frame, least } in least_rows() {
        let segment = SegmentConfig { prealloc, ..segment(least, io_mode) };
        let geometry = LogGeometry::new(staging(capacity), segment).expect("the least is legal");
        let fs = MemFs::new();
        let dir = PathBuf::from("log");
        fs.create_dir_all(&dir).expect("dir");
        let mut rotor = SegmentRotor::create_fresh(fs, dir, geometry).expect("fresh");
        let mut ring = StagingRing::new(geometry);
        let mut full_frame = |rotor: &mut SegmentRotor<MemFs>| {
            stage_exactly(&mut ring, capacity - FRAME_OVERHEAD);
            let lease = ring.flush_into(rotor, 0).expect("flush").expect("one frame");
            assert_eq!(lease.frame_len(), frame, "{capacity} {io_mode:?}");
            ring.release(lease);
        };
        // The wait's last byte is written by a frame that starts inside it.
        while rotor.active_written() < segment.pool_wait_bytes() {
            full_frame(&mut rotor);
        }
        full_frame(&mut rotor);
        if segment.pool_wait_bytes() == 0 {
            full_frame(&mut rotor);
        }
        assert_eq!(rotor.stats().rotations, 0, "{capacity} {io_mode:?} {prealloc}");
        let left = least - rotor.active_written();
        assert!(left >= FRAME_ALIGN, "{capacity} {io_mode:?} {prealloc}: {left} left");
    }
}

/// The pool wait's bound, every condition that makes it zero taken alone: a
/// wait needs `Direct`, a recycle slot, size sealing and the policy, and its
/// length is the policy's fraction of the segment.
#[test]
fn the_pool_wait_is_zero_wherever_the_rotor_cannot_wait() {
    let waits = SegmentConfig {
        segment_bytes: 10 * MIB,
        io_mode: SegmentIoMode::Direct,
        recycle_slots: 1,
        prealloc: PreallocPolicy::WaitForPool { bound: PoolWaitBound::Quarter },
        ..SegmentConfig::DEFAULT
    };
    let eighth = PreallocPolicy::WaitForPool { bound: PoolWaitBound::Eighth };
    let rows = [
        (waits, 5 * MIB / 2),
        (SegmentConfig { prealloc: eighth, ..waits }, 5 * MIB / 4),
        (SegmentConfig { prealloc: PreallocPolicy::Immediate, ..waits }, 0),
        (SegmentConfig { recycle_slots: 0, ..waits }, 0),
        (SegmentConfig { io_mode: SegmentIoMode::Buffered, ..waits }, 0),
        (SegmentConfig { seal_after_ms: Some(1), ..waits }, 0),
        (SegmentConfig { segment_bytes: 0, ..waits }, 0),
    ];
    for (config, want) in rows {
        assert_eq!(config.pool_wait_bytes(), want, "{config:?}");
    }
}
