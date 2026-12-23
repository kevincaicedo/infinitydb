//! What replay keeps of a document between its records, and what a boot says
//! it met (ADR-0043 D2, D6, A1).
//!
//! A log this build writes holds no delta of a later life than the dated
//! image it follows (A1.2), so the readings of [`DeltaReading`] other than
//! its own are an earlier build's log and nothing else. They go with the code
//! that reads today's frame versions (A1.6).

/// What one cell's boot met that no log of this build holds: every count is
/// zero on one it wrote. A document counts once an image.
#[derive(Clone, Default, PartialEq, Eq, Debug)]
pub struct ReplayFindings {
    /// Dated documents an earlier build patched one version ahead of their
    /// image (A1.3 a).
    pub rebased_docs: u64,
    /// Dated documents whose first patch an earlier build dropped and went on
    /// without: replay holds both (A1.3 b).
    pub merged_docs: u64,
    /// Deltas made without that patch that change nothing beside it (A1.3 c).
    pub unfit_deltas: u64,
    /// Deltas behind a document that no image can have taken them from: each
    /// is an acknowledged write this boot did not replay (A1.4).
    pub dropped_deltas: u64,
    /// The first keys of the three readings, each cut to
    /// [`KEY_BYTES_NAMED`](Self::KEY_BYTES_NAMED).
    pub read_keys: Vec<Vec<u8>>,
    /// The first keys of the dropped deltas, apart from the others: a loss
    /// is named however many documents read well before it.
    pub dropped_keys: Vec<Vec<u8>>,
}

impl ReplayFindings {
    /// The keys a boot names in each list; the counts hold the rest.
    pub const KEYS_NAMED: usize = 4;
    pub const KEY_BYTES_NAMED: usize = 64;

    #[cfg(feature = "doc")]
    pub(crate) fn name_read(&mut self, key: &[u8]) {
        Self::name(&mut self.read_keys, key);
    }

    #[cfg(feature = "doc")]
    pub(crate) fn name_dropped(&mut self, key: &[u8]) {
        Self::name(&mut self.dropped_keys, key);
    }

    #[cfg(feature = "doc")]
    fn name(keys: &mut Vec<Vec<u8>>, key: &[u8]) {
        let key = &key[..key.len().min(Self::KEY_BYTES_NAMED)];
        if keys.len() < Self::KEYS_NAMED && !keys.iter().any(|named| named == key) {
            keys.push(key.to_vec());
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        *self == ReplayFindings::default()
    }
}

/// The log life replay is reading: a frame's epoch (ADR-0031 D3), 0 while
/// the checkpoint's images load.
#[cfg(feature = "doc")]
#[derive(Copy, Clone, Default, Debug)]
pub(crate) struct ReplayLife {
    tail: u32,
    /// The life that wrote the checkpoint: its begin marker heads the tail.
    checkpoint: u32,
}

#[cfg(feature = "doc")]
impl ReplayLife {
    pub(crate) fn enter_frame(&mut self, epoch: u32) {
        if self.tail == 0 {
            self.checkpoint = epoch;
        }
        self.tail = epoch;
    }
}

/// How a delta reads on the document replay stands at.
#[cfg(feature = "doc")]
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(crate) enum DeltaReading {
    /// ADR-0043 D6 whole: the base, the match count and the length.
    Own,
    /// A1.3 (a): the document stood one version ahead when it was patched;
    /// then D6 whole.
    Rebased,
    /// A1.3 (b): the document was patched without its image's first patch;
    /// the base by D6, the witness not asked.
    Merged,
}

/// The note replay leaves in a document's six cadence bytes, until a live
/// write reads them (ADR-0043 D2).
#[cfg(feature = "doc")]
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(crate) struct ReplayNote {
    flags: u16,
    /// The life that logged the image, 0 for a checkpoint's; from a first
    /// patch at the image's own version on, the life that logged it.
    life: u32,
}

#[cfg(feature = "doc")]
impl ReplayNote {
    /// No live cadence reaches it: a delta count is a full image at 64.
    const MARK: u16 = 1 << 15;
    /// A delta was applied since the image.
    const PATCHED: u16 = 1;
    /// The first of them named the image's own version.
    const NAMED_IMAGE: u16 = 1 << 1;
    /// A later life's delta was read as [`DeltaReading::Merged`].
    const MERGED: u16 = 1 << 2;

    pub(crate) fn of_image(life: ReplayLife) -> ReplayNote {
        ReplayNote { flags: Self::MARK, life: life.tail }
    }

    pub(crate) fn decode((deltas, bytes): (u16, u32)) -> Option<ReplayNote> {
        (deltas & Self::MARK != 0).then_some(ReplayNote { flags: deltas, life: bytes })
    }

    pub(crate) fn encode(self) -> (u16, u32) {
        (self.flags, self.life)
    }

    fn has(self, flag: u16) -> bool {
        self.flags & flag != 0
    }

    /// Whether the image may already hold a delta that names an earlier
    /// version: the walk that took it passed the delta, in the same life, and
    /// no tail record wrote the document since.
    pub(crate) fn image_may_hold(self, life: ReplayLife) -> bool {
        self.life == 0 && !self.has(Self::PATCHED) && life.tail == life.checkpoint
    }

    /// The reading of a delta that names a version `ahead` of the one the
    /// document, which has a deadline when `dated`, stands at.
    pub(crate) fn reading(self, life: ReplayLife, dated: bool, ahead: u32) -> DeltaReading {
        let noted = if self.life == 0 { life.checkpoint } else { self.life };
        // Canary: a delta of the document's own life is read as a later one's
        // (A1.3).
        let later = life.tail > noted || cfg!(inf_canary_replay_merge_in_one_life);
        if !dated || !later {
            DeltaReading::Own
        } else if !self.has(Self::PATCHED) && ahead == 1 {
            DeltaReading::Rebased
        } else if self.has(Self::NAMED_IMAGE) {
            DeltaReading::Merged
        } else {
            DeltaReading::Own
        }
    }

    /// Whether a [`DeltaReading::Merged`] was read since the image.
    pub(crate) fn merged(self) -> bool {
        self.has(Self::MERGED)
    }

    /// The note once a delta of `life` is applied as `reading` says.
    pub(crate) fn patched(self, life: ReplayLife, reading: DeltaReading) -> ReplayNote {
        let mut note = self;
        if !self.has(Self::PATCHED) && reading == DeltaReading::Own {
            note.flags |= Self::NAMED_IMAGE;
            note.life = life.tail;
        }
        if reading == DeltaReading::Merged {
            note.flags |= Self::MERGED;
        }
        note.flags |= Self::PATCHED;
        note
    }
}

#[cfg(all(test, feature = "doc"))]
mod tests {
    use super::*;

    /// A boot line is bounded whatever the log holds: four keys a list, each
    /// cut; and a dropped delta's key is named behind any number of others.
    #[test]
    fn a_boot_names_a_few_keys_and_cuts_a_long_one() {
        let mut findings = ReplayFindings::default();
        for id in 0..6 {
            findings.name_read(&[b'a' + id; 100]);
            findings.name_read(&[b'a' + id; 100]);
        }
        findings.name_dropped(b"lost");
        let named: Vec<Vec<u8>> = (0..4).map(|id| vec![b'a' + id; 64]).collect();
        assert_eq!(findings.read_keys, named);
        assert_eq!(findings.dropped_keys, [b"lost"]);
    }
}
