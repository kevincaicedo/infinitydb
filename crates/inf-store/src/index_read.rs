//! A read of an index (ADR-0215 D5; ADR-0141 D3): the one gate a leg
//! passes, [`Keyspace::with_index`](crate::Keyspace::with_index), and the
//! resolver that says who an entry denotes.
//!
//! The gate checks the statement's binding against the catalog and the
//! index's state on this cell before any entry is read; a leg reaches a tree
//! nowhere else. Its closure holds a shared borrow of the store, so what a
//! read finds (an entry with no member, an alias walk past a limit) is
//! written down by the view and applied by the gate after the closure
//! returns: the finding closes the index whatever the closure answers. An
//! expired record the read meets is listed the same way, and the gate reaps
//! it by the store's expiry path after the closure returns.

use inf_alloc::{Arena, ArenaAddr};
use inf_doc::path::{EntryMeter, EvalError, EvalLimits, eval};
use inf_doc::{MatchValue, PathProgram};
use inf_foundation::KeyHasher;
use inf_foundation::time::Nanos;

use crate::doc::{DocStore, doc_root_at};
use crate::index::Index;
use crate::index_alias::{AliasLimit, AliasWalk, Candidate, alias_view};
use crate::index_key::{IndexKeyBuf, IndexKeyType};
use crate::index_maint::IdxMaintRefusal;
use crate::index_maint::match_key;
use crate::index_registry::{IndexBindError, IndexTree};
use crate::limits::{IDX_ALIAS_GROUP_MAX, IDX_READ_REAPS_MAX};
use crate::ordered::PkRef;
use crate::record::RecordView;
use crate::store::record_at;

/// The pair a statement compiled against (ADR-0142 D4's binding): a read
/// at another generation is refused, never served.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct IndexBinding {
    pub id: crate::IndexId,
    pub generation: u64,
}

/// Why a leg read nothing (ADR-0215 D5). Each is a refusal of
/// the statement; the server renders the reply from the variant.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum IndexReadRefusal {
    /// The binding no longer holds: dropped, rebuilt, or not `Ready`.
    Binding(IndexBindError),
    /// The index does not serve on this cell, or this read found an entry
    /// with no member and closed it: the bracket window's reply, by state
    /// (`CapacityBusy` while its rebuild walks by itself, `LimitReached`
    /// where it cannot).
    Window(IdxMaintRefusal),
    /// An alias walk passed a limit: `LimitReached`; the index stays open
    /// and nothing rebuilds (ADR-0215 D5). `log` is whether this read's
    /// line is due: one a `QL_ALIAS_LOG_INTERVAL_MS` for each (index,
    /// limit) on the cell, by the caller's clock.
    AliasOver { limit: AliasLimit, log: bool },
}

/// What a read found that the gate applies after the closure returns.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum Finding {
    /// An entry whose alias group holds no record that holds its key.
    Stale,
    Over(AliasLimit),
}

/// One record an entry denotes: its full primary key and document.
#[derive(Copy, Clone, Debug)]
pub struct IndexMember<'a> {
    key: &'a [u8],
    root: MatchValue<'a>,
    /// The record's bytes, for [`IndexView::write_stored`].
    record: RecordView<'a>,
    /// Whether the record is expired at the read's clock.
    expired: bool,
}

impl<'a> IndexMember<'a> {
    /// A live record as a member: a `.SCAN` leg's, which no entry names.
    pub(crate) fn live(record: RecordView<'a>, root: MatchValue<'a>) -> IndexMember<'a> {
        IndexMember { key: record.key(), root, record, expired: false }
    }

    /// The record's full primary key.
    #[must_use]
    pub fn key(&self) -> &'a [u8] {
        self.key
    }

    /// The document's root.
    #[must_use]
    pub fn root(&self) -> MatchValue<'a> {
        self.root
    }

    /// Whether the record is expired at the read's clock, the one the gate
    /// was called with, by the store's one predicate (the deadline's
    /// millisecond still serves it): a reader passes an expired record as
    /// absent (TTL truth beats index staleness), and the gate reaps it.
    #[must_use]
    pub fn is_expired(&self) -> bool {
        self.expired
    }
}

/// The members an entry denotes, ordered by full primary key: inside an
/// alias group order and resume are decided by it (ADR-0141 D2).
#[derive(Debug)]
pub struct Members<'a> {
    members: [Option<IndexMember<'a>>; IDX_ALIAS_GROUP_MAX],
    count: usize,
}

impl<'a> Members<'a> {
    /// The members, in full-primary-key order; at least one.
    pub fn iter(&self) -> impl Iterator<Item = IndexMember<'a>> + '_ {
        self.members[..self.count].iter().flatten().copied()
    }

    /// How many records the entry denotes (`1..=IDX_ALIAS_GROUP_MAX`).
    #[must_use]
    pub fn len(&self) -> usize {
        self.count
    }

    /// Never true: an entry with no member is [`Resolved::Empty`].
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }
}

/// Who an entry denotes (ADR-0139 D2 rule 5, ADR-0215 D5): matched with
/// no wildcard, so a finding is never read as a member.
#[derive(Debug)]
#[allow(
    clippy::large_enum_variant,
    reason = "shape: the fixed member array keeps a one-member group allocation-free"
)]
pub enum Resolved<'a> {
    /// The records that hold the entry's key, at least one.
    Members(Members<'a>),
    /// No record holds the key: a removal the maintenance missed. The
    /// gate closes the index on this cell and asks its rebuild.
    Empty,
    /// The walk passed a limit: the question has no answer here.
    Over(AliasLimit),
}

/// What a leg reads through: the serving tree and its resolver, valid for
/// one call of the gate.
pub struct IndexView<'a> {
    tree: &'a IndexTree,
    key_type: IndexKeyType,
    program: &'a PathProgram,
    arena: &'a Arena,
    index: &'a Index,
    docs: &'a DocStore,
    hasher: KeyHasher,
    max_matches: u32,
    /// The read's clock: a member is expired by it.
    now: Nanos,
    finding: Option<Finding>,
    /// Expired records met, at most `IDX_READ_REAPS_MAX`, for the gate to
    /// reap after the call; allocated at the first one.
    reaps: Vec<ArenaAddr>,
}

impl<'a> IndexView<'a> {
    #[allow(clippy::too_many_arguments, reason = "shape: the store's parts, borrowed apart")]
    pub(crate) fn new(
        (tree, key_type, program): (&'a IndexTree, IndexKeyType, &'a PathProgram),
        arena: &'a Arena,
        index: &'a Index,
        docs: &'a DocStore,
        (hasher, max_matches): (KeyHasher, u32),
        now: Nanos,
    ) -> IndexView<'a> {
        IndexView {
            tree,
            key_type,
            program,
            arena,
            index,
            docs,
            hasher,
            max_matches,
            now,
            finding: None,
            reaps: Vec::new(),
        }
    }

    /// The serving tree.
    #[must_use]
    pub fn tree(&self) -> &'a IndexTree {
        self.tree
    }

    /// The index's key type (the page step's resume-key gate reads it).
    #[must_use]
    pub fn key_type(&self) -> IndexKeyType {
        self.key_type
    }

    /// The ref an entry of `pk` carries: its keyed hash on this cell, so a
    /// position `(key, pk)` names its entry (ADR-0141 D2).
    #[must_use]
    pub fn entry_ref_of(&self, pk: &[u8]) -> PkRef {
        PkRef::from_key_hash(self.hasher.hash(pk))
    }

    /// `member`'s canonical plain bytes' length, the leg's allowance axis:
    /// uninterned, a tree's as frozen, read without building either.
    #[must_use]
    pub fn stored_len(&self, member: &IndexMember<'a>) -> u32 {
        self.docs.canonical_len(member.record)
    }

    /// Appends `member`'s canonical plain bytes, as `JSON.GET` reads them,
    /// to `out`: exactly [`stored_len`](Self::stored_len) bytes, the tape
    /// copied or uninterned, or a tree frozen with `scratch`'s frames. The
    /// bytes before them stay, so a leg writes each match once, into its
    /// reply's frame.
    ///
    /// # Errors
    /// The store's [`OpError`](crate::OpError) for a tree it cannot freeze;
    /// `out` is then cut back to its length before the call.
    pub fn write_stored(
        &self,
        member: &IndexMember<'a>,
        out: &mut Vec<u8>,
        scratch: &mut inf_doc::FreezeScratch,
    ) -> Result<(), crate::OpError> {
        write_leg_stored(self.docs, member.record, out, scratch)
    }

    /// What the gate applies after the call: the finding, if this read made
    /// one, and the expired records it listed.
    pub(crate) fn into_found(self) -> (Option<Finding>, Vec<ArenaAddr>) {
        (self.finding, self.reaps)
    }

    /// Who the entry `(key, entry_ref)` denotes. One member is taken to
    /// hold the key, as its maintenance wrote it; in a group of two or more
    /// each member's document is evaluated, so an alias that does not hold
    /// the key is never served under it, each evaluation charged to the
    /// command's `meter` (ADR-0217 D6). `Empty` and `Over` are findings:
    /// the first one stands, and the caller's leg ends on it.
    ///
    /// # Errors
    /// The meter's [`EvalError`]: the statement's fuel is spent (ADR-0079
    /// D6), a typed error for the statement, never a page end.
    pub fn resolve(
        &mut self,
        key: &[u8],
        entry_ref: PkRef,
        meter: &mut EntryMeter,
    ) -> Result<Resolved<'a>, EvalError> {
        let hash = entry_ref.to_raw();
        let (arena, hasher) = (self.arena, self.hasher);
        let (walk, _) =
            alias_view(self.index, hash, |_| false, |addr| alias(arena, hasher, hash, addr));
        let view = match walk {
            AliasWalk::Complete(view) => view,
            AliasWalk::Over(limit) => {
                return Ok(self.found(Finding::Over(limit), Resolved::Over(limit)));
            }
        };
        let group = view.members().count();
        let mut members = Members { members: [None; IDX_ALIAS_GROUP_MAX], count: 0 };
        for addr in view.members() {
            let Some(member) = self.member(addr) else { continue };
            // The plant: the first hash match is the entry's, whatever
            // it holds, so an alias is served under another's key.
            if cfg!(inf_canary_page_resolver_first_match) {
                members.members[0] = Some(member);
                members.count = 1;
                break;
            }
            if group >= 2 && !self.holds(member.root, key, meter)? {
                continue;
            }
            members.members[members.count] = Some(member);
            members.count += 1;
        }
        if members.count == 0 {
            return Ok(self.found(Finding::Stale, Resolved::Empty));
        }
        members.members[..members.count].sort_unstable_by(|a, b| key_of(a).cmp(key_of(b)));
        Ok(Resolved::Members(members))
    }

    fn found(&mut self, finding: Finding, resolved: Resolved<'a>) -> Resolved<'a> {
        // The plant: an entry with no member is stepped over, so the
        // page is served over a missed removal.
        if finding == Finding::Stale && cfg!(inf_canary_page_stale_stepped_over) {
            return resolved;
        }
        if self.finding.is_none() {
            self.finding = Some(finding);
        }
        resolved
    }

    /// The record at `addr` as a member: `None` when it is no document,
    /// which holds no index key.
    /// An expired one is listed for the gate to reap, the first
    /// `IDX_READ_REAPS_MAX` of them; the wheel reaps the rest.
    fn member(&mut self, addr: ArenaAddr) -> Option<IndexMember<'a>> {
        let record = record_at(self.arena, addr);
        let root = doc_root_at(self.arena, self.docs, addr, record.encoded_len())?;
        let expired = record.is_expired(deadline_clock(self.now));
        // The plant: no expired record is listed, so none is reaped.
        // The plant: the cap is read as no cap at the listing site.
        let cap =
            if cfg!(inf_canary_read_reaps_uncapped) { usize::MAX } else { IDX_READ_REAPS_MAX };
        if expired && self.reaps.len() < cap && !cfg!(inf_canary_idx_read_reaps_none) {
            self.reaps.push(addr);
        }
        Some(IndexMember { key: record.key(), root, record, expired })
    }

    /// Whether the document `root` holds `key` under the index's program,
    /// charged to `meter`.
    fn holds(
        &self,
        root: MatchValue<'_>,
        key: &[u8],
        meter: &mut EntryMeter,
    ) -> Result<bool, EvalError> {
        let limits = EvalLimits { max_matches: self.max_matches };
        let evaluation = eval(self.program, root, &limits, meter)?;
        let mut buf = IndexKeyBuf::new();
        for &value in evaluation.values() {
            if match_key(self.key_type, value, &mut buf, meter)?.is_ok() && buf.as_bytes() == key {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// A leg's write of a record's stored bytes, an index member's or a
/// point's: one path, so both meet the same freeze bound and fault point.
fn write_leg_stored(
    docs: &DocStore,
    record: RecordView<'_>,
    out: &mut Vec<u8>,
    scratch: &mut inf_doc::FreezeScratch,
) -> Result<(), crate::OpError> {
    // The fault point: the leg's freeze bounded under every body, so a
    // tree-form record's freeze fails once its header is written, and the
    // freeze's own error path cuts `out` back. Only a leg's write reaches
    // it, never a command's read, a log record or replay; and only a
    // tree's, the one form whose freeze reads the bound, so a point that
    // fired failed its write.
    let tree = DocStore::is_tree_form(record);
    let body_bytes_max = if tree && inf_foundation::fault::fire(crate::fault::IDX_LEG_FREEZE_FAIL) {
        0
    } else {
        inf_doc::limits::DOC_BYTES_MAX
    };
    docs.write_frozen(record, out, scratch, body_bytes_max)
}

/// A `$key` point's read of one record (ADR-0237 D8.2): no index, no gate.
/// The record is judged by its reader, its expiry at the read's clock: an
/// expired one is reaped only after the read.
#[derive(Debug)]
pub enum PointRead<'a> {
    /// No record holds the key, or no store of the namespace is here.
    Absent,
    /// A record that is no document, expired or not at the read's clock.
    NotDocument { expired: bool },
    /// A document, handed as the index gate hands a member.
    Document(PointView<'a>),
}

/// A point's document: its member and the store its bytes are written from.
pub struct PointView<'a> {
    member: IndexMember<'a>,
    docs: &'a DocStore,
}

impl core::fmt::Debug for PointView<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PointView").field("member", &self.member).finish_non_exhaustive()
    }
}

impl<'a> PointView<'a> {
    /// A live record read where no entry names it: a `.SCAN` leg's.
    pub(crate) fn of(member: IndexMember<'a>, docs: &'a DocStore) -> PointView<'a> {
        PointView { member, docs }
    }

    /// The record as a member, for the legs' one `judge`.
    #[must_use]
    pub fn member(&self) -> IndexMember<'a> {
        self.member
    }

    /// [`IndexView::stored_len`] for the point's record.
    #[must_use]
    pub fn stored_len(&self) -> u32 {
        self.docs.canonical_len(self.member.record)
    }

    /// [`IndexView::write_stored`] for the point's record.
    ///
    /// # Errors
    /// As [`IndexView::write_stored`]: `out` is cut back on an error.
    pub fn write_stored(
        &self,
        out: &mut Vec<u8>,
        scratch: &mut inf_doc::FreezeScratch,
    ) -> Result<(), crate::OpError> {
        write_leg_stored(self.docs, self.member.record, out, scratch)
    }
}

/// The record at `key` in a store's parts at `now`, and its address when it
/// is expired, for the caller to reap after the read.
pub(crate) fn point_read<'a>(
    (arena, index, docs): (&'a Arena, &Index, &'a DocStore),
    hasher: KeyHasher,
    key: &[u8],
    now: Nanos,
) -> (PointRead<'a>, Option<ArenaAddr>) {
    let found = index.find(hasher.hash(key), |addr| record_at(arena, addr).key() == key);
    let Some(addr) = found else { return (PointRead::Absent, None) };
    let record = record_at(arena, addr);
    let expired = record.is_expired(deadline_clock(now));
    let reap = expired.then_some(addr);
    let Some(root) = doc_root_at(arena, docs, addr, record.encoded_len()) else {
        return (PointRead::NotDocument { expired }, reap);
    };
    let member = IndexMember { key: record.key(), root, record, expired };
    (PointRead::Document(PointView { member, docs }), reap)
}

/// The clock a read judges a member's deadline by: the read's own, so the
/// deadline's millisecond still serves the record (the store's one
/// predicate, `RecordView::is_expired`).
fn deadline_clock(now: Nanos) -> Nanos {
    // The plant: the read's clock one millisecond ahead, so a record is
    // expired at its deadline's own millisecond, at a range, count, fetch
    // and point read alike.
    if cfg!(inf_canary_leg_expires_at_deadline) {
        Nanos(now.0.saturating_add(1_000_000))
    } else {
        now
    }
}

fn key_of<'a>(member: &Option<IndexMember<'a>>) -> &'a [u8] {
    member.map_or(&[], |m| m.key)
}

/// One fragment match's fetch: an alias when its full keyed hash matches.
fn alias(arena: &Arena, hasher: KeyHasher, hash: u64, addr: ArenaAddr) -> Candidate {
    if hasher.hash(record_at(arena, addr).key()) == hash {
        Candidate::Alias
    } else {
        Candidate::Neighbour
    }
}
