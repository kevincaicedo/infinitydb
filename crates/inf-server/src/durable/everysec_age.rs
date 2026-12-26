//! How long the cell's oldest uncovered `everysec` write has stood
//! (ADR-0263 D3).
//!
//! A write is answered when it is applied, and no flush covers it until the
//! fsync watermark passes its frame. The **mark** of that span is the loop
//! clock of the LOG step that follows the staging, which is the reading the
//! staging step itself had: an iteration runs under one. The builder holds
//! the mark of the records no frame has, a sealed frame's ack point takes
//! it, two merged points keep the older, and it leaves with its point when
//! the watermark passes. A record of the engine's own sets one as a write
//! does, and what an earlier life left uncovered sets none.
//!
//! No write pays for it: a LOG step reads the ledger's bit once.

use inf_foundation::time::Nanos;

/// A cell's `everysec` age as its slot of the node's board says it: the
/// instant, because each cell's clock has an origin of its own and a cell
/// that stands still must show an age that grows.
#[derive(Copy, Clone, PartialEq, Eq, Debug, Default)]
pub(crate) struct EverysecMark {
    /// The loop clock when the oldest uncovered `everysec` record was
    /// staged; `None` with none uncovered.
    pub(crate) oldest: Option<Nanos>,
    /// The greatest age a covered one had, in milliseconds.
    pub(crate) age_ms_max: u64,
}

/// The marks of one cell but those in its ack map.
#[derive(Debug, Default)]
pub(super) struct EverysecAge {
    /// The mark of the staged records no frame holds.
    builder: Option<Nanos>,
    /// The cell's oldest, derived: the first mark of the ack map, whose
    /// points' marks never fall from front to back, else the builder's.
    /// Written where either changes, so no step scans the map to read it.
    mark: EverysecMark,
    /// The board has not the mark as it stands: set where the mark is
    /// written, so a step that wrote none asks one flag.
    unsaid: bool,
}

impl EverysecAge {
    /// The builder holds an `everysec` record: its first sight sets the mark.
    pub(super) fn note_unqueued(&mut self, now: Nanos) {
        if self.builder.is_none() {
            self.builder = Some(now);
            if self.mark.oldest.is_none() {
                self.mark.oldest = self.builder;
                self.unsaid = true;
            }
        }
    }

    /// The builder's mark goes with the frame that seals its records, into
    /// that frame's ack point.
    pub(super) fn take_builder(&mut self) -> Option<Nanos> {
        self.builder.take()
    }

    /// The watermark passed a point marked `since`.
    pub(super) fn note_covered(&mut self, since: Nanos, now: Nanos) {
        // Whole milliseconds of the loop clock, as `INFO` reads the age: the
        // maximum is never under an age this cell showed.
        let age_ms = now.as_millis().saturating_sub(since.as_millis());
        self.mark.age_ms_max = self.mark.age_ms_max.max(age_ms);
    }

    /// Marked points left the map, whose first mark is now `in_map`.
    pub(super) fn settle(&mut self, in_map: Option<Nanos>) {
        self.mark.oldest = in_map.or(self.builder);
        self.unsaid = true;
    }

    /// The mark, once, when it was written since the board had it.
    pub(super) fn take_unpublished(&mut self) -> Option<EverysecMark> {
        // Canary: a mark is said when it is set and not when it clears, so the
        // node's age grows on over a cell that owes nothing.
        #[cfg(inf_canary_everysec_age_unpublished)]
        if self.mark.oldest.is_none() {
            return None;
        }
        std::mem::take(&mut self.unsaid).then_some(self.mark)
    }
}

/// The mark of two merged ack points: the older, since the later point now
/// stands for both frames' records. The clock never steps back, so that is
/// the earlier point's where it has one.
pub(super) fn older(earlier: Option<Nanos>, later: Option<Nanos>) -> Option<Nanos> {
    // Canary: the later point's own mark stays, the rule its seq follows.
    #[cfg(inf_canary_ack_merge_keeps_later)]
    {
        let _ = earlier;
        later
    }
    #[cfg(not(inf_canary_ack_merge_keeps_later))]
    earlier.or(later)
}

#[cfg(test)]
mod tests {
    use inf_foundation::CellId;
    use inf_foundation::bounded::{CapCensus, CappedDeque, Reserve, Reserved};
    use inf_foundation::rng::{Entropy, SplitMix64};
    use inf_log::{Lsn, SegmentId};

    use super::super::{AckPoint, coalesce_ack_map, retire_ack_points};
    use super::*;
    use crate::limits::ACK_MAP;

    /// Frames in flight and barriers unfolded in the model, whose sum and one
    /// more the ack map's cap admits.
    const FRAMES_MAX: usize = 16;
    const BARRIERS_MAX: usize = 8;

    fn lsn(offset: u32) -> Lsn {
        Lsn::new(SegmentId(1), offset)
    }

    /// One frame as the list that never merges keeps it.
    struct Frame {
        end: u32,
        seq: u64,
        since: Option<Nanos>,
    }

    /// The cell under test beside the list. The barriers stand in both: each
    /// covers the bytes up to its end, in the order they were sent.
    struct Run {
        map: CappedDeque<AckPoint, Reserve>,
        age: EverysecAge,
        /// The mark as the board has it.
        board: EverysecMark,
        frames: Vec<Frame>,
        builder: Option<Nanos>,
        age_ms_max: u64,
        now: Nanos,
        queued: u32,
        written: u32,
        barriers: Vec<u32>,
        seq: u64,
        /// Merges that dropped a point whose mark the later one lacks.
        carried: u32,
        /// Folds that passed more than one point.
        folded_together: u32,
    }

    impl Run {
        fn new(census: &std::rc::Rc<CapCensus>) -> Run {
            Run {
                map: CappedDeque::new(ACK_MAP, census).expect("built"),
                age: EverysecAge::default(),
                board: EverysecMark::default(),
                frames: Vec::new(),
                builder: None,
                age_ms_max: 0,
                now: Nanos::from_micros(1),
                queued: 0,
                written: 0,
                barriers: Vec::new(),
                seq: 0,
                carried: 0,
                folded_together: 0,
            }
        }

        /// The LOG step over a builder that holds an `everysec` record or none.
        fn log_step(&mut self, everysec: bool, seals: bool) {
            if everysec || self.builder.is_some() {
                self.builder = self.builder.or(Some(self.now));
                self.age.note_unqueued(self.now);
            }
            let unwritten = self.map.iter().filter(|point| point.end > lsn(self.written)).count();
            if !seals || unwritten == FRAMES_MAX {
                return;
            }
            self.queued += 64;
            self.seq += 1;
            let since = self.age.take_builder();
            let Reserved::Slot(slot) = self.map.reserve() else { panic!("room") };
            slot.publish(AckPoint { end: lsn(self.queued), seq: self.seq, since });
            let since = self.builder.take();
            self.frames.push(Frame { end: self.queued, seq: self.seq, since });
        }

        /// Frame writes land, and the map merges over the written prefix.
        fn land(&mut self, frames: u32) {
            self.written = self.queued.min(self.written + 64 * frames);
            let marks = |map: &CappedDeque<AckPoint, Reserve>| {
                map.iter().filter(|point| point.since.is_some()).count()
            };
            let (points, marked) = (self.map.len(), marks(&self.map));
            let barriers = &self.barriers;
            coalesce_ack_map(&mut self.map, lsn(self.written), |lo, hi| {
                barriers.iter().any(|&end| lo <= lsn(end) && lsn(end) < hi)
            });
            self.carried += u32::from(self.map.len() < points && marks(&self.map) < marked);
        }

        /// A barrier over the written prefix is sent.
        fn send_barrier(&mut self) {
            if self.barriers.len() < BARRIERS_MAX && self.written > 0 {
                self.barriers.push(self.written);
            }
        }

        /// The `returned` oldest barriers are done, by one fold: where the
        /// first ended last, the watermark passes several points at once.
        fn fold(&mut self, returned: usize) {
            let returned = self.barriers.len().min(returned);
            let Some(end) = self.barriers.drain(..returned).next_back() else { return };
            let points = self.map.len();
            let covered = retire_ack_points(&mut self.map, lsn(end), self.now, &mut self.age);
            self.folded_together += u32::from(self.map.len() + 1 < points);
            let mut last = None;
            self.frames.retain(|frame| {
                if frame.end > end {
                    return true;
                }
                last = Some(frame.seq);
                if let Some(since) = frame.since {
                    let age_ms = self.now.as_millis() - since.as_millis();
                    self.age_ms_max = self.age_ms_max.max(age_ms);
                }
                false
            });
            assert_eq!(covered, last, "the last seq covered");
        }

        fn check(&mut self, at: &str) {
            let oldest = self.frames.iter().filter_map(|frame| frame.since).chain(self.builder);
            let want = EverysecMark { oldest: oldest.min(), age_ms_max: self.age_ms_max };
            assert_eq!(self.age.mark, want, "everysec-mark-lost: {at}");
            self.board = self.age.take_unpublished().unwrap_or(self.board);
            assert_eq!(self.board, want, "everysec-mark-unsaid: {at}");
        }
    }

    /// Whatever merges and folds a run draws, the cell's oldest mark and its
    /// greatest age are those of a list that keeps every frame: a merged
    /// point never says a younger record than one it stands for, so a cut can
    /// take no write older than the age shown. The board is told each change,
    /// one mark after another too.
    #[test]
    fn a_merged_point_keeps_the_oldest_mark_it_stands_for() {
        let (census, serve_mark) = CapCensus::new(CellId(0));
        serve_mark.take();
        let (mut carried, mut folded_together) = (0, 0);
        for seed in 0..64 {
            let mut rng = SplitMix64::new(seed);
            let mut run = Run::new(&census);
            for step in 0..2_000 {
                run.now = run.now + Nanos::from_micros(rng.next_u64() % 40_000);
                match rng.next_u64() % 8 {
                    0..=3 => {
                        let draw = rng.next_u64();
                        run.log_step(draw & 1 == 0, draw & 6 != 0);
                    }
                    4 | 5 => run.land(1 + (rng.next_u64() % 4) as u32),
                    6 => run.send_barrier(),
                    _ => run.fold(1 + (rng.next_u64() % 3) as usize),
                }
                run.check(&format!("seed {seed} step {step}"));
            }
            carried += run.carried;
            folded_together += run.folded_together;
        }
        assert!(carried > 1_000, "merges of two marks reached: {carried}");
        assert!(folded_together > 1_000, "folds of several points reached: {folded_together}");
    }

    /// The board is told once a change, a mark cleared and a maximum raised
    /// included, and nothing between.
    #[test]
    fn a_mark_is_published_when_it_changes_and_not_again() {
        let ms = Nanos::from_millis;
        let mut age = EverysecAge::default();
        assert_eq!(age.take_unpublished(), None, "nothing staged, nothing to say");
        age.note_unqueued(ms(5));
        let staged = EverysecMark { oldest: Some(ms(5)), age_ms_max: 0 };
        assert_eq!(age.take_unpublished(), Some(staged));
        age.note_unqueued(ms(7));
        assert_eq!(age.take_unpublished(), None, "the builder's first mark stands");
        let since = age.take_builder();
        assert_eq!(age.take_unpublished(), None, "the frame has it: the cell's oldest is the same");
        age.note_covered(since.expect("a mark"), ms(25));
        age.settle(None);
        assert_eq!(age.take_unpublished(), Some(EverysecMark { oldest: None, age_ms_max: 20 }));
        assert_eq!(age.take_unpublished(), None);
    }
}
