//! Cell-owned query resource limits and their refusal boundaries (ADR-0146).

use core::num::NonZeroU32;

/// Statement cache entries per cell. Larger requests are refused before
/// allocation; zero disables caching (ADR-0146 D1).
pub const STATEMENT_CACHE_ENTRIES_MAX: u16 = 4096;
const DEFAULT_ENTRIES: u16 = 1024;
/// Default retained entries per cell; construction remains fallible.
pub const STATEMENT_CACHE_DEFAULT_ENTRIES: usize = DEFAULT_ENTRIES as usize;
const _: () = assert!(DEFAULT_ENTRIES <= STATEMENT_CACHE_ENTRIES_MAX);
/// Retained payload bytes admitted per configured cache entry.
pub const STATEMENT_CACHE_ENTRY_SHARE_BYTES: usize = crate::partiql::STATEMENT_BYTES_CEILING;

/// Fuel one residual evaluation may spend (ADR-0079 D6): op decodes,
/// document nodes visited and `IN` members tested. Owner: an `INF.QL`
/// leg, which hands it to each record's evaluation. Crossing: the
/// statement's typed error, never a page end. A program's ops are at most
/// its 64 KiB, so a predicate that only decodes passes; the path walks
/// beside it are bounded by the command's entry meter as well.
pub const QL_PREDICATE_FUEL: u64 = 1 << 20;

/// Index entries one leg examines (ADR-0141 D3: entries examined, not
/// matched), so a selective residual never makes a leg unbounded work.
/// Owner: an `INF.QL` leg's page step. Crossing: the leg ends `Budget` and
/// the page carries a cursor. The value is `.SCAN`'s work bound per leg
/// (ADR-0142 D7, `QL_SCAN_WORK_MAX`), so both legs of a cell cost alike.
pub const QL_SCAN_QUOTA: NonZeroU32 = NonZeroU32::MIN.saturating_add(2_048 - 1);
// A page resumed `Within` its frontier's entry re-reads that entry, so it
// needs one more to consume one: a quota of 1 would end every such page
// `Budget` with no position.
const _: () = assert!(QL_SCAN_QUOTA.get() >= 2, "a resumed page reads its entry and one more");
// A read lists, to reap after it, the expired records one leg's quota meets.
const _: () = assert!(
    QL_SCAN_QUOTA.get() as usize == inf_store::limits::IDX_READ_REAPS_MAX,
    "a read's reap list is a leg's quota"
);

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
