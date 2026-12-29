//! A durable write's admission (ADR-0221 D3): the ring's room first, then the
//! log's space, one typed answer every stager matches.
//!
//! What is staged needs a segment before a checkpoint can publish, and only a
//! published checkpoint frees one. So from the MAINTAIN that finds no space
//! for a next segment nothing more is staged but a begin marker whose frame
//! has a segment, and the geometry's row 5 leaves room for what already is
//! and for that marker (`LogGeometry::new`).

use core::cell::Cell;

use super::*;

/// Typed refusal while the log cannot make its next segment: the writer's
/// whole worst case fits the ring, and no frame that would carry it has a
/// segment (ADR-0221 D3).
pub(crate) const LOG_SPACE_ERROR: &str =
    "ERR durable write refused: log storage exhausted (NOSPACE)";

/// What the log answers a stager that asks for its whole worst case: the
/// first arm that holds, in this order.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[must_use]
pub(crate) enum LogAdmission {
    /// Above an empty ring (`StagingRing::max_record_len`): no drain cures
    /// it.
    Oversized,
    /// Above what the staging buffer has left. Every staged frame has a
    /// segment, so its release comes, and the stager asks again.
    Full,
    /// The log cannot make its next segment: truncation ends it, or an
    /// operator.
    NoSpace,
    /// The stager stages now, before anything else does.
    Fits,
}

impl LogAdmission {
    /// The rule: `bytes` against `ring`, then `has_space`, which is asked of
    /// bytes the ring takes alone.
    fn judge(ring: &StagingRing, bytes: usize, has_space: impl FnOnce() -> bool) -> LogAdmission {
        if bytes > ring.max_record_len() as usize {
            LogAdmission::Oversized
        } else if !ring.would_fit(bytes) {
            LogAdmission::Full
        } else if has_space() {
            LogAdmission::Fits
        } else {
            LogAdmission::NoSpace
        }
    }

    /// The marker's rule, `bytes` encoded: the ring's two arms, then whether
    /// the frame that would carry it has a segment.
    fn judge_marker<F: SegmentFs>(
        ring: &StagingRing,
        rotor: &SegmentRotor<F>,
        bytes: usize,
    ) -> LogAdmission {
        // A marker's bytes are the varints of two small ids.
        let marker_len = u32::try_from(bytes).unwrap_or(u32::MAX);
        // Canary: at the exhaustion the marker asks the segment alone.
        if cfg!(inf_canary_ckpt_marker_skips_ring)
            && rotor.space_exhausted()
            && rotor.frame_has_segment(marker_len)
        {
            return LogAdmission::Fits;
        }
        LogAdmission::judge(ring, bytes, || {
            rotor.frame_has_segment(ring.pending_frame_len().saturating_add(marker_len))
        })
    }
}

/// What the last admission let in and is not staged yet. An estimate that
/// does not bound what its command stages is a stop only where the buffer is
/// nearly full; here it is one at the first command that passes it, so every
/// test and every simulated seed judges every estimate it meets. Kept in debug
/// and `test-support` builds alone: a product build reads and writes nothing.
#[derive(Default)]
pub(crate) struct Allowance {
    left: Cell<usize>,
}

impl Allowance {
    const KEPT: bool = cfg!(any(debug_assertions, feature = "test-support"));

    /// A writer may stage `bytes`, whatever the one before it left.
    pub(crate) fn let_in(&self, bytes: usize) {
        if Self::KEPT {
            self.left.set(bytes);
        }
    }

    /// One effect is staged out of what its writer was let in for.
    pub(super) fn take(&self, effect: &MutationEffect<'_>) {
        if Self::KEPT {
            let (bytes, left) = (effect.encoded_len(), self.left.get());
            assert!(bytes <= left, "staged past its admission: {bytes} bytes, {left} let in");
            self.left.set(left - bytes);
        }
    }
}

impl<F: SegmentFs> DurableCell<F> {
    /// The one admission of a durable write whose effects encode to at most
    /// `bytes`. On `Fits` the writer stages in this same poll, so nothing
    /// admitted before the log ran out of space is staged after it. What it
    /// stages past `bytes` ends a debug or test build ([`Allowance`]).
    pub fn admit(&self, bytes: usize) -> LogAdmission {
        let answer = LogAdmission::judge(&self.staging, bytes, || !self.rotor.space_exhausted());
        // The bytes are judged, not the space: a writer the ring takes and
        // the space refuses stages nothing, unless a plant lets it.
        if matches!(answer, LogAdmission::Fits | LogAdmission::NoSpace) {
            self.allowance.let_in(bytes);
        }
        answer
    }

    /// The admission of a checkpoint's begin marker, `bytes` encoded. Past
    /// the exhaustion a marker has the block the geometry keeps, since a
    /// checkpoint is what frees a segment.
    pub fn admit_marker(&self, bytes: usize) -> LogAdmission {
        LogAdmission::judge_marker(&self.staging, &self.rotor, bytes)
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use inf_log::fs::mem::MemFs;
    use inf_log::{LogGeometry, Lsn, SegmentConfig, SegmentId, StagingConfig};

    use super::*;

    const RING_BYTES: u32 = 64 << 10;
    /// What a sealed frame adds to its records: a 40-byte header and a 4-byte
    /// trailer (record format v1).
    const FRAMING_BYTES: usize = 44;

    /// A ring whose staging buffer holds `staged` record bytes.
    fn ring(staged: usize) -> StagingRing {
        let geometry = LogGeometry::with_staging(StagingConfig::with_capacity(RING_BYTES));
        let mut ring = StagingRing::new(geometry.expect("a legal ring"));
        if staged > 0 {
            let value = vec![b'v'; staged];
            let effect = |len: usize| MutationEffect::StringSet {
                ns: NsId(16),
                key: b"k",
                value: &value[..len],
            };
            let len = (0..staged).rev().find(|&len| effect(len).encoded_len() == staged);
            ring.stage(&effect(len.expect("a value of that record"))).expect("an empty ring");
        }
        assert_eq!(ring.staged_bytes() as usize, staged, "the fixture's builder");
        ring
    }

    /// Every crossing of the ring's two bounds, with the space and without:
    /// the ring is judged first, and only what it takes reads the space.
    #[test]
    fn the_first_arm_that_holds_is_the_answer() {
        let empty = RING_BYTES as usize - FRAMING_BYTES;
        for staged in [0, 200, empty - 1, empty] {
            let ring = ring(staged);
            let left = empty - staged;
            let sizes = [0, 1, left.saturating_sub(1), left, left + 1, empty - 1, empty, empty + 1];
            for bytes in sizes.into_iter().chain([u32::MAX as usize, usize::MAX]) {
                for space in [true, false] {
                    let want = match (bytes > empty, bytes > left, space) {
                        (true, _, _) => LogAdmission::Oversized,
                        (false, true, _) => LogAdmission::Full,
                        (false, false, false) => LogAdmission::NoSpace,
                        (false, false, true) => LogAdmission::Fits,
                    };
                    let mut asked = false;
                    let got = LogAdmission::judge(&ring, bytes, || {
                        asked = true;
                        space
                    });
                    assert_eq!(got, want, "{bytes} bytes over {staged} staged, space {space}");
                    assert_eq!(asked, bytes <= left, "the space is asked last: {bytes} bytes");
                }
            }
        }
    }

    /// A packed segment with `left` bytes of room, and no next one.
    fn rotor_with_room(left: u32) -> SegmentRotor<MemFs> {
        let fs = MemFs::new();
        fs.create_dir_all(Path::new("log")).expect("the log directory");
        let staging = StagingConfig::with_capacity(RING_BYTES);
        let segment = SegmentConfig { segment_bytes: 4 * RING_BYTES, ..SegmentConfig::default() };
        let geometry = LogGeometry::new(staging, segment).expect("a legal geometry");
        let rotor = SegmentRotor::create_fresh_deferred(fs, "log".into(), geometry);
        let mut rotor = rotor.expect("a segment");
        while segment.segment_bytes - rotor.append_cursor().offset > left {
            let room = segment.segment_bytes - rotor.append_cursor().offset;
            let frame = (room - left).min(RING_BYTES);
            let slot = rotor.begin_frame(frame, 0).expect("room");
            let _ = rotor.commit_frame_queued(slot);
        }
        assert_eq!(rotor.append_cursor(), Lsn::new(SegmentId(0), segment.segment_bytes - left));
        rotor
    }

    /// The judged frame is the one that would carry the marker, its own bytes
    /// among it: over an empty builder and over a staged record, where the
    /// segment has the frame's bytes less one, its bytes, and one more.
    #[test]
    fn a_markers_own_bytes_are_in_the_judged_frame() {
        let marker = MutationEffect::CkptBegin { ckpt_id: 7 }.encoded_len();
        for staged in [0, 200] {
            let ring = ring(staged);
            let frame = u32::try_from(FRAMING_BYTES + staged + marker).expect("a frame");
            for (left, want) in [
                (frame - 1, LogAdmission::NoSpace),
                (frame, LogAdmission::Fits),
                (frame + 1, LogAdmission::Fits),
            ] {
                let got = LogAdmission::judge_marker(&ring, &rotor_with_room(left), marker);
                assert_eq!(got, want, "{left} bytes left for a frame of {frame}");
            }
        }
    }
}
