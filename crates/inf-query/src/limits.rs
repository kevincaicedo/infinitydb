//! Cell-owned query resource limits and their refusal boundaries (ADR-0146).

use core::num::{NonZeroU32, NonZeroU64};

/// Statement cache entries per cell. Larger requests are refused before
/// allocation; zero disables caching (ADR-0146 D1).
pub const STATEMENT_CACHE_ENTRIES_MAX: u16 = 4096;
const DEFAULT_ENTRIES: u16 = 1024;
/// Default retained entries per cell; construction remains fallible.
pub const STATEMENT_CACHE_DEFAULT_ENTRIES: usize = DEFAULT_ENTRIES as usize;
const _: () = assert!(DEFAULT_ENTRIES <= STATEMENT_CACHE_ENTRIES_MAX);
/// Retained payload bytes admitted per configured cache entry.
pub const STATEMENT_CACHE_ENTRY_SHARE_BYTES: usize = crate::partiql::STATEMENT_BYTES_CEILING;

/// A leg's work bound, one for a cell's two kinds of leg (ADR-0241 D7;
/// ADR-0245 D3, D5, D7.1), in work units: an index rows leg's entries
/// examined (examined, not matched, so a selective residual never makes a
/// leg unbounded work), a `.SCAN` leg's groups loaded and occupied slots
/// examined, which the leg hands the store's walk, and either leg's
/// residual's units, a unit every [`QL_RESIDUAL_STEPS_PER_WORK`] steps it
/// spent, and its program's reading ([`reading_units`]), spent before its
/// first group or entry; an index count leg's entries alone. Owner: an
/// `INF.QL` leg.
/// Crossing: the leg ends `Budget` where it stopped, or before a record it
/// cannot pay, and the page carries a cursor; a `.SCAN` leg past it pushes
/// its cell's next pace token (ADR-0241 D6).
pub const QL_SCAN_QUOTA: NonZeroU32 = NonZeroU32::MIN.saturating_add(2_048 - 1);

/// Residual steps a work unit (ADR-0241 D7, ADR-0245 D7.1): a step is a unit
/// of the residual's fuel (an op decoded, a node visited, an `IN` member
/// tested) or a charge it made to the command's entry meter. A unit of
/// steps costs no more than a slot's allowance at the worst probed step,
/// so the quota bounds a leg's CPU; the value is set inside the band 1 to
/// 4 by the probe's rule: the greatest scale whose unit, at the worst
/// probed record, costs at most a unit's 167 ns allowance under the loop's
/// share (ADR-0241 D6). Each shape is read at a record of many steps and at
/// its least record, the fewest units of any record its filter judges, of
/// its members or without its path, whose fixed cost those units carry once
/// the scale rounds its few steps up. The subset document's evaluation section states the
/// value and the cap as built, held to these consts by a test. Owner: an
/// `INF.QL` leg. Crossing: none; a term.
pub const QL_RESIDUAL_STEPS_PER_WORK: NonZeroU64 = NonZeroU64::MIN.saturating_add(1);
const _: () = assert!(QL_RESIDUAL_STEPS_PER_WORK.get() <= 4, "the scale's band is 1 to 4");

/// Fuel one residual evaluation may spend, any `judge`'s (ADR-0079 D6;
/// ADR-0245 D7.4): what a whole leg pays at its start, its quota less a
/// scan leg's group load and slot before its first record, at the scale.
/// A charged leg hands each record the less of this and what its work has
/// left. Owner: an `INF.QL` leg. Crossing: this whole cap spent is the
/// statement's typed error; a hand-off below it spent is the leg's own
/// budget, a page end with a cursor, and the next leg judges the record
/// whole.
// The plant: the cap read as the value before a residual was charged.
pub const QL_PREDICATE_FUEL: u64 = if cfg!(inf_canary_ql_fuel_cap_built) {
    1 << 20
} else {
    (QL_SCAN_QUOTA.get() as u64 - 2) * QL_RESIDUAL_STEPS_PER_WORK.get()
};

/// A record's residual steps as work units, rounded up (ADR-0245 D7.1,
/// D7.2): the one place that divides by the scale.
#[must_use]
pub const fn residual_units(steps: u64) -> u64 {
    steps.div_ceil(QL_RESIDUAL_STEPS_PER_WORK.get())
}

// A page resumed `Within` its frontier's entry re-reads that entry, so it
// needs one more to consume one: a quota of 1 would end every such page
// `Budget` with no position.
const _: () = assert!(QL_SCAN_QUOTA.get() >= 2, "a resumed page reads its entry and one more");
// One step's reap is at most an eighth of the walk it follows, whatever
// either value becomes (ADR-0241 D7).
const _: () = assert!(
    inf_store::limits::IDX_READ_REAPS_MAX * 8 <= QL_SCAN_QUOTA.get() as usize,
    "a read's reap list is at most an eighth of a leg's quota"
);

/// The least work a peer admits on a `.SCAN` leg: one group's load and its
/// slots (ADR-0237 A2.2), the least [`inf_store::ScanWork`] the store's
/// walk is built with. Owner: the peer's leg. Crossing: a scan leg sent
/// less is the peer's protocol refusal.
pub const QL_SCAN_WORK_MIN: NonZeroU32 = inf_store::ScanWork::MIN.get();
const _: () = assert!(
    QL_SCAN_WORK_MIN.get() as usize == inf_store::limits::INDEX_GROUP_SLOTS + 1,
    "a group's load and its slots"
);
// Every scan leg moves its position: it loads its group and examines one
// occupied slot before it can stop, and the quota pays a whole group.
const _: () = assert!(
    QL_SCAN_QUOTA.get() >= QL_SCAN_WORK_MIN.get(),
    "a scan leg's quota pays one whole group"
);

/// Residual bytes a work unit of a leg's reading of its program (ADR-0245
/// A1.1): a leg validates, decodes and builds its program before its first
/// group or entry, on bytes a client's statement sized, and pays for it from
/// the same counter as its walk. At this value the price probe's worst
/// shapes read within a unit's 167 ns allowance on the dev tier. Owner: an
/// `INF.QL` leg. Crossing: none; a term.
pub const QL_READING_BYTES_PER_WORK: NonZeroU64 = NonZeroU64::MIN.saturating_add(48 - 1);

/// The work units a leg's reading of its residual costs (ADR-0245 A1.1):
/// one for the residual, which the smallest programs' fixed cost is, one a
/// path, one a constant, and its bytes' part, rounded up. The one place that
/// divides by [`QL_READING_BYTES_PER_WORK`]. A program with no residual
/// reads in none.
#[must_use]
pub const fn reading_units(paths: usize, constants: usize, bytes: usize) -> u64 {
    let pools = (paths as u64).saturating_add(constants as u64);
    let bytes = (bytes as u64).div_ceil(QL_READING_BYTES_PER_WORK.get());
    pools.saturating_add(bytes).saturating_add(1)
}

// A leg sent the quota has one group's work left after the format's longest
// reading, a rows leg the two entries a page resumed `Within` reads (ADR-0245
// A1.2), so no program a leg admits keeps it from moving.
const _: () = assert!(
    reading_units(
        crate::predicate::PATHS_MAX,
        crate::predicate::CONSTANTS_MAX,
        crate::predicate::PROGRAM_BYTES_CEILING - 1
    ) + QL_SCAN_WORK_MIN.get() as u64
        <= QL_SCAN_QUOTA.get() as u64,
    "a leg's quota pays its program's reading and one whole group"
);

/// The soft mark of a `.SCAN` leg's budgets (ADR-0245 D5): with any of its
/// items, bytes or work, its residual's units and its program's reading
/// among it, at or past three quarters, a leg ends at the next home-group
/// boundary, so a resumed page rarely starts inside a group.
/// Owner: the scan leg, which hands it to the walk. Crossing: the leg ends
/// `Budget` at a boundary position.
pub const QL_SCAN_SOFT: inf_store::SoftMark =
    inf_store::SoftMark::new(3, NonZeroU32::MIN.saturating_add(3));

/// Bytes of an `INF.QL` cursor token before base64 (ADR-0142 D4, D7, A2.3)
/// at its longest, a count drain's: the 24-byte header, `index_id` 4,
/// `generation` 8, `key_len` 2, a key of `ORDERED_KEY_MAX`, `pk_len` 1, a
/// pk of `MAX_KEY_LEN`, `cell` 2 and the trailer 4. The encoder's bound and
/// the decoder's. Owner: the cursor's codec. Crossing: a longer token is
/// `BadCursor`; nothing truncates.
pub const QL_CURSOR_BYTES_MAX: usize =
    24 + 4 + 8 + 2 + inf_store::ORDERED_KEY_MAX + 1 + inf_store::MAX_KEY_LEN + 2 + 4;
const _: () = assert!(inf_store::ORDERED_KEY_MAX <= u16::MAX as usize, "a key fits key_len");
const _: () = assert!(inf_store::MAX_KEY_LEN <= u8::MAX as usize, "a pk fits pk_len");
// A store bound that grows fails the build until an amendment moves the value.
const _: () = assert!(QL_CURSOR_BYTES_MAX == 1_324, "the cursor's bytes are 1,324");

/// Characters of the longest token's text, base64 padded: the decoder pays
/// it before a byte is decoded. Owner and crossing: as
/// [`QL_CURSOR_BYTES_MAX`].
pub const QL_CURSOR_TEXT_MAX: usize = 4 * QL_CURSOR_BYTES_MAX.div_ceil(3);
const _: () = assert!(QL_CURSOR_TEXT_MAX == 1_768, "the cursor's text is 1,768 characters");

/// Items one `INF.QL` page emits (ADR-0142 D7's page items), the default
/// and the bound a configured value may not pass. Owner: the coordinator's
/// merge. Crossing: the page ends with a cursor.
pub const QL_PAGE_ITEMS: NonZeroU32 = NonZeroU32::MIN.saturating_add(100 - 1);
/// The most a page's items may be configured to: the frame's body header
/// is sized by it.
pub const QL_PAGE_ITEMS_MAX: u32 = 1_000;
const _: () = assert!(QL_PAGE_ITEMS.get() <= QL_PAGE_ITEMS_MAX, "a page's items");

/// `B`, the encoded bytes items add to a page that holds one (ADR-0142 D1,
/// D7): each pair's key and document bulks, measured before the pair is
/// committed. Owner: the coordinator's merge. Crossing: the page ends
/// before the pair with a cursor; on an empty page the pair is emitted
/// alone.
pub const QL_PAGE_BYTES_MAX: u64 = 4 << 20;

/// A cache entry count and its checked bucket/payload geometry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StatementCacheCapacity {
    entries: u16,
    buckets: usize,
    budget_bytes: usize,
}

/// The requested cache exceeds its cell-owned resource ceiling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StatementCacheCapacityError {
    pub requested: usize,
}

impl core::fmt::Display for StatementCacheCapacityError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "statement cache capacity {} exceeds {} entries per cell",
            self.requested, STATEMENT_CACHE_ENTRIES_MAX
        )
    }
}

impl core::error::Error for StatementCacheCapacityError {}

impl TryFrom<usize> for StatementCacheCapacity {
    type Error = StatementCacheCapacityError;

    fn try_from(requested: usize) -> Result<Self, Self::Error> {
        let refused = StatementCacheCapacityError { requested };
        if requested > usize::from(STATEMENT_CACHE_ENTRIES_MAX) {
            return Err(refused);
        }
        let entries = u16::try_from(requested).map_err(|_| refused)?;
        let buckets = if requested == 0 {
            0
        } else {
            requested.checked_mul(2).and_then(usize::checked_next_power_of_two).ok_or(refused)?
        };
        let budget_bytes =
            requested.checked_mul(STATEMENT_CACHE_ENTRY_SHARE_BYTES).ok_or(refused)?;
        Ok(Self { entries, buckets, budget_bytes })
    }
}

impl StatementCacheCapacity {
    pub fn entries(self) -> usize {
        usize::from(self.entries)
    }

    pub(crate) fn slots(self) -> u32 {
        u32::from(self.entries)
    }

    pub(crate) fn buckets(self) -> usize {
        self.buckets
    }

    pub(crate) fn budget_bytes(self) -> usize {
        self.budget_bytes
    }

    const DEFAULT: Self = Self {
        entries: DEFAULT_ENTRIES,
        buckets: STATEMENT_CACHE_DEFAULT_ENTRIES
            .checked_mul(2)
            .expect("statement cache default bucket multiplication fits usize")
            .checked_next_power_of_two()
            .expect("statement cache default bucket rounding fits usize"),
        budget_bytes: STATEMENT_CACHE_DEFAULT_ENTRIES
            .checked_mul(STATEMENT_CACHE_ENTRY_SHARE_BYTES)
            .expect("statement cache default payload budget fits usize"),
    };
}

impl Default for StatementCacheCapacity {
    fn default() -> Self {
        Self::DEFAULT
    }
}

#[cfg(test)]
mod tests {
    use super::{QL_PREDICATE_FUEL, QL_READING_BYTES_PER_WORK, QL_RESIDUAL_STEPS_PER_WORK};

    /// `4092` as `4,092`: the subset document's numerals.
    fn thousands(value: u64) -> String {
        let digits = value.to_string();
        let mut out = String::new();
        for (index, digit) in digits.chars().enumerate() {
            if index > 0 && (digits.len() - index).is_multiple_of(3) {
                out.push(',');
            }
            out.push(digit);
        }
        out
    }

    /// The subset document states the cap a client reads and its scale as built (ADR-0241
    /// A2.2's L8 line), and its paging section the reading's divisor (ADR-0245 A1.1): copies
    /// of three consts, held here. Red on a line missing or reading another value.
    #[test]
    fn the_subset_documents_cap_is_the_built_one() {
        let doc = include_str!("../../../docs/partiql-subset.md");
        let section =
            doc.split("\n## ").find(|s| s.starts_with("6. ")).expect("the evaluation section");
        let text = section.split_whitespace().collect::<Vec<_>>().join(" ");
        let cap =
            format!("capped at `QL_PREDICATE_FUEL`, {} as built", thousands(QL_PREDICATE_FUEL));
        assert!(text.contains(&cap), "the evaluation section lacks \"{cap}\"");
        let scale = format!("`QL_RESIDUAL_STEPS_PER_WORK`, {QL_RESIDUAL_STEPS_PER_WORK} as built");
        assert!(text.contains(&scale), "the evaluation section lacks \"{scale}\"");
        let paging = doc.split("\n## ").find(|s| s.starts_with("8. ")).expect("the paging section");
        let paging = paging.split_whitespace().collect::<Vec<_>>().join(" ");
        let reading = format!("`QL_READING_BYTES_PER_WORK`, {QL_READING_BYTES_PER_WORK} as built");
        assert!(paging.contains(&reading), "the paging section lacks \"{reading}\"");
        assert_eq!(thousands(4_092), "4,092");
        assert_eq!(thousands(2_046), "2,046");
        assert_eq!(thousands(1_048_576), "1,048,576");
        assert_eq!(thousands(2), "2");
    }
}
