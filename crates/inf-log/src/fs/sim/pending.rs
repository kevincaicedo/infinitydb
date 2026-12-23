//! What a file of the simulated disk has not yet had made durable: its
//! effects in issue order, the point of that order a barrier covers, and what
//! a barrier or a power cut makes of them (ADR-0253 D1, D2).
//!
//! A barrier covers the effects issued before it was sent. A write that lands
//! while the barrier is at the device stays volatile until another barrier:
//! `fsync(2)` promises the data modified when it is called, and
//! `io_uring_enter(2)` promises nothing of a write not completed by then.

use inf_foundation::rng::{Entropy, SplitMix64};

use super::{Inode, SectorMap, note_copied};

/// A point in the disk's issue order, taken when a barrier is sent: the
/// barrier covers the effects issued before it and no later one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct SyncMark(pub(super) u64);

impl SyncMark {
    /// Whether an effect issued as the disk's `issued`th stood at the mark.
    pub(super) fn covers(self, issued: u64) -> bool {
        issued < self.0
    }
}

/// One effect on a file no barrier has committed.
#[derive(Clone, Debug)]
enum Effect {
    /// Bytes in the page cache.
    Write { offset: u64, data: Vec<u8> },
    /// A length with no bytes behind it: an unsynced create's, or that of a
    /// write a failed barrier marked clean, whose bytes no barrier writes.
    /// Its mapping is never committed, and no cut keeps it (ADR-0119 A2).
    Extend { end: u64 },
    /// `ftruncate`: the length in the journal, not yet committed.
    Truncate { len: u64 },
    /// A write-through made while a truncate waits: durable at once, and put
    /// again over that truncate where a barrier or a cut commits it.
    Through { offset: u64, data: Vec<u8> },
}

#[derive(Clone, Debug)]
struct Uncommitted {
    issued: u64,
    effect: Effect,
}

/// A file's uncommitted effects, in issue order.
#[derive(Clone, Debug, Default)]
pub(super) struct Pending {
    effects: Vec<Uncommitted>,
}

impl Pending {
    fn push(&mut self, issued: u64, effect: Effect) {
        debug_assert!(self.effects.last().is_none_or(|last| last.issued <= issued), "issue order");
        self.effects.push(Uncommitted { issued, effect });
    }

    /// A length set with no barrier at a create.
    pub(super) fn extend(&mut self, issued: u64, end: u64) {
        self.push(issued, Effect::Extend { end });
    }

    pub(super) fn truncate(&mut self, issued: u64, len: u64) {
        self.push(issued, Effect::Truncate { len });
    }

    pub(super) fn write(&mut self, issued: u64, offset: u64, data: Vec<u8>) {
        self.push(issued, Effect::Write { offset, data });
    }

    pub(super) fn through(&mut self, issued: u64, offset: u64, data: Vec<u8>) {
        self.push(issued, Effect::Through { offset, data });
    }

    /// Whether a truncate waits for a barrier.
    pub(super) fn truncated(&self) -> bool {
        self.effects.iter().any(|held| matches!(held.effect, Effect::Truncate { .. }))
    }

    /// The span from the first volatile byte to the last, `None` when every
    /// byte written is durable.
    pub(super) fn volatile_span(&self) -> Option<(u64, u64)> {
        let spans = self.effects.iter().filter_map(|held| match &held.effect {
            Effect::Write { offset, data } => Some((*offset, offset + data.len() as u64)),
            Effect::Extend { .. } | Effect::Truncate { .. } | Effect::Through { .. } => None,
        });
        spans.reduce(|hull, span| (hull.0.min(span.0), hull.1.max(span.1)))
    }

    /// A failed barrier sent at `mark` marked its writes clean
    /// ([`DeviceFault::SyncEioClean`](super::DeviceFault::SyncEioClean)): no
    /// later barrier writes them, and the length they gave the file stands.
    pub(super) fn mark_clean(&mut self, mark: SyncMark) {
        for held in self.effects.iter_mut().take_while(|held| mark.covers(held.issued)) {
            if let Effect::Write { offset, data } = &held.effect {
                held.effect = Effect::Extend { end: offset + data.len() as u64 };
            }
        }
    }

    /// Drops `[offset, end)` of every write held: newer bytes are durable
    /// there, and a superseded cached write cannot land over them later. The
    /// pieces beside the range stay.
    pub(super) fn supersede(&mut self, offset: u64, end: u64) {
        let earlier = std::mem::take(&mut self.effects);
        for held in earlier {
            let Effect::Write { offset: from, data } = &held.effect else {
                self.effects.push(held);
                continue;
            };
            let (from, to) = (*from, from + data.len() as u64);
            if to <= offset || from >= end {
                self.effects.push(held);
                continue;
            }
            if from < offset {
                self.write(held.issued, from, data[..(offset - from) as usize].to_vec());
            }
            if to > end {
                self.write(held.issued, end, data[(end - from) as usize..].to_vec());
            }
        }
    }
}

/// The durable half of a file: its bytes and length, and the sectors whose
/// mapping survives a cut (ADR-0253 D1).
struct Medium<'a> {
    bytes: &'a mut Vec<u8>,
    committed: &'a mut SectorMap,
    sector: u64,
}

impl Medium<'_> {
    fn write(&mut self, offset: u64, data: &[u8]) {
        let from = usize::try_from(offset).expect("offset fits usize");
        let to = from + data.len();
        if to > self.bytes.len() {
            self.bytes.resize(to, 0);
        }
        self.bytes[from..to].copy_from_slice(data);
        let end = offset + data.len() as u64;
        // The gap a longer file opened stays a hole.
        self.committed.set_range(offset / self.sector, end.div_ceil(self.sector));
    }

    fn truncate(&mut self, len: u64) {
        self.bytes.resize(usize::try_from(len).expect("length fits usize"), 0);
        self.committed.truncate(len.div_ceil(self.sector));
    }
}

impl Inode {
    /// A write-through, the `RWF_DSYNC` of the drivers: at its completion its
    /// bytes are durable with their own mapping and the length that reaches
    /// them, over a hole as over a block a barrier committed, and nothing
    /// beside them is (ADR-0253 D3).
    pub(super) fn write_through(&mut self, issued: u64, offset: u64, data: &[u8]) {
        // Planted: it takes the file's other volatile writes with it.
        #[cfg(inf_canary_through_takes_neighbour)]
        self.sync(SyncMark(issued));
        let end = offset + data.len() as u64;
        self.show(offset, data);
        // On media these are the range's newest bytes: no earlier cached
        // write lands over them.
        self.pending.supersede(offset, end);
        let behind_a_truncate = self.pending.truncated();
        let (mut medium, pending) = self.medium();
        medium.write(offset, data);
        if behind_a_truncate {
            pending.through(issued, offset, data.to_vec());
        }
    }

    /// The file's durable half beside its uncommitted effects.
    fn medium(&mut self) -> (Medium<'_>, &mut Pending) {
        let medium = Medium {
            bytes: &mut self.durable,
            committed: &mut self.committed,
            sector: self.sector,
        };
        (medium, &mut self.pending)
    }

    /// The end of a barrier sent at `mark`: the effects that stood then
    /// (data, length and mapping) replay onto the durable half in issue
    /// order, and what was issued since stays volatile. O(bytes committed).
    pub(super) fn sync(&mut self, mark: SyncMark) {
        let (mut medium, pending) = self.medium();
        let covered = pending.effects.partition_point(|held| mark.covers(held.issued));
        for held in pending.effects.drain(..covered) {
            match held.effect {
                Effect::Write { offset, data } => {
                    note_copied(data.len());
                    medium.write(offset, &data);
                }
                Effect::Extend { end } => {
                    let end = usize::try_from(end).expect("length fits usize");
                    if end > medium.bytes.len() {
                        medium.bytes.resize(end, 0);
                    }
                }
                Effect::Truncate { len } => medium.truncate(len),
                Effect::Through { offset, data } => medium.write(offset, &data),
            }
        }
        // A truncate of the barrier's was issued before these bytes.
        for held in &pending.effects {
            if let Effect::Through { offset, data } = &held.effect {
                medium.write(*offset, data);
            }
        }
        if !pending.truncated() {
            pending.effects.retain(|held| !matches!(held.effect, Effect::Through { .. }));
        }
    }

    /// The power cut: a seeded prefix of the truncates survives, as the
    /// journal's order leaves them, each write-through made since on top; the
    /// writes land in a seeded permutation, a survival coin per sector, none
    /// past a surviving truncate issued after it.
    pub(super) fn cut(&mut self, rng: &mut SplitMix64) {
        let effects = std::mem::take(&mut self.pending.effects);
        let mut writes: Vec<(usize, u64, &[u8])> = Vec::new();
        let mut truncates: Vec<(usize, u64)> = Vec::new();
        for (at, held) in effects.iter().enumerate() {
            match &held.effect {
                Effect::Write { offset, data } => writes.push((at, *offset, data)),
                Effect::Truncate { len } => truncates.push((at, *len)),
                Effect::Extend { .. } | Effect::Through { .. } => {}
            }
        }
        for i in (1..writes.len()).rev() {
            let j = rng.next_below(i as u64 + 1) as usize;
            writes.swap(i, j);
        }
        let (mut medium, _) = self.medium();
        // A file no truncate waits on draws nothing for one.
        if !truncates.is_empty() {
            let survived = rng.next_below(truncates.len() as u64 + 1) as usize;
            truncates.truncate(survived);
            for (at, held) in effects.iter().enumerate() {
                match &held.effect {
                    Effect::Truncate { len } if truncates.iter().any(|kept| kept.0 == at) => {
                        medium.truncate(*len);
                    }
                    Effect::Through { offset, data } => medium.write(*offset, data),
                    Effect::Truncate { .. } | Effect::Write { .. } | Effect::Extend { .. } => {}
                }
            }
        }
        for (issued_at, offset, data) in writes {
            let later = truncates.iter().filter(|(at, _)| *at > issued_at);
            let kept_to = later.map(|&(_, len)| len).min().unwrap_or(u64::MAX);
            let end = offset + data.len() as u64;
            let mut at = offset;
            while at < end {
                let piece_end = (at / medium.sector + 1).saturating_mul(medium.sector).min(end);
                let to = piece_end.min(kept_to);
                if rng.next_below(2) == 1 && at < to {
                    medium.write(at, &data[(at - offset) as usize..(to - offset) as usize]);
                }
                at = piece_end;
            }
        }
        self.os = self.durable.clone();
        self.written = self.committed.clone();
    }
}

#[cfg(test)]
mod tests {
    use super::Pending;

    /// The span reaches from the lowest write to the end of the highest, in
    /// whatever order they were made, and a length or a truncate is none.
    #[test]
    fn the_volatile_span_is_the_hull_of_the_writes() {
        let mut pending = Pending::default();
        pending.extend(1, 64);
        pending.truncate(2, 32);
        assert_eq!(pending.volatile_span(), None);
        for (issued, offset, len) in [(3, 6, 1), (4, 8, 2), (5, 2, 3), (6, 4, 1)] {
            pending.write(issued, offset, vec![0; len]);
        }
        assert_eq!(pending.volatile_span(), Some((2, 10)));
    }
}
