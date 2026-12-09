//! The attach block's maintenance (ADR-0227): the bracket's
//! scratch and steps, its admits and diff, and the cell store's entry
//! points. The walk's measure and the death hook are [`walk`]'s.

use core::num::NonZeroU32;

use inf_doc::path::EvalLimits;
use inf_doc::{MatchValue, PathProgram, TapeDoc};
use inf_foundation::{KeyHasher, fault};

use super::{
    BRACKET_ENTRY_CAP, IdxCounters, IdxMaintRefusal, IndexBracket, MaintMode, PathMutation,
    RebuildRequest, SCRATCH_RETAIN_BYTES, SCRATCH_RETAIN_ENTRIES, WRITE_SET_LINEAR_MAX,
    programs_disjoint,
};
use crate::doc;
use crate::index::Index;
use crate::index_alias::{AliasView, AliasWalk, Candidate, alias_view};
use crate::index_key::{IndexKeyBuf, IndexKeyType};

use super::attach::{
    AttachState, AttachTable, AttachedIndex, Half, HookSet, Measured, Owed, Requeue, StopCause,
    StoreTurn, WalkBegin, WalkEnd, WalkToken,
};
use super::meter::{
    EvalStop, HoldersCharged, MaintLimits, PhaseSums, Skips, StateMeter, TapeBytes, count_keys,
    count_owed, eval_keys,
};
use super::verdict::{Role, Site, Verdict, verdict};
use crate::index_registry::{INDEXES_PER_NODE_MAX, IndexId, IndexMemory, IndexTree};
use crate::index_trim::{CellTrees, MarkedTree};
use crate::instance::InstanceIssuer;
use crate::limits::{BRACKET_KEY_BYTES_MAX, WRITE_SET_KEYS_MAX};
use crate::ordered::{Keep, OrderedMapError, PkRef};
use crate::record::MAX_KEY_LEN;
use crate::store::{CellStore, CopyResult, OpError, record_at};

mod count;
mod scratch;
mod walk;

use count::MoveCount;
pub(crate) use scratch::SCRATCH_RETAINED_MAX;
use scratch::{BuildShare, BuildSum, MaintScratch, ScratchMark, Span, Spans};

/// The counters with the window's gauge read now.
fn counters_now(entry: &AttachedIndex) -> IdxCounters {
    IdxCounters { lost_rebuilding: u64::from(entry.lost_rebuild()), ..*entry.counters() }
}

/// Whether a bracket that meets this closed index waits on a walk that
/// runs by itself (ADR-0227 D14's fifth and sixth rows): queued or walking,
/// or parked by its loss with the cell's restart owed. Stopped otherwise:
/// parked by a degrade or a mark, or its rebuild asked, which no cell's
/// own program runs yet (the round's deviation, owner M4.5-S10).
fn window_refusal(state: AttachState, request: RebuildRequest) -> IdxMaintRefusal {
    // The plant: a restart owed answers as a stopped walk.
    let restart = request == RebuildRequest::Restart && !cfg!(inf_canary_ddl_restart_answers_limit);
    if state.is_vetoed() && !restart {
        IdxMaintRefusal::RebuildWindowStopped
    } else {
        IdxMaintRefusal::RebuildWindowWalking
    }
}

/// The attach ordinal inside [`ScratchEntry::ord`]; the two bits
/// above are marks. Every sort, dedup and merge key reads the masked
/// ordinal, so a mark never changes what the diff compares
/// (ADR-0227 D9).
const ORD_MASK: u16 = 0x00FF;
/// The entry's write-set key died at an eviction entry point and its
/// hook already removed what this entry claimed (ADR-0227 D4's
/// "forget"). Compacted out before the commit-half sorts.
const ORD_DEAD: u16 = 0x4000;
/// Another member of the ref's alias group holds this key: the
/// removal is suppressed (ADR-0227 D2 rule 2). Set only after the
/// sort, on every entry of an equal run.
const ORD_HELD: u16 = 0x8000;

const _: () = assert!(INDEXES_PER_NODE_MAX <= ORD_MASK as usize + 1, "ordinal fits its mask");
// Both phases share one key buffer and `ScratchEntry::off` is `u32`.
const _: () = assert!(2 * BRACKET_KEY_BYTES_MAX <= u32::MAX as usize, "offsets fit u32");

/// One scratch entry: an encoded typed key (a range of the phase's
/// byte buffer) and its pk ref, tagged by attach ordinal.
#[derive(Copy, Clone, Debug)]
struct ScratchEntry {
    ord: u16,
    entry_ref: u64,
    off: u32,
    len: u16,
}

const _: () = assert!(size_of::<ScratchEntry>() == 16, "a scratch entry is 16 B");

impl ScratchEntry {
    /// The encoded key this entry spans in `bytes`.
    fn key_in<'a>(&self, bytes: &'a [u8]) -> &'a [u8] {
        &bytes[self.off as usize..self.off as usize + self.len as usize]
    }

    fn ordinal(&self) -> usize {
        usize::from(self.ord & ORD_MASK)
    }

    /// The diff's order: one ref's entries are contiguous, so a
    /// single alias view serves a whole run of removals.
    fn sort_key<'a>(&self, bytes: &'a [u8]) -> (u64, u16, &'a [u8]) {
        (self.entry_ref, self.ord & ORD_MASK, self.key_in(bytes))
    }
}

/// One write-set key of the open bracket: its hash (the prefilter),
/// its bytes (the identity — ADR-0227 D4), the two `old` runs its
/// pre-image evaluated into (the holders', then the building index's),
/// and its admit with the `new` range an image stage holds.
///
/// Each field is as narrow as its bound, so the key stays the 40 B
/// ADR-0227 D10 budgets: `key_len` is at most `MAX_KEY_LEN` = 255; an
/// `old` index is below `BRACKET_ENTRY_CAP` (an [`OldRun`]); `new` keeps
/// `u32` ends because a discarded stage's dead entries stay in it, past
/// the phase's cap.
#[derive(Copy, Clone, Debug)]
struct WriteKey {
    hash: u64,
    key_off: u32,
    new_start: u32,
    new_end: u32,
    /// What the holders' pass charged the key's removal meter, at most the
    /// ceiling 2²², so the building index's pass goes on from it.
    charged: HoldersCharged,
    old: [OldRun; 2],
    key_len: u8,
    /// False for an argv key longer than `MAX_KEY_LEN`: it cannot
    /// name a record, is not copied, and never tests as a member.
    named: bool,
    admit: AdmitState,
    /// The key's record died inside the bracket where D4 covers the
    /// death: a change the bracket's end reads (ADR-0227 D17).
    died: bool,
}

const _: () = assert!(size_of::<WriteKey>() == 40, "a write-set key is 40 B");
const _: () = assert!(MAX_KEY_LEN <= u8::MAX as usize, "a named key's length fits u8");

/// A write key's run of `old` entries, `[first, last]`: empty where `first`
/// is past `last`, as an inclusive range is. `old` takes only what the
/// pre-image phase's sums admit, at most `BRACKET_ENTRY_CAP` = 2¹⁶ entries,
/// so an entry's index fits `u16` where an exclusive end would not.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct OldRun {
    first: u16,
    last: u16,
}

const _: () = assert!(BRACKET_ENTRY_CAP <= u16::MAX as usize + 1, "an old index fits u16");

impl OldRun {
    const EMPTY: OldRun = OldRun { first: 1, last: 0 };

    /// The run `[start, end)` of `old`.
    fn of(start: usize, end: usize) -> OldRun {
        debug_assert!(start <= end, "a run's start is not past its end");
        debug_assert!(end <= BRACKET_ENTRY_CAP, "old holds what its sums took");
        if start == end {
            return OldRun::EMPTY;
        }
        // In range: `end ≤ BRACKET_ENTRY_CAP` = `u16::MAX + 1` (above).
        OldRun { first: start as u16, last: (end - 1) as u16 }
    }

    /// The run as a range of `old`.
    fn range(self) -> core::ops::Range<usize> {
        if self.first > self.last {
            return 0..0;
        }
        usize::from(self.first)..usize::from(self.last) + 1
    }
}

/// One write-set key's admit (ADR-0227 D5): an admit is not a
/// publication. Only the publishing write moves a key to `Published`,
/// and the commit-half applies a stage only there.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum AdmitState {
    /// No admit: the commit-half evaluates the key from the store, and a
    /// key no funnel published re-evaluates to `new ⊆ old`.
    Unadmitted,
    /// An admit returned `Ok`; its record is not written.
    Staged(Stage),
    /// The publishing write ran.
    Published(Stage),
}

/// What an admit staged for its key.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Stage {
    /// The post-image's entries, the key's `new` range (`prospect`,
    /// `admit_move`): the commit-half applies them as staged.
    Image,
    /// One location patched in place (`admit_in_place`): the commit-half
    /// evaluates the post-image, whose bound the admit charged.
    InPlace,
}

/// The store's leave to publish one document (ADR-0227 D5, D13), made
/// only by the open bracket's admits in this module. The record writer
/// takes it by value for a document record, and the in-place lane's
/// version bump takes it: the two writes that mark its keys `Published`.
/// No admit, no publication. Dropped unwritten, its key stays staged and
/// the commit-half drops the stage: no funnel undoes anything.
///
/// One word, so the funnels move it whole, in a register or one store, never
/// through the stack in parts. Its low half is the noted key's slot and its
/// high half the move's source, [`NO_SLOT`] for none; a low half of `NO_SLOT`
/// names no key, and the high half is then the code of the constant it is.
#[must_use = "an admit is taken by the write that publishes it"]
#[repr(transparent)]
pub(crate) struct IdxAdmit(u64);

const _: () = assert!(size_of::<IdxAdmit>() == size_of::<u64>(), "an admit is one word");
const _: () = assert!(align_of::<IdxAdmit>() == align_of::<u64>(), "an admit aligns as a word");

/// The slot no write-set key takes: a write set holds at most
/// `WRITE_SET_KEYS_MAX` keys, its begin refusing the next, so every slot is
/// below it.
const NO_SLOT: u32 = u32::MAX;

const _: () =
    assert!(WRITE_SET_KEYS_MAX <= NO_SLOT as usize, "every write-set slot is below `NO_SLOT`");

/// What an admit's word says.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum AdmitKind {
    /// No index this write maintains: none is live on the store, the
    /// replay dial leaves the record unmaintained (ADR-0227 D7), or a
    /// form change keeps the canonical bytes.
    Unindexed,
    /// The record is rewritten with its document bytes carried verbatim
    /// (`EXPIRE`, `PERSIST`): no entry changes, nothing is staged.
    Unchanged,
    /// A replayed record an admit would refuse: every live index
    /// degraded, and the record applies (ADR-0227 D5's replay arm).
    Degraded,
    /// The noted key's stage; a move's source is published by the same
    /// write.
    Noted { slot: u32, source: Option<u32> },
}

impl IdxAdmit {
    /// The word that says `kind`: the one place an admit is encoded.
    const fn of(kind: AdmitKind) -> IdxAdmit {
        let (slot, high) = match kind {
            AdmitKind::Unindexed => (NO_SLOT, 0),
            AdmitKind::Unchanged => (NO_SLOT, 1),
            AdmitKind::Degraded => (NO_SLOT, 2),
            AdmitKind::Noted { slot, source: Some(source) } => (slot, source),
            // The plant: a moveless admit's high half written 0, a move's
            // source at slot 0.
            AdmitKind::Noted { slot, source: None } => {
                (slot, if cfg!(inf_canary_admit_moveless_word) { 0 } else { NO_SLOT })
            }
        };
        IdxAdmit(((high as u64) << 32) | slot as u64)
    }

    /// What the word says: the one place an admit is decoded.
    fn kind(&self) -> AdmitKind {
        // In range: each half is 32 bits wide.
        let (slot, high) = (self.0 as u32, (self.0 >> 32) as u32);
        match (slot, high) {
            (NO_SLOT, 0) => AdmitKind::Unindexed,
            (NO_SLOT, 1) => AdmitKind::Unchanged,
            (NO_SLOT, code) => {
                debug_assert_eq!(code, 2, "only `IdxAdmit::of` writes an admit's word");
                AdmitKind::Degraded
            }
            (slot, NO_SLOT) => AdmitKind::Noted { slot, source: None },
            (slot, source) => AdmitKind::Noted { slot, source: Some(source) },
        }
    }

    /// Whether the write carries the document's bytes verbatim: the
    /// writer checks that it does.
    pub(crate) fn is_unchanged(&self) -> bool {
        self.kind() == AdmitKind::Unchanged
    }
}

impl core::fmt::Debug for IdxAdmit {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("IdxAdmit").field(&self.kind()).finish()
    }
}

/// `admit_in_place`'s answer: the lane goes on with its admit, or it
/// declines at a cap and the general lane's `prospect` decides exactly.
#[derive(Debug)]
pub(crate) enum InPlaceAdmit {
    Open(IdxAdmit),
    Declined,
}

/// Who asks an admit: a live command, which a refusal answers, or a
/// replayed record, which recovery cannot refuse (ADR-0227 D5, D7).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum AdmitLane {
    Live,
    Replay,
}

/// How a dying record relates to the open bracket's write set.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum WriteSetHit {
    /// The full key is a write-set key.
    Key,
    /// Only the hash matched: an alias of a write-set key.
    HashOnly,
    Miss,
}

/// Which indexes a record death must run its hook for (ADR-0227
/// D4's table, decided once from entry point, full key, prune mask).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum DeathHook {
    /// A write-set key dying in its own command body with no prune:
    /// the bracket's diff owns the change.
    Covered,
    /// Every attached index.
    All,
    /// Only the indexes in this mask — the bracket's pruned ones,
    /// which have no `old` and will get no `new` (the void prune).
    Masked(u64),
}

/// What the alias enumeration and a member's evaluation read: the
/// record table, the records, the documents and the keyed hasher.
#[derive(Copy, Clone)]
pub(crate) struct AliasCtx<'a> {
    pub(crate) arena: &'a inf_alloc::Arena,
    pub(crate) index: &'a Index,
    pub(crate) docs: &'a doc::DocStore,
    pub(crate) hasher: KeyHasher,
}

impl AliasCtx<'_> {
    /// One record fetch: is the fragment match at `addr` a write-set
    /// key (`excluded`, by full key — cheaper than the keyed hash,
    /// and in the common one-member group the only match there is),
    /// an alias of `hash`, or a 22-bit neighbour.
    fn inspect(
        &self,
        addr: inf_alloc::ArenaAddr,
        hash: u64,
        excluded: impl FnOnce(&[u8]) -> bool,
    ) -> Candidate {
        let key = record_at(self.arena, addr).key();
        if excluded(key) {
            Candidate::Excluded
        } else if self.hasher.hash(key) == hash {
            Candidate::Alias
        } else {
            Candidate::Neighbour
        }
    }

    fn doc_root(&self, addr: inf_alloc::ArenaAddr) -> Option<MatchValue<'_>> {
        let len = record_at(self.arena, addr).encoded_len();
        doc::doc_root_at(self.arena, self.docs, addr, len)
    }
}

/// An insert half's meter: a live prospect's and a move's count are the
/// namespace's B; a tail's states and the in-place lane's meet the ceiling,
/// never B (ADR-0227 D15 and its move, D19). The plants: the in-place lane,
/// or a tail, meets B; a move's count meets the ceiling.
fn insert_meter(site: Site, caps: &MaintLimits) -> StateMeter {
    let at_b = site == Site::Prospect
        || (site == Site::Move && !cfg!(inf_canary_move_at_ceiling))
        || (site == Site::InPlace && cfg!(inf_canary_patch_at_namespace))
        || (site == Site::Replay && cfg!(inf_canary_replay_at_namespace));
    if at_b { StateMeter::insert(caps.insert_entries_max) } else { StateMeter::insert_unchanged() }
}

/// Whether `buf` already owns room for `additional` more: growth within it
/// allocates nothing, so nothing can refuse it.
fn owns<T>(buf: &Vec<T>, additional: usize) -> bool {
    buf.capacity() - buf.len() >= additional
}

/// Grows a scratch buffer fallibly (ADR-0227 D10): capacity the
/// bracket already owns is free; anything more is a `try_reserve`,
/// and the `idx_scratch_refuse` fault point stands in for its failure.
fn grow<T>(buf: &mut Vec<T>, additional: usize) -> Result<(), IdxMaintRefusal> {
    grow_at(buf, additional, Growth::Held)
}

/// Whose growth a scratch buffer's is: the fault point that stands in for
/// the allocator's refusal of it.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) enum Growth {
    /// The held share's, a death's and a walk's: `idx_scratch_refuse`.
    Held,
    /// A never-kept builder's share at step 1: `idx_new_side_build_refuse`.
    BuildStep1,
    /// The same at step 4: `idx_admit_build_refuse`.
    BuildStep4,
}

impl Growth {
    fn refused(self) -> bool {
        match self {
            Growth::Held => fault::fire(crate::fault::IDX_SCRATCH_REFUSE),
            Growth::BuildStep1 => fault::fire(crate::fault::IDX_NEW_SIDE_BUILD_REFUSE),
            Growth::BuildStep4 => fault::fire(crate::fault::IDX_ADMIT_BUILD_REFUSE),
        }
    }
}

/// `grow`, `growth`'s fault point standing in for the allocator's refusal.
fn grow_at<T>(buf: &mut Vec<T>, additional: usize, growth: Growth) -> Result<(), IdxMaintRefusal> {
    if owns(buf, additional) {
        return Ok(());
    }
    if growth.refused() {
        return Err(IdxMaintRefusal::ReserveMemory);
    }
    buf.try_reserve(additional).map_err(|_| IdxMaintRefusal::ReserveMemory)
}

/// Appends one encoded key to a phase's set, under the caps its sums
/// hold and fallible growth.
fn push_entry(
    bufs: (&mut Vec<u8>, &mut Vec<ScratchEntry>),
    sums: (&mut PhaseSums, &MaintLimits),
    encoded: &[u8],
    ord: u16,
    hash: u64,
) -> Result<(), EvalStop> {
    push_entry_at(bufs, sums, (encoded, ord, hash), Growth::Held)
}

/// `push_entry` under `growth`'s fault point.
fn push_entry_at(
    (bytes, list): (&mut Vec<u8>, &mut Vec<ScratchEntry>),
    (sums, limits): (&mut PhaseSums, &MaintLimits),
    (encoded, ord, hash): (&[u8], u16, u64),
    growth: Growth,
) -> Result<(), EvalStop> {
    sums.take(encoded.len(), limits)?;
    let grown = grow_at(bytes, encoded.len(), growth).and_then(|()| grow_at(list, 1, growth));
    if grown.is_err() {
        // The take is undone: what the sums hold is what was pushed.
        *sums = PhaseSums { entries: sums.entries - 1, key_bytes: sums.key_bytes - encoded.len() };
        return Err(EvalStop::Scratch);
    }
    // In range: both phases together stay under `u32::MAX` (above).
    let off = bytes.len() as u32;
    bytes.extend_from_slice(encoded);
    list.push(ScratchEntry { ord, entry_ref: hash, off, len: encoded.len() as u16 });
    Ok(())
}

/// Marks *held* every entry of `list` equal to `(ord, key)` — the
/// whole equal run, because the diff's dedup keeps a run's last and
/// a mark on one duplicate could be the one it drops — and returns
/// how many it marked. A run is marked whole, so a held first entry
/// is a held run: a member that repeats the value costs one probe,
/// never the run again (N × N marks for N repeats on both sides).
/// `list` is sorted by `(ord, key)` within one ref.
fn mark_held(list: &mut [ScratchEntry], bytes: &[u8], ord: u16, key: &[u8]) -> u64 {
    let probe = (ord, key);
    let start = list.partition_point(|e| (e.ord & ORD_MASK, e.key_in(bytes)) < probe);
    let mut marked = 0u64;
    for entry in &mut list[start..] {
        if (entry.ord & ORD_MASK, entry.key_in(bytes)) != probe {
            break;
        }
        if entry.ord & ORD_HELD != 0 && !cfg!(inf_canary_held_remark) {
            break;
        }
        entry.ord |= ORD_HELD;
        marked += 1;
        if cfg!(inf_canary_held_on_one) {
            break;
        }
    }
    marked
}

/// One admit's reservation while its trees are taken (ADR-0227 D5, I3):
/// dropped unkept, every tree it reserved gives back this admit's share,
/// so a refusal returns what the admit took before its `Err` leaves.
struct Taking<'a> {
    table: &'a mut AttachTable,
    taken: u64,
    /// Chunks the trees' shares allocated, a refused one's included.
    chunks: u64,
}

impl Taking<'_> {
    /// `ins` inserts' need on the tree at `ord`. The fault point stands in
    /// for the allocator's refusal once the tree's share is held, so a
    /// planted refusal gives back this tree's share too.
    fn reserve(&mut self, ord: usize, ins: NonZeroU32) -> Result<(), EvalStop> {
        let tree = self.table.tree_at(ord);
        let taken = tree.reserve(ins).map_err(reserve_stop)?;
        self.taken |= 1 << ord;
        self.chunks += u64::from(taken);
        if fault::fire(crate::fault::IDX_RESERVE_REFUSE) {
            return Err(EvalStop::Capacity);
        }
        Ok(())
    }

    /// The share at `ord` this admit took, given back: a building index's
    /// whose shortage is its own stop.
    fn give_back(&mut self, ord: usize) {
        if self.taken & (1 << ord) != 0 {
            self.table.tree_at(ord).undo();
            self.taken &= !(1 << ord);
        }
    }

    /// A held share at `ord` that no insert reaches any more: its need
    /// falls to nothing, and a refusal later in this admit restores it.
    fn relax(&mut self, ord: usize) {
        self.table.tree_at(ord).relax();
        self.taken |= 1 << ord;
    }

    /// The admit holds what it took: the mask of the trees it reserved.
    fn keep(mut self) -> u64 {
        core::mem::take(&mut self.taken)
    }
}

impl Drop for Taking<'_> {
    fn drop(&mut self) {
        for ord in self.table.ordinals(self.taken) {
            self.table.tree_at(ord).undo();
        }
    }
}

/// The site an admit's reservation is judged at: the live lane's stage, or
/// a replay.
fn admit_site(lane: AdmitLane, stage: Stage) -> Site {
    match (lane, stage) {
        (AdmitLane::Live, Stage::Image) => Site::Prospect,
        (AdmitLane::Live, Stage::InPlace) => Site::InPlace,
        (AdmitLane::Replay, Stage::Image | Stage::InPlace) => Site::Replay,
    }
}

/// A tree's refusal as the stop it is: memory, or ids.
fn reserve_stop(refused: OrderedMapError) -> EvalStop {
    match refused {
        OrderedMapError::NoMemory => EvalStop::Capacity,
        OrderedMapError::NodeLimit | OrderedMapError::HeapFull => EvalStop::Ids,
    }
}

/// The inserts a bracket's stages can make, per attach ordinal, when a
/// participating tree gains at least one: only this asks a tree for
/// capacity, so a diff with no insert is never refused for it (I6). The
/// admit that reads it builds it in its own frame and lends it: it is 256
/// bytes, and a move would copy them. A slot is read at an ordinal a walk
/// over the participating set yields; it has no walk of its own.
struct Inserts([u32; INDEXES_PER_NODE_MAX]);

impl Inserts {
    fn new() -> Inserts {
        Inserts([0; INDEXES_PER_NODE_MAX])
    }

    /// One more insert the diff can make into the tree at `ord`.
    fn add(&mut self, ord: usize) {
        self.0[ord] += 1;
    }

    /// The inserts the diff can make into the tree at `ord`.
    fn at(&self, ord: usize) -> u32 {
        self.0[ord]
    }
}

/// Step 1's two passes over the write set (ADR-0227 D15): the holders, then
/// the building index on what they left of each key's meter.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum OldPass {
    Holders,
    Building,
}

/// One key's measure in a pass of step 1.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum OldEnd {
    Fits,
    /// The building index stopped: noted, its rows cut (ADR-0227 D17).
    Noted(Noted),
    /// A holder's removal meter spent: the sweep (ADR-0227 D12).
    Swept,
}

/// The building index a bracket noted, and its stop's cause.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct Noted {
    ord: u8,
    cause: StopCause,
}

/// A commit-half evaluation's end: it fits (a building index's stop parked
/// it), or a holder's stop swept the participating set (ADR-0227 D15).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum CommitEnd {
    Fits,
    Swept,
}

/// One state's insert half at step 4: it fits, the in-place lane
/// declines to `prospect`, or the building index's stop is noted.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum InsertEnd {
    Fits,
    Declined,
    Noted(Noted),
}

/// Stops each index whose bit `mask` sets, with `cause`.
fn stop_set(table: &mut AttachTable, mask: u64, cause: StopCause) {
    for ord in table.ordinals(mask) {
        table.stop(ord, cause);
    }
}

/// Closes the reservation of every tree whose bit `reserved` sets.
fn close_trees(table: &mut AttachTable, reserved: u64, keep: Keep) {
    for ord in table.ordinals(reserved) {
        table.tree_at(ord).close(keep);
    }
}

fn shrink_past<T>(buf: &mut Vec<T>, retain: usize) {
    if buf.capacity() > retain {
        buf.shrink_to(retain);
    }
}

/// The attach block: this store's live indexes and their trees, the
/// bracket scratch, and the one cached branch the zero-index write
/// path pays (ADR-0072 D2).
#[derive(Default)]
pub(crate) struct CellIndexes {
    /// The entries, their states and trees (`attach.rs`).
    table: AttachTable,
    /// Cached `!entries.is_empty()` — the write path's one branch.
    active: bool,
    /// Replay-time maintenance dial (ADR-0227 D7): `None` (boot
    /// default) — replay does not maintain; the no-sidecar path
    /// rebuilds via S05. S06's sidecar load arms `CatchUp`.
    replay: Option<MaintMode>,
    scratch: MaintScratch,
    /// Store-scoped counters (population: this cell's store) — the
    /// events that belong to a death or a bracket, not to one index.
    store_counters: IdxCounters,
    /// The cell this store belongs to: its guard sits beside this
    /// store's open mark (`scratch.open`), and the store reads both. A
    /// store made alone is a cell of its own until its keyspace joins it.
    cell: CellTrees,
    /// This store entered the cell's guard and has not exited it.
    guard_entered: bool,
    /// B, the bracket's caps (ADR-0227 D15) and a walk's units a tick (D20).
    limits: MaintLimits,
}

impl CellIndexes {
    /// Empty attach block (cell-boot state: no indexes attached).
    pub(crate) fn new() -> CellIndexes {
        CellIndexes::default()
    }

    /// The zero-index fast path: one predictable branch.
    #[inline]
    pub(crate) fn is_active(&self) -> bool {
        self.active
    }

    /// Makes this store one of `cell`'s: their guard is one.
    pub(crate) fn join_cell(&mut self, cell: &CellTrees) {
        debug_assert!(!self.guard_entered, "a store joins its cell before any bracket");
        self.cell = cell.clone();
    }

    /// Coverage for a record dying **anywhere but an eviction entry
    /// point** (ADR-0227 D4): decided once, from the full key and the
    /// prune mask. A void prune clears the mask here, and the
    /// unmasked indexes join the participating set in the same step.
    pub(crate) fn death_hook_wanted(&mut self, hash: u64, key: &[u8]) -> DeathHook {
        let hook = self.covering_hook(hash, key);
        // A covered death is a change the bracket's end reads, the void
        // prune's too (ADR-0227 D17). The record is freed whatever follows.
        if self.scratch.open && matches!(hook, DeathHook::Covered | DeathHook::Masked(_)) {
            self.scratch.mark_died(hash, key);
        }
        hook
    }

    /// The hook a death or an overwrite of `key` in a command body runs
    /// (ADR-0227 D4): none where the open bracket covers its full key, the
    /// masked indexes alone where that voids the prune, else every index.
    fn covering_hook(&mut self, hash: u64, key: &[u8]) -> DeathHook {
        if !self.active {
            return DeathHook::Covered;
        }
        if !self.scratch.open {
            return DeathHook::All;
        }
        match self.scratch.write_set_hit(hash, key) {
            WriteSetHit::Key => {
                if self.scratch.prune_mask == 0 || cfg!(inf_canary_prune_survives_death) {
                    return DeathHook::Covered;
                }
                self.store_counters.prune_void += 1;
                DeathHook::Masked(self.clear_prune_mask())
            }
            WriteSetHit::HashOnly => {
                self.store_counters.cover_alias += 1;
                DeathHook::All
            }
            WriteSetHit::Miss => {
                // ADR-0227 D4's premise: no record outside the write
                // set dies in a command body. A release violation
                // still takes the safe row — the hook runs.
                debug_assert!(false, "a record outside the write set died inside a bracket");
                DeathHook::All
            }
        }
    }

    /// Coverage for a document overwritten by a value that is not a
    /// document (ADR-0227 D4's overwrite row), asked once the write
    /// can no longer fail: the death's own decision, since the old
    /// document's entries leave exactly as a dying one's, and a covered
    /// overwrite is a change the bracket's end reads, since no admit
    /// publishes a string (ADR-0227 D4, D17). A hook that runs is counted.
    pub(crate) fn overwrite_hook_wanted(&mut self, hash: u64, key: &[u8]) -> DeathHook {
        // The plant: an overwrite is not a death, and its change goes unmarked.
        let hook = if cfg!(inf_canary_overwrite_not_a_death) {
            self.covering_hook(hash, key)
        } else {
            self.death_hook_wanted(hash, key)
        };
        if hook != DeathHook::Covered {
            self.store_counters.cover_overwrite += 1;
        }
        hook
    }

    /// A record dying at an **eviction entry point** is never covered
    /// (ADR-0227 D4): its hook runs. When its full key is in the open
    /// bracket's write set, the bracket forgets what `old` claimed
    /// for it — the hook is about to remove exactly that — and the
    /// prune is void.
    pub(crate) fn note_uncovered_death(&mut self, hash: u64, key: &[u8]) -> DeathHook {
        if !self.active {
            return DeathHook::Covered;
        }
        if !self.scratch.open {
            return DeathHook::All;
        }
        match self.scratch.write_set_hit(hash, key) {
            WriteSetHit::Key if cfg!(inf_canary_gate_covered) => return DeathHook::Covered,
            WriteSetHit::Key => {
                self.scratch.forget_old_of(hash, key);
                self.clear_prune_mask();
                self.store_counters.gate_forget += 1;
            }
            WriteSetHit::HashOnly => self.store_counters.cover_alias += 1,
            WriteSetHit::Miss => {}
        }
        DeathHook::All
    }

    /// Voids the prune: returns the mask that was set; the unmasked
    /// measured indexes join `participating` (ADR-0227 D12 — the
    /// commit-half is about to evaluate them).
    fn clear_prune_mask(&mut self) -> u64 {
        let mask = core::mem::take(&mut self.scratch.prune_mask);
        let mut plan = self.table.plan(Half::Hook(HookSet::Masked(mask)));
        while let Some(index) = self.table.next(&mut plan) {
            self.scratch.participating |= 1 << index.ord();
        }
        mask
    }

    #[inline]
    pub(crate) fn bracket_open(&self) -> bool {
        self.scratch.open
    }

    /// Room for one more attach entry, fallibly: a `CREATE`'s validate leg
    /// (ADR-0216 D3).
    pub(crate) fn try_reserve_one(&mut self) -> Result<(), std::collections::TryReserveError> {
        self.table.try_reserve_one()
    }

    /// Installs one index queued (a `CREATE`'s apply, a boot's seed or a
    /// store's materialization), kept where the catalog held it `Ready`.
    /// `program_bytes` passed the ADR-0216 D11.4 gauntlet upstream —
    /// failure here is a violated invariant.
    pub(crate) fn install(
        &mut self,
        (id, generation, key_type): (IndexId, u64, IndexKeyType),
        program_bytes: &[u8],
        kept: bool,
        issuer: &mut InstanceIssuer,
        trees: &CellTrees,
    ) {
        debug_assert!(self.table.len() < INDEXES_PER_NODE_MAX);
        debug_assert!(!self.scratch.open, "no bracket mark stands at a DDL apply");
        let program =
            PathProgram::from_bytes(program_bytes).expect("registry validated the program");
        self.table.install((id, generation, key_type), program, kept, issuer, trees);
        self.active = true;
    }

    /// Removes one index and its tree inline: tests alone (a `DROP`
    /// detaches into a reclaim slot, ADR-0216 D9).
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn remove(&mut self, id: IndexId) {
        debug_assert!(!self.scratch.open, "no bracket mark stands at a DDL apply");
        self.table.remove(id);
        self.active = self.table.len() > 0;
    }

    /// `DROP`'s detach: the entry goes and its tree, emptied in place, is
    /// the caller's, for the cell's reclaim queue (ADR-0216 D9).
    pub(crate) fn detach(&mut self, id: IndexId, issuer: &mut InstanceIssuer) -> Option<IndexTree> {
        debug_assert!(!self.scratch.open, "no bracket mark stands at a DDL apply");
        let tree = self.table.detach(id, issuer);
        self.active = self.table.len() > 0;
        tree
    }

    /// The marked trees' ordinals.
    fn mask(&self) -> u64 {
        self.table.marks_mask()
    }

    /// The marked trees.
    pub(crate) fn marked(&self) -> impl Iterator<Item = IndexId> {
        let marked = self.table.ordinals(self.mask());
        marked.filter_map(|ord| self.table.entries().nth(ord).map(|e| e.id()))
    }

    /// One trim step of `id`'s tree; answers the allocations freed.
    pub(crate) fn trim_step(&mut self, id: IndexId, budget: u32) -> u32 {
        self.table.trim_step(id, budget)
    }

    /// Every attached tree.
    pub(crate) fn trees(&self) -> impl Iterator<Item = (IndexId, &IndexTree)> {
        self.table.trees()
    }

    /// Empties every tree, keeping declarations and states (`FLUSH*` —
    /// the whole-namespace truncate hook, ADR-0072 D6).
    pub(crate) fn truncate_all(&mut self, issuer: &mut InstanceIssuer) {
        self.table.truncate_all(issuer);
    }

    /// Queues `id` again: a `REBUILD`'s apply (the catalog bumped the
    /// generation) or the cell's restart of a loss. The window stays: a
    /// lost bracket's index reopens only where the walk this starts ends
    /// (ADR-0216 D3, D6).
    pub(crate) fn requeue(&mut self, id: IndexId, how: Requeue, issuer: &mut InstanceIssuer) {
        self.table.requeue(id, how, issuer);
    }

    /// `id`'s state on this store.
    pub(crate) fn state(&self, id: IndexId) -> Option<AttachState> {
        self.table.state(id)
    }

    /// The one way into `Building` (ADR-0227 D16).
    pub(crate) fn begin_walk(&mut self, id: IndexId) -> WalkBegin {
        self.table.begin_walk(id)
    }

    /// The walk `token` of `id` ended: converged (ADR-0216 D7).
    pub(crate) fn walk_ends(&mut self, id: IndexId, token: WalkToken, staged: u64) -> WalkEnd {
        self.table.walk_ends(id, token, staged)
    }

    /// Whether the walk `token` still walks its index here.
    pub(crate) fn walking(&self, token: WalkToken) -> bool {
        self.table.walking(token)
    }

    /// The walks parked here since the tick last took the count.
    pub(crate) fn take_parked(&mut self) -> u32 {
        self.table.take_parked()
    }

    /// This store's turn, its entries read once (ADR-0227 D16): `has_job`
    /// names the indexes that have a job.
    pub(crate) fn turn(&self, has_job: impl Fn(IndexId) -> bool) -> StoreTurn {
        self.table.turn(has_job)
    }

    /// A stop mark of `(id, generation)` read by the cell's tick.
    pub(crate) fn park_by_mark(
        &mut self,
        (id, generation): (IndexId, u64),
        marker: inf_foundation::CellId,
        issuer: &mut InstanceIssuer,
    ) -> bool {
        self.table.park_by_mark(id, generation, marker, issuer)
    }

    /// `finish_load`, `commit_ready` (ADR-0227 D19).
    pub(crate) fn mark_loaded(&mut self, id: IndexId) {
        self.table.mark_loaded(id);
    }

    pub(crate) fn commit_loaded(&mut self, id: IndexId) {
        self.table.commit_loaded(id);
    }

    pub(crate) fn discharge(&mut self, id: IndexId, issuer: &mut InstanceIssuer) -> bool {
        self.table.discharge(id, issuer)
    }

    /// Tests and benches: `id` converges at once.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn set_converged(&mut self, id: IndexId) {
        self.table.set_converged(id);
    }

    /// The rebuild a lost bracket asked for `id`.
    pub(crate) fn rebuild_request(&self, id: IndexId) -> Option<RebuildRequest> {
        self.table.entry(id).map(|e| e.rebuild())
    }

    /// Settles each request a loss left owed, by the replica's state at that
    /// loss (ADR-0227 D13 step 3): a replica `Ready` asks for the node-wide
    /// rebuild; a walk the loss parked is the cell's to restart.
    pub(crate) fn settle_rebuild_requests(&mut self, replica_ready: impl Fn(IndexId) -> bool) {
        if self.table.lost() == 0 {
            return;
        }
        self.table.settle_requests(replica_ready);
    }

    /// A mark's read of this store's copy (ADR-0227 D21 rules 1, 2).
    pub(crate) fn note_spared(&mut self, id: IndexId, generation: u64) {
        self.table.note_spared(id, generation);
    }

    pub(crate) fn note_mark_parked(&mut self, id: IndexId) {
        self.table.note_mark_parked(id);
    }

    /// `id`'s attach entry, for what reads no program or tree.
    pub(crate) fn attached(&self, id: IndexId) -> Option<&AttachedIndex> {
        self.table.entry(id)
    }

    /// The tick's restarts (ADR-0216 D5): answers how many it queued.
    pub(crate) fn restart_owed(&mut self, issuer: &mut InstanceIssuer) -> u32 {
        self.table.restart_owed(issuer)
    }

    /// Arms or disarms replay-time maintenance (ADR-0227 D7).
    pub(crate) fn set_replay_maintenance(&mut self, mode: Option<MaintMode>) {
        self.replay = mode;
    }

    pub(crate) fn replay_mode(&self) -> Option<MaintMode> {
        self.replay
    }

    /// What this store's maintenance measures under (ADR-0227 D15, D20).
    pub(crate) fn limits(&self) -> MaintLimits {
        self.limits
    }

    /// Stops every index of `plan`: the replay-refusal backstop
    /// (recovery cannot refuse a record) and a hook's `Over` (ADR-0227
    /// D9), whose dying document may hold keys in any of them.
    fn stop_plan(&mut self, half: Half, cause: StopCause) {
        let mut plan = self.table.plan(half);
        let mut ords = 0u64;
        while let Some(index) = self.table.next(&mut plan) {
            ords |= 1 << index.ord();
        }
        self.stop_mask(ords, cause);
    }

    /// Stops each index whose bit `mask` sets.
    fn stop_mask(&mut self, mask: u64, cause: StopCause) {
        stop_set(&mut self.table, mask, cause);
    }

    /// Unit tests: every index vetoed, as a replay's discard leaves it.
    #[cfg(test)]
    pub(crate) fn veto_all_for_test(&mut self) {
        let ids: Vec<IndexId> = self.table.entries().map(|e| e.id()).collect();
        for id in ids {
            if self.table.state(id) == Some(AttachState::Queued) {
                self.table.mark_loaded(id);
            }
        }
        self.table.discard_loaded();
        self.stop_plan(Half::Removal(0), StopCause::Sweep);
    }

    /// The serving veto: `Some(true)` while parked or vetoed.
    pub(crate) fn is_vetoed(&self, id: IndexId) -> Option<bool> {
        self.table.state(id).map(AttachState::is_vetoed)
    }

    pub(crate) fn tree(&self, id: IndexId) -> Option<&IndexTree> {
        self.table.tree(id)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn tree_mut(&mut self, id: IndexId) -> Option<&mut MarkedTree> {
        self.table.tree_mut(id)
    }

    /// The sidecar's stream into a queued tree (ADR-0078 D6).
    pub(crate) fn load_tree(&mut self, id: IndexId) -> Option<&mut MarkedTree> {
        self.table.load_tree(id)
    }

    /// Sidecar-eligible indexes on this store (M4.5-S06, ADR-0078
    /// D1): converged only — a building tree is incomplete in a way no
    /// reader can repair, and a vetoed tree's contents are suspect by the
    /// veto's own definition. Rows: `(id, generation, fixed8, entries)`.
    pub(crate) fn sidecar_candidates(&self) -> Vec<(IndexId, u64, bool, u64)> {
        self.table.converged_trees().collect()
    }

    /// Whether `(id, generation)` is still sidecar-eligible — the
    /// checkpoint driver re-checks between slices and abandons the
    /// stream (no FINAL) on any change (ADR-0078 D1).
    pub(crate) fn sidecar_eligible(&self, id: IndexId, generation: u64) -> bool {
        self.table.converged_trees().any(|(i, g, _, _)| i == id && g == generation)
    }

    /// Empties one queued tree, its state as it was — the sidecar
    /// loader's body-class discard (ADR-0078 D6).
    pub(crate) fn reset_tree_contents(&mut self, id: IndexId, issuer: &mut InstanceIssuer) {
        self.table.empty_queued(id, issuer);
    }

    pub(crate) fn counters(&self, id: IndexId) -> Option<IdxCounters> {
        self.table.entry(id).map(counters_now)
    }

    pub(crate) fn counters_fold(&self) -> IdxCounters {
        let mut total = self.store_counters;
        total.attach_defects += self.table.defects();
        for entry in self.table.entries() {
            total.absorb(&counters_now(entry));
        }
        total
    }

    /// L5 fold of every attached tree (the S03 `idx_*` domains — the
    /// source moved here by ADR-0227 D1, values unchanged).
    pub(crate) fn memory(&self) -> IndexMemory {
        let mut total = IndexMemory::default();
        for (_, tree) in self.trees() {
            total.absorb(tree.memory());
        }
        total
    }

    // ---- the bracket (ADR-0227's table 1, per-store halves) ----

    /// Enters the cell's guard for one bracket's span (ADR-0227 D13).
    /// While a span is live a begin at any site is refused, and the open
    /// bracket and its scratch stay as they were.
    fn enter(&mut self) -> Result<(), IdxMaintRefusal> {
        if self.cell.guard_held() && !cfg!(inf_canary_begin_wipes_open) {
            return Err(IdxMaintRefusal::NoBracket);
        }
        self.cell.set_guard(true);
        self.guard_entered = true;
        Ok(())
    }

    /// The guard's exit: a mark still set is a bracket whose commit did
    /// not run, lost here, before any other command runs on the cell.
    fn exit(&mut self) {
        debug_assert!(self.guard_entered, "a guard's exit without its enter");
        // The plant: the exit does not look, and the loss waits for the
        // store's next begin, the backstop.
        if self.scratch.open && !cfg!(inf_canary_guard_exit_misses) {
            self.lose_bracket();
        }
        self.guard_entered = false;
        self.cell.set_guard(false);
    }

    /// The begin after a mark no exit cleared is the backstop for an
    /// exit that did not look (ADR-0227 D13): the open bracket is lost.
    fn begin(&mut self) {
        debug_assert!(self.guard_entered, "every begin site holds the cell's guard");
        if self.scratch.open && !cfg!(inf_canary_begin_wipes_open) {
            self.lose_bracket();
        }
        self.clear_scratch();
    }

    /// A bracket that ended without its commit (ADR-0227 D13's lost
    /// path): the entries of the keys it noted may be stale in every index
    /// it took part in (D12's set, widened by a death of a noted key), so
    /// each closes here for reads and writes and its rebuild is owed; the
    /// scratch is discarded and the mark cleared. Nothing degrades.
    fn lose_bracket(&mut self) {
        debug_assert!(self.scratch.open, "only an open bracket is lost");
        self.store_counters.bracket_lost += 1;
        // D13's lost set: the noted index's entries may be stale too. The
        // plant: the note is forgotten, and the noted build walks on.
        let noted = if cfg!(inf_canary_loss_forgets_note) { 0 } else { self.scratch.noted_mask() };
        let lost = self.scratch.participating | noted;
        self.stop_mask(lost, StopCause::Loss);
        self.clear_scratch();
    }

    /// The window at `begin` (ADR-0227 D13): a bracket that meets
    /// an index a loss closed is refused before anything is evaluated. It
    /// meets every closed index but those its prune proves untouched
    /// (`pruned`: the single-key path mutation of a live document, D6);
    /// one that meets none opens as usual. A stopped index among those it
    /// meets makes the refusal stopped: retrying waits on it too.
    fn window(&mut self, pruned: Option<&PathMutation>) -> Result<(), IdxMaintRefusal> {
        if self.table.lost() == 0 {
            return Ok(());
        }
        let mut refusal = None;
        for ord in self.table.ordinals(self.table.lost()) {
            // The plant: the window refuses the whole store.
            let untouched = !cfg!(inf_canary_window_refuses_store)
                && pruned.is_some_and(|path| self.table.disjoint(ord, path));
            if untouched {
                continue;
            }
            if refusal != Some(IdxMaintRefusal::RebuildWindowStopped) {
                let request = self.table.request_at(ord);
                refusal = Some(window_refusal(self.table.state_at(ord), request));
            }
        }
        match refusal {
            None => Ok(()),
            Some(refusal) => {
                self.store_counters.window_refused += 1;
                Err(refusal)
            }
        }
    }

    fn clear_scratch(&mut self) {
        // Every exit but a published commit's: what the reservation took
        // goes back whole (ADR-0227 D5's release).
        self.close_reservation(Keep::Nothing);
        let scratch = &mut self.scratch;
        scratch.open = false;
        scratch.bytes.clear();
        scratch.old.clear();
        scratch.new.clear();
        scratch.old_sums = PhaseSums::default();
        scratch.new_sums = PhaseSums::default();
        scratch.noted = None;
        scratch.build = None;
        scratch.write_keys.clear();
        scratch.write_key_bytes.clear();
        scratch.write_keys_sorted = false;
        scratch.prune_mask = 0;
        scratch.participating = 0;
        scratch.shrink_bracket();
        // A bracket never closes inside a death hook, so the death
        // side is already released: the whole bound holds here.
        debug_assert!(scratch.retained_bytes() <= SCRATCH_RETAINED_MAX);
        debug_assert!(scratch.write_set_retained() <= SCRATCH_RETAIN_BYTES);
    }

    /// Capacity the write-set table retains (test probe for D10's
    /// own row; `scratch_bytes` is the aggregate).
    #[cfg(test)]
    pub(crate) fn write_set_retained(&self) -> usize {
        self.scratch.write_set_retained()
    }

    /// Retained scratch capacity — folded into the store's
    /// `doc_scratch_bytes` (ADR-0227 D10: bounded and attributed).
    pub(crate) fn scratch_bytes(&self) -> u64 {
        self.scratch.retained_bytes()
    }

    /// Computes and records the prune mask for a path-scoped
    /// mutation on an existing document (ADR-0227 D6): bit set ⇒
    /// provably disjoint ⇒ both evaluations skipped.
    fn set_prune_mask(&mut self, mutation: &PathMutation) {
        let mut mask = 0u64;
        let mut plan = self.table.plan(Half::Removal(0));
        while let Some(mut index) = self.table.next(&mut plan) {
            let ord = index.ord();
            let (program, _, counters) = index.parts();
            if programs_disjoint(mutation, program) {
                mask |= 1 << ord;
                counters.maint_prunes += 1;
            }
        }
        self.scratch.prune_mask = mask;
    }

    /// The participating set, whole, before anything is evaluated
    /// (ADR-0227 D12): every live, non-degraded, non-pruned index —
    /// whatever the pre-image, so a create that floods index *i*
    /// degrades the indexes after *i* too.
    fn set_participating(&mut self) {
        if cfg!(inf_canary_lazy_participation) {
            return;
        }
        self.scratch.participating = self.plan_mask(Half::Removal(self.scratch.prune_mask));
    }

    /// One write key's pre-image in one of step 1's passes (ADR-0227 D15):
    /// the holders on a removal meter, or the building index on what they
    /// left of it; its run of `old` and the holders' charge written. `root`
    /// is `None` for absent keys and non-document records.
    fn collect_old(
        &mut self,
        pass: OldPass,
        slot: usize,
        root: Option<MatchValue<'_>>,
        max_matches: u32,
    ) -> Result<OldEnd, IdxMaintRefusal> {
        let wk = self.scratch.write_keys[slot];
        let start = self.scratch.old.len();
        let mut meter = match pass {
            OldPass::Holders => StateMeter::removal(&self.limits),
            OldPass::Building => StateMeter::removal_after(&self.limits, wk.charged),
        };
        let measured = match root {
            Some(root) => self.measure_old(pass, wk.hash, root, &mut meter, max_matches),
            None => Ok(OldEnd::Fits),
        };
        let run = OldRun::of(start, self.scratch.old.len());
        let wk = &mut self.scratch.write_keys[slot];
        match pass {
            OldPass::Holders => {
                wk.old[0] = run;
                wk.charged = meter.holders_charged();
            }
            OldPass::Building => wk.old[1] = run,
        }
        measured
    }

    /// One key's run of a step-1 pass, and its end's consequence: a note
    /// is the builder's leaving, its rows of every key cut (ADR-0227 D17);
    /// a holder's spent meter sweeps the participating set (D12). The end
    /// is returned: a note ends the pass.
    fn collect_step1(
        &mut self,
        pass: OldPass,
        slot: usize,
        root: Option<MatchValue<'_>>,
        max_matches: u32,
    ) -> Result<OldEnd, IdxMaintRefusal> {
        let end = self.collect_old(pass, slot, root, max_matches)?;
        match end {
            OldEnd::Fits => {}
            OldEnd::Noted(noted) => {
                // The plant: the note parks the build at once, whatever the
                // command then changes.
                if cfg!(inf_canary_note_parks_at_open) {
                    self.table.stop(usize::from(noted.ord), noted.cause);
                }
                debug_assert!(self.scratch.build.is_some_and(|b| b.ord == noted.ord));
                self.build_leaves(noted.cause);
            }
            OldEnd::Swept => {
                // I-M: a stored state fits its holders, at most B, so only
                // a test's lowered removal start reaches this (ADR-0227 D15),
                // or a replay: a tail is outside I-M and can pass the ceiling
                // (D15, D19), and the sweep discards the loaded trees.
                debug_assert!(
                    self.limits.removal_lowered() || self.replay.is_some(),
                    "a holder's removal stopped"
                );
                self.store_counters.note_removal_degraded(self.replay);
                self.sweep();
            }
        }
        Ok(end)
    }

    /// The pass's indexes of the plan on one state, pushed into `old` under
    /// the bracket's caps; a stop's consequence is the verdict's (ADR-0227
    /// D15, D17): a holder's refuses, the building index's is noted.
    fn measure_old(
        &mut self,
        pass: OldPass,
        hash: u64,
        root: MatchValue<'_>,
        meter: &mut StateMeter,
        max_matches: u32,
    ) -> Result<OldEnd, IdxMaintRefusal> {
        let (limits, caps) = (EvalLimits { max_matches }, self.limits);
        let keys = self.scratch.write_keys.len();
        let absent = self.scratch.prune_mask | self.scratch.noted_mask();
        let CellIndexes { table, scratch, .. } = self;
        let MaintScratch { bytes, old, old_sums, key_buf, participating, .. } = scratch;
        let mut plan = table.plan(Half::Removal(absent));
        while let Some(mut index) = table.next(&mut plan) {
            let (ord, role) = (index.ord(), index.role());
            // A kept builder has no part in a removal (ADR-0227 D18). The
            // plant: it takes a holder's.
            let role = if cfg!(inf_canary_kept_holds_removals) && role == Role::KeptBuilding {
                Role::Holder
            } else {
                role
            };
            let building = matches!(role, Role::Building | Role::KeptBuilding);
            // The plant: one pass, each key's holders and then its building index.
            if !cfg!(inf_canary_building_one_pass) && building != (pass == OldPass::Building) {
                continue;
            }
            if cfg!(inf_canary_lazy_participation) {
                *participating |= 1 << ord;
            }
            let skips = Skips::Counted;
            let measured = eval_keys(&mut index, meter, root, &limits, key_buf, skips, |encoded| {
                push_entry((bytes, old), (old_sums, &caps), encoded, ord as u16, hash)
            });
            let Err(stop) = measured else { continue };
            return match verdict(Site::Step1, role, stop, keys) {
                // In range: an attach ordinal is below 64.
                Verdict::Note(cause) => Ok(OldEnd::Noted(Noted { ord: ord as u8, cause })),
                Verdict::Refuse(refusal) => Err(refusal),
                // The plant: a holder's spent removal meter refuses the write.
                Verdict::Degrade(_) if cfg!(inf_canary_removal_meter_refuses) => {
                    Err(stop.refusal())
                }
                Verdict::Degrade(_) => Ok(OldEnd::Swept),
                Verdict::Decline
                | Verdict::Park(_)
                | Verdict::Strike
                | Verdict::DiscardLoaded
                | Verdict::Stand
                | Verdict::Skip => {
                    debug_assert!(false, "step 1 neither declines, parks, strikes nor discards");
                    Err(stop.refusal())
                }
            };
        }
        Ok(OldEnd::Fits)
    }

    /// Evaluates one document state into the `new` entry set, the commit
    /// half's: the holders, then the building one, the pruned and the noted
    /// left out (ADR-0227 D15, D17). A removal half: one meter the state at
    /// the ceiling, and a stop is [`verdict`]'s: a holder's sweeps, the
    /// building index's parks it and the commit goes on. `root` is `None`
    /// for absent keys and non-document records (sparse semantics: strings
    /// never enter an index).
    fn collect(&mut self, hash: u64, root: Option<MatchValue<'_>>, max_matches: u32) -> CommitEnd {
        let Some(root) = root else { return CommitEnd::Fits };
        let (limits, caps) = (EvalLimits { max_matches }, self.limits);
        // The plant: the noted index is evaluated with the others.
        let noted = if cfg!(inf_canary_noted_reevaluated) { 0 } else { self.scratch.noted_mask() };
        let absent = self.scratch.prune_mask | noted;
        let keys = self.scratch.write_keys.len();
        let CellIndexes { table, scratch, store_counters, replay, .. } = self;
        let MaintScratch { bytes, new: list, new_sums: sums, key_buf, participating, .. } = scratch;
        let mut plan = table.plan(Half::Removal(absent));
        let mut meter = StateMeter::removal(&caps);
        while let Some(mut index) = table.next(&mut plan) {
            let (ord, role) = (index.ord(), index.role());
            if cfg!(inf_canary_lazy_participation) {
                *participating |= 1 << ord;
            }
            let skips = Skips::Counted;
            let measured = eval_keys(&mut index, &mut meter, root, &limits, key_buf, skips, |e| {
                push_entry((bytes, list), (sums, &caps), e, ord as u16, hash)
            });
            let Err(stop) = measured else { continue };
            match verdict(Site::CommitHalf, role, stop, keys) {
                Verdict::Park(cause) => table.stop(ord, cause),
                Verdict::Degrade(_) => {
                    if stop == EvalStop::Meter {
                        store_counters.note_removal_degraded(*replay);
                    }
                    return CommitEnd::Swept;
                }
                other @ (Verdict::Refuse(_)
                | Verdict::Decline
                | Verdict::Note(_)
                | Verdict::Strike
                | Verdict::DiscardLoaded
                | Verdict::Stand
                | Verdict::Skip) => {
                    debug_assert!(false, "a commit half sweeps or parks: {other:?}");
                    return CommitEnd::Swept;
                }
            }
        }
        CommitEnd::Fits
    }

    /// Owns, before the mutation, the scratch the commit-half needs
    /// for a key that reaches no publishing funnel (`EXPIRE`,
    /// `PERSIST`, an error reply): such a key re-evaluates to `new ⊆
    /// old`, so `|old|` entries and bytes cover it (ADR-0227 D10). The held
    /// share first, its failure the write's refusal; then a never-kept
    /// builder's on top, its failure its own stop, answered by [`verdict`]
    /// (ADR-0227 D10, D17).
    fn reserve_new_side(&mut self) -> Result<(), IdxMaintRefusal> {
        let keys = self.scratch.write_keys.len();
        let scratch = &mut self.scratch;
        let all = scratch.old_sums;
        let all = Span { entries: all.entries, key_bytes: all.key_bytes };
        let build = scratch.build.filter(|b| matches!(b.sum, BuildSum::Apart(_)));
        let Some(build) = build else { return scratch.grow_held(all) };
        let cut = build.cut.old_sums;
        let held = Span { entries: cut.entries, key_bytes: cut.key_bytes };
        scratch.grow_held(held)?;
        let rest =
            Span { entries: all.entries - held.entries, key_bytes: all.key_bytes - held.key_bytes };
        let Err(stop) = scratch.grow_build(Spans { held, build: rest }, Growth::BuildStep1) else {
            return Ok(());
        };
        match verdict(Site::Step1, Role::Building, stop, keys) {
            Verdict::Note(cause) => {
                self.build_leaves(cause);
                Ok(())
            }
            Verdict::Refuse(refusal) => Err(refusal),
            other @ (Verdict::Decline
            | Verdict::Degrade(_)
            | Verdict::Park(_)
            | Verdict::Strike
            | Verdict::DiscardLoaded
            | Verdict::Stand
            | Verdict::Skip) => {
                debug_assert!(false, "a building index's shortage at step 1 is noted: {other:?}");
                Err(EvalStop::Scratch.refusal())
            }
        }
    }

    /// The builder leaves its bracket (ADR-0227 D17): its rows cut, and its
    /// tree's share, where it holds one, closed: no reservation.
    fn build_leaves(&mut self, cause: StopCause) {
        let Some(build) = self.scratch.build else { return };
        if let Some(ord) = self.scratch.build_leaves(cause) {
            self.table.tree_at(ord).close(Keep::Nothing);
        }
        if cfg!(debug_assertions) {
            self.scratch.debug_assert_left(build);
        }
    }

    /// Opens the bracket over the noted write set; a wide set is
    /// sorted by hash once so the per-death membership test is a
    /// binary search (a `DEL` of N keys was N² hash compares). The
    /// key bytes are not permuted — each descriptor carries its span.
    fn open(&mut self) {
        if self.scratch.write_keys.len() > WRITE_SET_LINEAR_MAX {
            self.scratch.write_keys.sort_unstable_by_key(|wk| wk.hash);
            self.scratch.write_keys_sorted = true;
        }
        self.scratch.open = true;
    }

    /// Step 1's sweep (ADR-0227 D12): every participating index stops, the
    /// blast radius of a bracket-level trip. The document mutation stands;
    /// serving refuses until rebuild. The bracket goes on to its admits, so
    /// the builder among them leaves by the one cut, as at every exit (D17):
    /// its rows go, and a kept one keeps its bit, as the sweep leaves *kept*
    /// (D18).
    fn sweep(&mut self) {
        let set = self.scratch.participating;
        self.stop_mask(set, StopCause::Sweep);
        if self.scratch.build.is_some_and(|build| set & (1u64 << build.ord) != 0) {
            self.build_leaves(StopCause::Sweep);
        }
    }

    /// The commit half's sweep (ADR-0227 D12): every participating index
    /// stops, and the bracket ends in the same call, `clear_scratch` taking
    /// every share. No cut: nothing reads the share after, and once the
    /// diff has sorted `old` its rows lie at no length.
    fn sweep_closing(&mut self) {
        self.stop_mask(self.scratch.participating, StopCause::Sweep);
    }

    /// The replay's backstop: recovery cannot refuse a record, so every
    /// index it measures stops (a loaded one discards every loaded tree,
    /// ADR-0227 D19).
    fn replay_backstop(&mut self) {
        self.stop_plan(Half::Removal(0), StopCause::Sweep);
    }

    /// The ordinals of `half`'s plan.
    fn plan_mask(&self, half: Half) -> u64 {
        self.table.plan(half).mask()
    }

    /// The commit-half tail: compact the forgotten entries out, sort
    /// both sets, diff, tree ops. This phase cannot refuse — a tree
    /// refusal, an unfinished alias walk or the planted
    /// `idx_apply_trip` lands in the degraded backstop, never in a
    /// wrong result (ADR-0072 D7.2).
    fn apply(&mut self, mode: MaintMode, ctx: &AliasCtx<'_>, max_matches: u32, keep: Keep) {
        debug_assert!(self.scratch.open, "apply without an open bracket");
        if fault::fire(crate::fault::IDX_APPLY_TRIP) {
            self.sweep_closing();
            self.clear_scratch();
            return;
        }
        // Before the sort: the dedup keeps a run's last, so a dead
        // twin left in place could shadow a live one (ADR-0227 D4).
        if !cfg!(inf_canary_forget_in_place) {
            self.scratch.old.retain(|e| e.ord & ORD_DEAD == 0);
        }
        // A dropped stage's entries (ADR-0227 D5): never applied.
        self.scratch.new.retain(|e| e.ord & ORD_DEAD == 0);
        let bytes = core::mem::take(&mut self.scratch.bytes);
        self.scratch.old.sort_unstable_by(|a, b| a.sort_key(&bytes).cmp(&b.sort_key(&bytes)));
        self.scratch.new.sort_unstable_by(|a, b| a.sort_key(&bytes).cmp(&b.sort_key(&bytes)));
        let limits = EvalLimits { max_matches };
        let end = BracketDiff { indexes: self, bytes: &bytes, ctx, limits, mode }.run();
        match end {
            DiffEnd::Applied { touched } => {
                // Cardinality reconciliation (ADR-0072 D5): tree len
                // and its attribution agree after every bracket.
                if cfg!(debug_assertions) {
                    for ord in self.table.ordinals(touched) {
                        let tree = self.table.tree_at(ord);
                        debug_assert_eq!(tree.len(), tree.memory().entries);
                    }
                }
                self.close_reservation(keep);
            }
            DiffEnd::WalkOver => {
                self.store_counters.alias_walk_over += 1;
                self.sweep_closing();
            }
        }
        self.scratch.bytes = bytes;
        self.clear_scratch();
    }

    // ---- the admits (ADR-0227 D5, step 4): the open bracket's methods ----

    /// A form change whose canonical bytes are equal (`json_morph`): no
    /// index effect, nothing staged.
    #[inline]
    pub(crate) fn unindexed(&self) -> IdxAdmit {
        IdxAdmit::of(AdmitKind::Unindexed)
    }

    /// A record rewritten with its document carried verbatim (`EXPIRE`,
    /// `PERSIST`): no entry changes, so nothing is staged and nothing can
    /// refuse; the commit-half evaluates the key as it finds it.
    pub(crate) fn unchanged(&self) -> IdxAdmit {
        IdxAdmit::of(AdmitKind::Unchanged)
    }

    /// The slot the open bracket noted `key` in. A live document write
    /// with no bracket of this store's own span open, or one that did not
    /// note its key, is a defect of the plane: refused `NoBracket` before
    /// anything is evaluated (ADR-0227 D13). A replay with no bracket is
    /// one the dial leaves unmaintained: `None`.
    fn noted_slot(
        &self,
        lane: AdmitLane,
        hash: u64,
        key: &[u8],
    ) -> Result<Option<usize>, IdxMaintRefusal> {
        let open = self.scratch.open && self.guard_entered;
        match (open.then(|| self.scratch.slot_of(hash, key)).flatten(), lane) {
            (Some(slot), AdmitLane::Live | AdmitLane::Replay) => Ok(Some(slot)),
            (None, AdmitLane::Live) => Err(IdxMaintRefusal::NoBracket),
            (None, AdmitLane::Replay) => {
                debug_assert!(!open, "a replay bracket notes its record's key");
                Ok(None)
            }
        }
    }

    /// `prospect`: `idoc`, the complete canonical post-image, evaluated
    /// into the key's `new` range before the record changes, under the
    /// flood rule on the commit-half's bound. Refused, the bracket is as
    /// its begin left it. Replayed, a refusal degrades every live index
    /// and the record applies.
    ///
    /// # Errors
    /// `NoBracket`, `EntryFlood`, `ReserveMemory`, `ReserveIds` on the
    /// live lane.
    pub(crate) fn prospect(
        &mut self,
        lane: AdmitLane,
        hash: u64,
        key: &[u8],
        idoc: &[u8],
        max_matches: u32,
    ) -> Result<IdxAdmit, IdxMaintRefusal> {
        if !self.active {
            return Ok(self.unindexed());
        }
        let Some(slot) = self.noted_slot(lane, hash, key)? else {
            return Ok(self.unindexed());
        };
        self.store_counters.admit_calls += 1;
        self.discard_stage(slot);
        let mark = self.scratch.mark();
        // The admit stages the post-image's entries, so a refusal comes
        // before the record changes. The plant: it stages nothing and
        // leaves the post-image to the commit-half.
        if cfg!(inf_canary_prospect_skip) {
            return self.settle(lane, (slot, None), mark, Ok(Stage::InPlace));
        }
        let state = (TapeDoc::from_validated_bytes(idoc).root(), idoc.len());
        let site = match lane {
            AdmitLane::Live => Site::Prospect,
            AdmitLane::Replay => Site::Replay,
        };
        let staged = self.stage_image(site, slot, hash, state, max_matches);
        self.settle(lane, (slot, None), mark, staged.map(|()| Stage::Image))
    }

    /// `admit_in_place`: one location, same width, so the post-image is
    /// the pre-image but for one scalar, which can add at most one entry
    /// to each participating `Fixed8` tree. `measured` is the unpatched
    /// document's insert half on the ceiling ([`Self::measure_insert`]):
    /// a holder's stop declines, the building index's is noted. The bound
    /// is charged now; at a cap the lane declines, and the general lane's
    /// `prospect` decides exactly.
    ///
    /// # Errors
    /// `NoBracket`, `ReserveMemory`, `ReserveIds` on the live lane.
    pub(crate) fn admit_in_place(
        &mut self,
        lane: AdmitLane,
        (hash, key): (u64, &[u8]),
        measured: InsertEnd,
    ) -> Result<InPlaceAdmit, IdxMaintRefusal> {
        if !self.active {
            return Ok(InPlaceAdmit::Open(self.unindexed()));
        }
        let Some(slot) = self.noted_slot(lane, hash, key)? else {
            return Ok(InPlaceAdmit::Open(self.unindexed()));
        };
        self.store_counters.admit_calls += 1;
        self.discard_stage(slot);
        match measured {
            InsertEnd::Fits => {}
            InsertEnd::Declined => return Ok(InPlaceAdmit::Declined),
            InsertEnd::Noted(noted) => self.build_leaves(noted.cause),
        }
        let mark = self.scratch.mark();
        self.scratch.write_keys[slot].admit = AdmitState::Staged(Stage::InPlace);
        let bound = self.hold_commit_bound(Site::InPlace);
        if bound == Err(IdxMaintRefusal::EntryFlood) {
            self.reset_slot(slot);
            self.debug_assert_left_out();
            return Ok(InPlaceAdmit::Declined);
        }
        let staged = bound.map(|()| Stage::InPlace);
        self.settle(lane, (slot, None), mark, staged).map(InPlaceAdmit::Open)
    }

    /// `admit_move`: a rename moves the handle, not the image, so the
    /// target's post-image is the source's pre-image under the target's
    /// ref, staged from `old`, and the source's is no document. One write
    /// publishes both. Where the bracket's first build is owed it, `moved`,
    /// the source's root and plain tape bytes, is counted for the build
    /// before the stage, and the build's stop is its note (ADR-0227 D15's
    /// move).
    ///
    /// # Errors
    /// `NoBracket`, `EntryFlood`, `ReserveMemory`, `ReserveIds`.
    pub(crate) fn admit_move(
        &mut self,
        (source_hash, source): (u64, &[u8]),
        (target_hash, target): (u64, &[u8]),
        moved: Option<(MatchValue<'_>, TapeBytes)>,
        max_matches: u32,
    ) -> Result<IdxAdmit, IdxMaintRefusal> {
        if !self.active {
            return Ok(self.unindexed());
        }
        let lane = AdmitLane::Live;
        let Some(source_slot) = self.noted_slot(lane, source_hash, source)? else {
            return Ok(self.unindexed());
        };
        let Some(target_slot) = self.noted_slot(lane, target_hash, target)? else {
            return Ok(self.unindexed());
        };
        self.store_counters.admit_calls += 1;
        self.discard_stage(source_slot);
        self.discard_stage(target_slot);
        let mark = self.scratch.mark();
        let counted =
            moved.map_or(Ok(MoveCount::Unowed), |state| self.count_move(state, max_matches));
        // The note cuts the build's rows of every key before the stage takes any.
        let staged = counted.and_then(|counted| {
            if let MoveCount::Noted(noted) = counted {
                debug_assert!(self.scratch.build.is_some_and(|b| b.ord == noted.ord));
                self.build_leaves(noted.cause);
            }
            self.stage_move(source_slot, target_slot, target_hash)
        });
        debug_assert!(admit_site(lane, Stage::Image) == Site::Prospect, "a move stages an image");
        let slots = (target_slot, Some(source_slot));
        self.settle(lane, slots, mark, staged.map(|()| Stage::Image))
    }

    /// Whether a move owes the bracket's first build its count: one is in
    /// the bracket, never kept, neither noted nor parked (ADR-0227 D15's move,
    /// rule 1). The store reads the source's state only where it does.
    pub(crate) fn move_owes_count(&self) -> bool {
        // The plant: a count owed over any bracket, a kept builder's too.
        self.scratch.apart_ord().is_some() || cfg!(inf_canary_move_counts_under_t)
    }

    /// The publishing write ran (ADR-0227 D5, step 5): the record writer
    /// and the in-place lane's version bump, its two sites, mark the
    /// admit's keys `Published`. Only a noted admit has keys: a write
    /// where no index is pays this one test, the marking cold and out of line.
    #[inline]
    pub(crate) fn publish(&mut self, admit: IdxAdmit) {
        if let AdmitKind::Noted { slot, source } = admit.kind() {
            self.publish_noted(slot, source);
        }
    }

    /// Cold and out of line, the trade `idx_prospect` states: every indexed
    /// document write takes this call.
    #[cold]
    #[inline(never)]
    fn publish_noted(&mut self, slot: u32, source: Option<u32>) {
        debug_assert!(self.scratch.open, "a noted admit publishes inside its bracket");
        for slot in core::iter::once(slot).chain(source) {
            let wk = &mut self.scratch.write_keys[slot as usize];
            match wk.admit {
                AdmitState::Staged(stage) => wk.admit = AdmitState::Published(stage),
                AdmitState::Unadmitted | AdmitState::Published(_) => {
                    debug_assert!(false, "only a staged key publishes: {:?}", wk.admit);
                }
            }
        }
    }

    /// An admit's end, after its stage and the flood rule: the trees'
    /// capacity (ADR-0227 D5), then the key's leave to publish; refused,
    /// nothing changed. A stage set whose inserts reach no tree is the
    /// `ins = 0` arm (I6): it asks no tree for capacity and builds its
    /// admit with no `Result` on the way. A replayed record cannot be
    /// refused: every live index degrades, the bracket maintains nothing
    /// more, and the record applies (ADR-0227 D5's replay arm).
    fn settle(
        &mut self,
        lane: AdmitLane,
        (slot, source): (usize, Option<usize>),
        mark: ScratchMark,
        staged: Result<Stage, IdxMaintRefusal>,
    ) -> Result<IdxAdmit, IdxMaintRefusal> {
        let mut ins = Inserts::new();
        let refusal = match staged.map(|stage| (stage, self.stage_inserts(&mut ins))) {
            Ok((stage, false)) => {
                self.relax_trees();
                return Ok(self.staged(slot, source, stage));
            }
            Ok((stage, true)) => match self.reserve_trees(&ins, admit_site(lane, stage)) {
                Ok(()) => return Ok(self.staged(slot, source, stage)),
                Err(refusal) => refusal,
            },
            Err(refusal) => refusal,
        };
        self.scratch.truncate(mark);
        self.reset_slot(slot);
        if let Some(source) = source {
            self.reset_slot(source);
        }
        self.debug_assert_left_out();
        // Every admit's refusal leaves here, counted on the live lane alone
        // (ADR-0227 D8, D19). The plant: the replay's arm counts instead.
        let planted = cfg!(inf_canary_prospect_refused_on_replay);
        self.store_counters.prospect_refused += u64::from((lane == AdmitLane::Live) != planted);
        match lane {
            AdmitLane::Live => Err(refusal),
            AdmitLane::Replay => {
                // The replay cannot refuse a record: every tree it measures
                // stops, a loaded one discarding every loaded tree (ADR-0227
                // D19). The plant: the refused record leaves them live.
                if !cfg!(inf_canary_replay_refusal_keeps_live) {
                    self.replay_backstop();
                }
                self.clear_scratch();
                Ok(IdxAdmit::of(AdmitKind::Degraded))
            }
        }
    }

    /// The admit's keys staged and its leave to publish built: no step of
    /// it can refuse.
    fn staged(&mut self, slot: usize, source: Option<usize>, stage: Stage) -> IdxAdmit {
        for slot in core::iter::once(slot).chain(source) {
            self.scratch.write_keys[slot].admit = AdmitState::Staged(stage);
        }
        self.debug_assert_left_out();
        // In range: a slot indexes the write set, which `note_write_key` caps
        // at `WRITE_SET_KEYS_MAX`, asserted at most `NO_SLOT`.
        let (slot, source) = (slot as u32, source.map(|s| s as u32));
        debug_assert!(slot != NO_SLOT && source != Some(NO_SLOT), "a slot is below `NO_SLOT`");
        IdxAdmit::of(AdmitKind::Noted { slot, source })
    }

    /// Step 4's insert half over one state (ADR-0227 D15): the holders by
    /// ordinal on one meter, a pruned one counted past T, then the building
    /// one on what they left. A stop is [`verdict`]'s: a refusal, the
    /// in-place lane's decline, or the building index's note, its rows
    /// cut. `Prospect` pushes the evaluated rows into `new`; `InPlace`
    /// pushes nothing, the commit half evaluating its post-image; a
    /// replay counts nothing.
    pub(crate) fn measure_insert(
        &mut self,
        site: Site,
        hash: u64,
        (root, tape_bytes): (MatchValue<'_>, usize),
        max_matches: u32,
    ) -> Result<InsertEnd, IdxMaintRefusal> {
        let (limits, caps) = (EvalLimits { max_matches }, self.limits);
        let keys = self.scratch.write_keys.len();
        let mut plan =
            self.table.plan(Half::Insert(self.scratch.prune_mask, self.scratch.noted_mask()));
        let counts = site != Site::Replay
            && count_owed(plan.len(), TapeBytes(tape_bytes), caps.count_threshold());
        // T's skip, decided before the meter (ADR-0227 D15): a half that owes
        // no count and pushes no evaluation measures nothing.
        if !counts && (site == Site::InPlace || !plan.evaluates()) {
            return Ok(InsertEnd::Fits);
        }
        let mut meter = insert_meter(site, &caps);
        let start = self.scratch.mark();
        let CellIndexes { table, scratch, store_counters, .. } = self;
        let mut end = Ok(InsertEnd::Fits);
        while let Some(mut index) = table.next(&mut plan) {
            let (ord, role) = (index.ord(), index.role());
            let push = index.owed() == Owed::Evaluate && site != Site::InPlace;
            if !push && !counts {
                continue;
            }
            if role == Role::Building {
                meter.share_with_building();
            }
            let begin = scratch.mark();
            let (apart, mut sums, growth) = scratch.measure_sums(role, begin);
            let measured = if push {
                let MaintScratch { bytes, new, key_buf, .. } = &mut *scratch;
                let skips = Skips::Counted;
                eval_keys(&mut index, &mut meter, root, &limits, key_buf, skips, |encoded| {
                    let row = (encoded, ord as u16, hash);
                    push_entry_at((bytes, new), (&mut sums, &caps), row, growth)
                })
            } else {
                let key_buf = &mut scratch.key_buf;
                count_keys(&mut index, &mut meter, root, (&limits, &caps), key_buf, &mut sums)
            };
            if apart.is_none() {
                scratch.new_sums = sums;
            }
            let Err(stop) = measured else { continue };
            end = match verdict(site, role, stop, keys) {
                Verdict::Note(cause) => {
                    scratch.truncate(begin);
                    // In range: an attach ordinal is below 64.
                    Ok(InsertEnd::Noted(Noted { ord: ord as u8, cause }))
                }
                Verdict::Decline => Ok(InsertEnd::Declined),
                Verdict::Refuse(refusal) => {
                    store_counters.meter_refused += 1;
                    Err(refusal)
                }
                // A replay's: the admit's settle discards, and the record
                // applies; no `idx_meter_*` counter moves in a replay (ADR-0227
                // D19). The plant: the discard counts as a live refusal.
                Verdict::DiscardLoaded => {
                    if cfg!(inf_canary_tail_counts_live) {
                        store_counters.meter_refused += 1;
                    }
                    Err(stop.refusal())
                }
                Verdict::Degrade(_)
                | Verdict::Park(_)
                | Verdict::Strike
                | Verdict::Stand
                | Verdict::Skip => {
                    debug_assert!(false, "step 4 neither degrades, parks, strikes nor skips");
                    Err(stop.refusal())
                }
            };
            break;
        }
        // The counted share leaves the sums with the state.
        scratch.settle_sums(start);
        end
    }

    /// The in-place lane's measure of the unpatched document, on the
    /// ceiling: its charges and entries are the patched one's. Taken
    /// before the probe borrows the record; its admit applies it.
    pub(crate) fn measure_in_place(
        &mut self,
        root: MatchValue<'_>,
        tape_bytes: usize,
        max_matches: u32,
    ) -> InsertEnd {
        if !self.scratch.open {
            return InsertEnd::Fits;
        }
        let measured = self.measure_insert(Site::InPlace, 0, (root, tape_bytes), max_matches);
        measured.unwrap_or(InsertEnd::Declined)
    }

    /// Measures `state` into `slot`'s `new` range, then holds the
    /// commit-half's bound. On `Err` the admit's settle truncates `new`
    /// and the sums back.
    fn stage_image(
        &mut self,
        site: Site,
        slot: usize,
        hash: u64,
        state: (MatchValue<'_>, usize),
        max_matches: u32,
    ) -> Result<(), IdxMaintRefusal> {
        let start = self.scratch.new.len();
        match self.measure_insert(site, hash, state, max_matches)? {
            InsertEnd::Fits => {}
            InsertEnd::Noted(noted) => self.build_leaves(noted.cause),
            InsertEnd::Declined => debug_assert!(false, "only the in-place lane declines"),
        }
        let wk = &mut self.scratch.write_keys[slot];
        // In range: a phase holds at most `BRACKET_ENTRY_CAP` entries.
        (wk.new_start, wk.new_end) = (start as u32, self.scratch.new.len() as u32);
        wk.admit = AdmitState::Staged(Stage::Image);
        self.hold_commit_bound(site)
    }

    /// Stages the target's image from the source's `old` range under the
    /// target's ref (the key bytes are shared, not copied) and the
    /// source's empty one, then holds the commit-half's bound. The held
    /// share is staged first, its growth the write's refusal; a never-kept
    /// builder's run after it, its growth a stop that notes it, no row of
    /// it staged (ADR-0227 D10, D17). On `Err` the admit's settle truncates
    /// `new` back.
    fn stage_move(
        &mut self,
        source_slot: usize,
        target_slot: usize,
        target_hash: u64,
    ) -> Result<(), IdxMaintRefusal> {
        let start = self.scratch.new.len();
        let from = self.scratch.write_keys[source_slot];
        let spans = self.scratch.old_span(&from);
        let only = |span: Span| Span { entries: span.entries, key_bytes: 0 };
        self.scratch.grow_held(only(spans.held))?;
        self.stage_rows(&from, target_hash, false);
        let build = Spans { held: Span::default(), build: only(spans.build) };
        match self.scratch.grow_build(build, Growth::BuildStep4) {
            Ok(()) => self.stage_rows(&from, target_hash, true),
            Err(stop) => self.build_stop(Site::Prospect, stop)?,
        }
        let MaintScratch { new, write_keys, .. } = &mut self.scratch;
        let end = new.len() as u32;
        let target = &mut write_keys[target_slot];
        (target.new_start, target.new_end) = (start as u32, end);
        target.admit = AdmitState::Staged(Stage::Image);
        let source = &mut write_keys[source_slot];
        (source.new_start, source.new_end) = (end, end);
        source.admit = AdmitState::Staged(Stage::Image);
        self.hold_commit_bound(Site::Prospect)
    }

    /// Pushes `from`'s live `old` rows of one share under `target_hash`,
    /// each on its share's sum; the capacity is owned already.
    fn stage_rows(&mut self, from: &WriteKey, target_hash: u64, build: bool) {
        let apart = self.scratch.apart_ord();
        let MaintScratch { old, new, new_sums, build: share, .. } = &mut self.scratch;
        let [holders, mut building] = from.old.map(OldRun::range);
        // The plant: a kept builder's run is left out of the held share.
        if cfg!(inf_canary_kept_old_unheld) && matches!(share, Some(b) if b.sum == BuildSum::Held) {
            building = 0..0;
        }
        for entry in old[holders].iter().chain(&old[building]) {
            // A forgotten entry's key died at the gate, and its hook
            // removed what the entry claimed.
            let ours = (apart == Some(entry.ordinal())) == build;
            if entry.ord & ORD_DEAD != 0 || !ours {
                continue;
            }
            debug_assert!(new.capacity() > new.len(), "a staged row's capacity is owned");
            new.push(ScratchEntry { entry_ref: target_hash, ..*entry });
            let row = Span { entries: 1, key_bytes: usize::from(entry.len) };
            match share {
                Some(BuildShare { sum: BuildSum::Apart(sum), .. }) if build => {
                    *sum = sum.plus(row);
                }
                Some(_) | None => *new_sums = new_sums.plus(row),
            }
        }
    }

    /// A never-kept builder's stop at step 4 (ADR-0227 D17): `verdict`'s
    /// note, the builder leaving with its rows, and the admit goes on.
    fn build_stop(&mut self, site: Site, stop: EvalStop) -> Result<(), IdxMaintRefusal> {
        let keys = self.scratch.write_keys.len();
        // The plant: the build's shortage is the write's refusal.
        if cfg!(inf_canary_step4_share_refuses) && stop == EvalStop::Scratch {
            return Err(stop.refusal());
        }
        match verdict(site, Role::Building, stop, keys) {
            Verdict::Note(cause) => {
                self.build_leaves(cause);
                Ok(())
            }
            Verdict::Refuse(refusal) => Err(refusal),
            // In place, a decline is the bound's flood (a plant's verdict).
            Verdict::Decline => Err(IdxMaintRefusal::EntryFlood),
            other @ (Verdict::Degrade(_)
            | Verdict::Park(_)
            | Verdict::Strike
            | Verdict::DiscardLoaded
            | Verdict::Stand
            | Verdict::Skip) => {
                debug_assert!(false, "a building index's stop at step 4 is noted: {other:?}");
                Err(stop.refusal())
            }
        }
    }

    /// The flood rule on the bound (ADR-0227 D5: `|old| + ins` against
    /// both caps), and the scratch the commit-half will fill owned now
    /// (D10). An image stage holds its entries; an in-place stage its
    /// pre-image and one insert a participating `Fixed8` tree; every other
    /// key its pre-image, since it re-evaluates to `new ⊆ old`.
    fn hold_commit_bound(&mut self, site: Site) -> Result<(), IdxMaintRefusal> {
        let scratch = &self.scratch;
        // No participating index, no build share and no row: the bound is
        // zero and its growth owned, so nothing can refuse (ADR-0227 D5, D10).
        let empty = scratch.old.is_empty() && scratch.new.is_empty();
        if scratch.participating == 0 && scratch.build.is_none() && empty {
            return Ok(());
        }
        self.hold_rows_bound(site)
    }

    /// [`Self::hold_commit_bound`] over a bracket that holds rows or shares.
    fn hold_rows_bound(&mut self, site: Site) -> Result<(), IdxMaintRefusal> {
        let gains = self.fixed8_gains();
        let scratch = &self.scratch;
        let (mut staged, mut pending) = (Spans::default(), Spans::default());
        for wk in &scratch.write_keys {
            let old = scratch.old_span(wk);
            match wk.admit {
                AdmitState::Staged(Stage::Image) | AdmitState::Published(Stage::Image) => {
                    let range = wk.new_start as usize..wk.new_end as usize;
                    staged = staged.plus(scratch.new_span(range));
                }
                AdmitState::Staged(Stage::InPlace) | AdmitState::Published(Stage::InPlace) => {
                    pending = pending.plus(old).plus(gains);
                }
                AdmitState::Unadmitted => pending = pending.plus(old),
            }
        }
        let caps = self.limits;
        let held = staged.held.plus(pending.held);
        // The plant: the bound counts the build's rows as held.
        let flood = if cfg!(inf_canary_step4_bound_counts_build) {
            held.plus(staged.build).plus(pending.build)
        } else {
            held
        };
        if flood.past(&caps).is_some() {
            return Err(IdxMaintRefusal::EntryFlood);
        }
        self.scratch.grow_held(pending.held)?;
        if self.scratch.apart_ord().is_none() {
            return Ok(());
        }
        // The build's share on top of the held: its stop is its note. The
        // plant: the build's share checked alone.
        let build = staged.build.plus(pending.build);
        let both = if cfg!(inf_canary_step4_build_sum_alone) { build } else { held.plus(build) };
        let grown = || self.scratch.grow_build(pending, Growth::BuildStep4);
        let stop = both.past(&caps).map_or_else(grown, Err);
        match stop {
            Ok(()) => Ok(()),
            Err(stop) => self.build_stop(site, stop),
        }
    }

    /// Participating trees whose key is `Fixed8`, one entry each: the
    /// trees one in-place scalar can add an entry to (a number or a bool
    /// under a `Utf8` index is a sparse skip either side of the patch), by
    /// share: a never-kept builder's apart.
    fn fixed8_gains(&self) -> Spans {
        let apart = self.scratch.apart_ord();
        let mut gains = Spans::default();
        for ord in self.table.ordinals(self.scratch.participating) {
            if !self.table.key_type_at(ord).fixed8() {
                continue;
            }
            let share = if apart == Some(ord) { &mut gains.build } else { &mut gains.held };
            share.entries += 1;
            share.key_bytes += 8;
        }
        gains
    }

    /// The trees' share of the admit (ADR-0227 D5): each participating
    /// tree the bracket's inserts reach owns their need before the record
    /// changes, the stages of earlier admits counted with this one's. A
    /// tree no insert reaches asks the allocator nothing and refuses
    /// nothing (I6): a share it holds, from a stage since discarded,
    /// relaxes. Refused, every tree is as this admit found it (I3).
    fn reserve_trees(&mut self, ins: &Inserts, site: Site) -> Result<(), IdxMaintRefusal> {
        // The plant: an admit that reserves nothing, so the commit-half's
        // draws grow their pools after the publication.
        if cfg!(inf_canary_admit_reserves_nothing) {
            return Ok(());
        }
        let (mask, held) = (self.scratch.participating, self.scratch.reserved);
        // The builder is the bracket's share, never the live plan's: a kept
        // one's tree is held, and a replay has none (ADR-0227 D17, D18).
        let building = self.scratch.apart_ord().filter(|_| site != Site::Replay);
        let keys = self.scratch.write_keys.len();
        let walk = self.table.ordinals(mask);
        let mut taking = Taking { table: &mut self.table, taken: 0, chunks: 0 };
        let (mut refused, mut short) = (None, None);
        for ord in walk {
            let Some(ins) = NonZeroU32::new(ins.at(ord)) else {
                if held & (1 << ord) != 0 {
                    taking.relax(ord);
                }
                continue;
            };
            let Err(stop) = taking.reserve(ord, ins) else { continue };
            // The building index's shortage is its own stop (ADR-0227 D5,
            // D17): noted, its share given back, and the admit goes on.
            if Some(ord) == building
                && let Verdict::Note(cause) = verdict(site, Role::Building, stop, keys)
            {
                taking.give_back(ord);
                // In range: an attach ordinal is below 64.
                short = Some(Noted { ord: ord as u8, cause });
                continue;
            }
            refused = Some(stop.refusal());
            break;
        }
        self.store_counters.reserve_chunks += taking.chunks;
        match refused {
            None => {
                self.scratch.reserved |= taking.keep();
                if let Some(noted) = short {
                    self.build_leaves(noted.cause);
                }
                Ok(())
            }
            Some(refusal) => {
                drop(taking);
                self.store_counters.reserve_refused += 1;
                Err(refusal)
            }
        }
    }

    /// Adds to `ins` the inserts the commit-half's diff can make, per attach
    /// ordinal, over the write set: an image stage's entries its key's
    /// pre-image lacks, one a participating `Fixed8` tree for an in-place
    /// stage, and none for a key that re-evaluates to `new ⊆ old`. `false`
    /// when no participating tree gains an entry: the `ins = 0` arm.
    fn stage_inserts(&mut self, ins: &mut Inserts) -> bool {
        for slot in 0..self.scratch.write_keys.len() {
            match self.scratch.write_keys[slot].admit {
                AdmitState::Staged(Stage::Image) | AdmitState::Published(Stage::Image) => {
                    self.scratch.image_inserts(slot, ins);
                }
                AdmitState::Staged(Stage::InPlace) | AdmitState::Published(Stage::InPlace) => {
                    for ord in self.table.ordinals(self.scratch.participating) {
                        if self.table.key_type_at(ord).fixed8() {
                            ins.add(ord);
                        }
                    }
                }
                AdmitState::Unadmitted => {}
            }
        }
        self.table.ordinals(self.scratch.participating).any(|ord| ins.at(ord) > 0)
    }

    /// The `ins = 0` arm's trees (I6): every held share relaxes, and
    /// nothing is asked of the allocator.
    fn relax_trees(&mut self) {
        for ord in self.table.ordinals(self.scratch.reserved) {
            self.table.tree_at(ord).relax();
        }
    }

    /// The open bracket's reservation, closed on every tree that holds it.
    fn close_reservation(&mut self, keep: Keep) {
        close_trees(&mut self.table, self.scratch.reserved, keep);
        self.scratch.reserved = 0;
        // I3: the mask names every tree an admit reserved, so no share
        // outlives its bracket into the next one.
        debug_assert!(
            self.table.trees().all(|(_, tree)| !tree.holds_reservation()),
            "a tree holds a share its bracket's mask does not name"
        );
    }

    /// A second admit of a staged or published key discards the first
    /// stage before it builds its own (ADR-0227 D5).
    fn discard_stage(&mut self, slot: usize) {
        if self.scratch.write_keys[slot].admit != AdmitState::Unadmitted {
            self.store_counters.stages_discarded += 1;
            self.drop_stage(slot);
        }
    }

    /// A stage leaves the `new` phase: its entries are marked dead, for
    /// the commit-half's compaction, and its key bytes leave the phase's
    /// count. The key is `Unadmitted` again.
    fn drop_stage(&mut self, slot: usize) {
        let apart = self.scratch.apart_ord();
        let MaintScratch { write_keys, new, new_sums, build, .. } = &mut self.scratch;
        let wk = &write_keys[slot];
        for entry in &mut new[wk.new_start as usize..wk.new_end as usize] {
            // A row a note killed left its sum then.
            if entry.ord & ORD_DEAD != 0 {
                continue;
            }
            entry.ord |= ORD_DEAD;
            let sum = match build {
                Some(BuildShare { sum: BuildSum::Apart(sum), .. })
                    if apart == Some(entry.ordinal()) =>
                {
                    sum
                }
                Some(_) | None => &mut *new_sums,
            };
            sum.entries -= 1;
            sum.key_bytes -= usize::from(entry.len);
        }
        self.reset_slot(slot);
    }

    /// At an admit's close and the commit half's entry: the builder that
    /// left holds no live row of `old` or `new` and no tree share (ADR-0227
    /// D17); the two shares' sums are within both caps together, and no run
    /// names a row past `old` (D10).
    fn debug_assert_left_out(&self) {
        if !cfg!(debug_assertions) {
            return;
        }
        let scratch = &self.scratch;
        scratch.debug_assert_runs_in_old();
        let both = scratch.new_sums.plus(scratch.apart_sum().unwrap_or_default().span());
        let caps = self.limits;
        debug_assert!(both.span().past(&caps).is_none(), "the two shares pass the entry cap");
        // The build's running sum is its live rows of `new`, recounted in one
        // pass (ADR-0227 D10, D15); not under the plant that sums those rows
        // with the holders' and leaves it stale.
        let apart = scratch.apart_sum().filter(|_| !cfg!(inf_canary_step4_sums_shared));
        if let Some(sum) = apart {
            let live = scratch.new_span(0..scratch.new.len()).build;
            debug_assert!(live == sum.span(), "the build's sum is not its live rows");
        }
        if let Some(build) = scratch.build {
            let building = self.table.builder().map(|(ord, _)| ord);
            let ord = Some(usize::from(build.ord));
            debug_assert!(building == ord, "a builder that left its bracket holds a share");
        }
        let Some(noted) = scratch.noted else { return };
        let ord = usize::from(noted.ord);
        let live = |e: &ScratchEntry| e.ord & ORD_DEAD == 0 && e.ordinal() == ord;
        debug_assert!(!scratch.new.iter().any(live), "a noted index holds a staged row");
        debug_assert!(!scratch.old.iter().any(live), "a noted index holds a row of `old`");
        debug_assert!(scratch.reserved & (1 << ord) == 0, "a noted index holds a tree share");
    }

    fn reset_slot(&mut self, slot: usize) {
        let wk = &mut self.scratch.write_keys[slot];
        (wk.new_start, wk.new_end) = (0, 0);
        wk.admit = AdmitState::Unadmitted;
    }
}

/// How the bracket's diff ended.
enum DiffEnd {
    Applied {
        /// Mask of the indexes whose trees changed.
        touched: u64,
    },
    /// An alias enumeration crossed a budget: the removal question
    /// is unanswered, so the participating indexes degrade
    /// (ADR-0227 D9). Tree ops already applied stay — those trees
    /// are the ones that degrade.
    WalkOver,
}

/// The bracket's sorted-set diff (the commit-half core): removes for
/// `old − new`, inserts for `new − old`, multi-match repeats
/// collapsed (keep a run's last). Both sets are sorted by `(ref, ord,
/// key)`, so one ref's entries are contiguous and a single alias view
/// — enumerated at that ref's first removal, never for an
/// insert-only bracket — serves the whole run.
struct BracketDiff<'a, 'c> {
    indexes: &'a mut CellIndexes,
    bytes: &'a [u8],
    ctx: &'a AliasCtx<'c>,
    limits: EvalLimits,
    mode: MaintMode,
}

impl<'c> BracketDiff<'_, 'c> {
    fn run(mut self) -> DiffEnd {
        let (mut oi, mut ni) = (0usize, 0usize);
        let mut touched = 0u64;
        let mut view: Option<AliasView<'c>> = None;
        loop {
            let scratch = &self.indexes.scratch;
            let key = |e: &ScratchEntry| e.sort_key(self.bytes);
            // Deduplicate multi-match repeats — `(typed key, pk)`
            // pairs collapse per ref: keep a run's last.
            if oi + 1 < scratch.old.len() && key(&scratch.old[oi]) == key(&scratch.old[oi + 1]) {
                oi += 1;
                continue;
            }
            if ni + 1 < scratch.new.len() && key(&scratch.new[ni]) == key(&scratch.new[ni + 1]) {
                ni += 1;
                continue;
            }
            let verdict = match (scratch.old.get(oi), scratch.new.get(ni)) {
                (Some(o), Some(n)) => key(o).cmp(&key(n)),
                (Some(_), None) => core::cmp::Ordering::Less,
                (None, Some(_)) => core::cmp::Ordering::Greater,
                (None, None) => return DiffEnd::Applied { touched },
            };
            match verdict {
                core::cmp::Ordering::Less => {
                    if !self.remove_at(oi, &mut view) {
                        return DiffEnd::WalkOver;
                    }
                    touched |= 1 << self.indexes.scratch.old[oi].ordinal();
                    oi += 1;
                }
                core::cmp::Ordering::Greater => {
                    touched |= self.insert_at(ni);
                    ni += 1;
                }
                core::cmp::Ordering::Equal => {
                    oi += 1;
                    ni += 1;
                }
            }
        }
    }

    /// Removes `old[oi]` unless an alias holds it. `false` ⇔ the
    /// enumeration ended `Over`.
    fn remove_at(&mut self, oi: usize, view: &mut Option<AliasView<'c>>) -> bool {
        let candidate = self.indexes.scratch.old[oi];
        if cfg!(inf_canary_forget_in_place) && candidate.ord & ORD_DEAD != 0 {
            return true;
        }
        // The diff's set is `participating`: a noted index's rows stay out.
        if self.indexes.scratch.participating & (1 << candidate.ordinal()) == 0 {
            return true;
        }
        let pk_ref = PkRef::from_key_hash(candidate.entry_ref);
        let view: &AliasView<'c> = match view {
            Some(current) if current.pk_ref() == pk_ref => current,
            stale => {
                let Some(fresh) = self.enumerate(candidate.entry_ref) else { return false };
                stale.insert(fresh)
            }
        };
        // Re-read: the enumeration may have marked this entry held.
        let candidate = self.indexes.scratch.old[oi];
        let Some(mut index) = self.indexes.table.measured_at(candidate.ordinal()) else {
            return true;
        };
        if candidate.ord & ORD_HELD != 0 {
            index.counters().alias_kept += 1;
            return true;
        }
        let found = index.tree_mut().remove(candidate.key_in(self.bytes), view);
        index.counters().maint_removes += 1;
        if index.strict() && self.mode == MaintMode::Strict {
            debug_assert!(found, "Strict: a converged remove finds its entry");
        }
        true
    }

    /// Enumerates `G(hash)` minus the write set (excluded by full
    /// key — the diff already merged the write set as a group) and
    /// marks *held* every `old` entry of this ref a member yields.
    /// Each member's evaluation is a removal half of its own, one meter
    /// the member across the participating indexes (ADR-0227 D9, D15); a
    /// stop is [`verdict`]'s: a holder's sweeps, the building index's parks
    /// it. `None` ⇔ `Over`.
    fn enumerate(&mut self, hash: u64) -> Option<AliasView<'c>> {
        let ctx = self.ctx;
        let CellIndexes { table, scratch, store_counters, limits: caps, replay, .. } =
            &mut *self.indexes;
        let in_write_set = |key: &[u8]| scratch.write_set_hit(hash, key) == WriteSetHit::Key;
        let (walk, tally) =
            alias_view(ctx.index, hash, |_| false, |a| ctx.inspect(a, hash, in_write_set));
        store_counters.note_walk(tally.groups);
        let AliasWalk::Complete(view) = walk else { return None };
        if view.is_empty() {
            return Some(view);
        }
        store_counters.alias_groups += 1;
        let start = scratch.old.partition_point(|e| e.entry_ref < hash);
        let len = scratch.old[start..].partition_point(|e| e.entry_ref == hash);
        let MaintScratch { old, key_buf, participating, write_keys, .. } = scratch;
        let run = &mut old[start..start + len];
        // The plant: every member charges the key's own meter, on from what
        // its pre-image charged.
        let key_charged = if cfg!(inf_canary_alias_members_share_walk) {
            write_keys.iter().filter(|wk| wk.hash == hash).map(|wk| wk.charged).max()
        } else {
            None
        };
        let mut shared = StateMeter::removal_after(caps, key_charged.unwrap_or_default());
        let mut swept = false;
        for member in view.members() {
            let Some(root) = ctx.doc_root(member) else { continue };
            let mut own = StateMeter::removal(caps);
            for ord in table.ordinals(*participating) {
                if swept {
                    break;
                }
                let Some(mut index) = table.measured_at(ord) else { continue };
                let shares = cfg!(inf_canary_alias_members_share_walk);
                let meter = if shares { &mut shared } else { &mut own };
                let mut marks = 0u64;
                let limits = &self.limits;
                let marked =
                    eval_keys(&mut index, meter, root, limits, key_buf, Skips::Silent, |key| {
                        marks += mark_held(run, self.bytes, ord as u16, key);
                        Ok(())
                    });
                index.counters().alias_held_marks += marks;
                let role = index.role();
                // A member that cannot be evaluated whole cannot have been
                // inserted whole (ADR-0227 D15).
                let Err(stop) = marked else { continue };
                match verdict(Site::CommitHalf, role, stop, 1) {
                    Verdict::Park(cause) => table.stop(ord, cause),
                    Verdict::Degrade(_) => {
                        if stop == EvalStop::Meter {
                            store_counters.note_removal_degraded(*replay);
                        }
                        stop_set(table, *participating, StopCause::Sweep);
                        swept = true;
                    }
                    other @ (Verdict::Refuse(_)
                    | Verdict::Decline
                    | Verdict::Note(_)
                    | Verdict::Strike
                    | Verdict::DiscardLoaded
                    | Verdict::Stand
                    | Verdict::Skip) => {
                        debug_assert!(false, "an alias member sweeps or parks: {other:?}");
                        table.stop(ord, stop.cause());
                    }
                }
            }
        }
        Some(view)
    }

    /// Inserts `new[ni]`; returns its touched bit. A tree refusal
    /// after the reservation is the backstop, not a control path.
    fn insert_at(&mut self, ni: usize) -> u64 {
        let candidate = self.indexes.scratch.new[ni];
        let ord = candidate.ordinal();
        if self.indexes.scratch.participating & (1 << ord) == 0 {
            return 0;
        }
        let Some(mut index) = self.indexes.table.measured_at(ord) else { return 0 };
        let key = candidate.key_in(self.bytes);
        match index.tree_mut().insert(key, PkRef::from_key_hash(candidate.entry_ref)) {
            Ok(fresh) => {
                index.counters().maint_inserts += 1;
                let strict = index.strict() && self.mode == MaintMode::Strict;
                // Finding the pair present is legal iff an alias
                // holds the key (ADR-0227 D2 rule 3).
                #[cfg(debug_assertions)]
                if strict && !fresh {
                    debug_assert!(self.alias_holds(candidate), "Strict: an insert is fresh");
                }
                let _ = (strict, fresh);
                1 << candidate.ordinal()
            }
            Err(_) => {
                self.indexes.table.stop(ord, StopCause::Shortage);
                0
            }
        }
    }
}

#[cfg(debug_assertions)]
impl BracketDiff<'_, '_> {
    /// Debug-only: does a member of the ref's alias group, outside
    /// the write set, yield `candidate`'s key for its index? An
    /// unfinished walk is not this check's finding.
    fn alias_holds(&mut self, candidate: ScratchEntry) -> bool {
        let ctx = self.ctx;
        let CellIndexes { table, scratch, .. } = &mut *self.indexes;
        let hash = candidate.entry_ref;
        let in_write_set = |key: &[u8]| scratch.write_set_hit(hash, key) == WriteSetHit::Key;
        let (walk, _) =
            alias_view(ctx.index, hash, |_| false, |a| ctx.inspect(a, hash, in_write_set));
        let AliasWalk::Complete(view) = walk else { return true };
        let wanted = candidate.key_in(self.bytes);
        let Some(mut index) = table.measured_at(candidate.ordinal()) else { return true };
        let mut holds = false;
        for member in view.members() {
            let Some(root) = ctx.doc_root(member) else { continue };
            // A check, not a maintenance: it reads at the ceiling.
            let meter = &mut StateMeter::removal(&MaintLimits::SHIPPED);
            let key_buf = &mut scratch.key_buf;
            let limits = &self.limits;
            let _ = eval_keys(&mut index, meter, root, limits, key_buf, Skips::Silent, |encoded| {
                holds |= encoded == wanted;
                Ok(())
            });
        }
        holds
    }
}

// ---- CellStore-level bracket wrappers (the split borrows live here) ----

impl CellStore {
    /// Enters the cell's guard for one bracket's span (ADR-0227 D13).
    /// Every begin site holds it: the plane by an RAII value it takes
    /// before `begin`, the store's own sites around their begin and
    /// commit.
    ///
    /// # Errors
    /// [`IdxMaintRefusal::NoBracket`] while another span is live on the
    /// cell; the open bracket is untouched.
    pub(crate) fn idx_bracket_enter(&mut self) -> Result<(), IdxMaintRefusal> {
        self.idx.enter()
    }

    /// The guard's exit, on every path out of the span. A mark still set
    /// is a lost bracket, closed here.
    pub(crate) fn idx_bracket_exit(&mut self) {
        self.idx.exit();
    }

    /// The bracket pre-half (ADR-0227's table 1, step 1): the write set (hash +
    /// key bytes), the participating set — whole, before anything is
    /// evaluated — the pre-image of every write-set key, the `new`
    /// side's scratch, then the reservation. `Err` ⇒ typed refusal,
    /// nothing changed.
    ///
    /// # Errors
    /// [`IdxMaintRefusal`] — the server maps it to its refusal class.
    pub(crate) fn idx_bracket_begin(
        &mut self,
        keys: &[&[u8]],
        mutation: Option<&PathMutation>,
    ) -> Result<IndexBracket, IdxMaintRefusal> {
        if !self.idx.is_active() {
            return Ok(IndexBracket::unopened());
        }
        self.idx.begin();
        let outcome = self.idx_collect_pre_images(keys, mutation);
        match outcome {
            Ok(()) => {
                self.idx.open();
                Ok(IndexBracket::opened())
            }
            Err(refusal) => {
                self.idx.clear_scratch();
                Err(refusal)
            }
        }
    }

    fn idx_collect_pre_images(
        &mut self,
        keys: &[&[u8]],
        mutation: Option<&PathMutation>,
    ) -> Result<(), IdxMaintRefusal> {
        let max_matches = self.cfg.doc_max_path_matches;
        // The prune applies only to a single-key path mutation whose
        // document exists — creation, deletion, and multi-key
        // commands evaluate in full (ADR-0227 D6). Either way the
        // participating set is whole before the first evaluation
        // (D12).
        match (keys, mutation) {
            ([key], Some(mutation)) if !mutation.program.is_root() => {
                self.idx_collect_prunable(key, mutation, max_matches)?;
            }
            _ => {
                self.idx.window(None)?;
                self.idx.set_participating();
                for key in keys {
                    let hash = self.hash_key(key);
                    self.idx.scratch.note_write_key(hash, key)?;
                }
                self.idx_collect_pass(keys, OldPass::Holders, max_matches)?;
            }
        }
        // The holders of every key first, then the building index on what
        // each key's meter left, so the holders' sums never hold the
        // builder's; the second lookup is a builder's price alone (ADR-0227
        // D15). The building pass runs in the noted order, before `open`
        // sorts the write set, which pairs each key with its run.
        let absent = self.idx.scratch.prune_mask;
        let building = self.idx.table.plan(Half::Removal(absent)).building();
        // The store's builder, pruned or not: its rows begin here, and its
        // exits from the bracket cut back to here (ADR-0227 D17).
        let cut = self.idx.scratch.old_cut();
        let builder = self.idx.table.builder();
        self.idx.scratch.build = builder.map(|(ord, role)| BuildShare::of(ord, role, cut));
        // The plant: one pass measured the building index with the holders.
        if building.is_some() && !cfg!(inf_canary_building_one_pass) {
            self.idx_collect_pass(keys, OldPass::Building, max_matches)?;
        }
        self.idx.scratch.debug_assert_runs_in_old();
        self.idx.reserve_new_side()
    }

    /// Step 1 of the prunable shape, one key: its one lookup decides the
    /// mask before any evaluation (ADR-0227 D6, D12), and the holders'
    /// pass measures the root it found, so a store with no building index
    /// looks the key up once.
    fn idx_collect_prunable(
        &mut self,
        key: &[u8],
        mutation: &PathMutation,
        max_matches: u32,
    ) -> Result<(), IdxMaintRefusal> {
        let hash = self.hash_key(key);
        let CellStore { arena, index, docs, idx, .. } = self;
        let slot = idx.scratch.note_write_key(hash, key)?;
        let root = peek_doc_root(arena, index, docs, key, hash);
        let pruned = root.is_some().then_some(mutation);
        idx.window(pruned)?;
        if let Some(mutation) = pruned {
            idx.set_prune_mask(mutation);
        }
        idx.set_participating();
        idx.collect_step1(OldPass::Holders, slot, root, max_matches)?;
        Ok(())
    }

    /// One pass of step 1 over the write set. The building index's stop is
    /// noted at once and the pass ends (ADR-0227 D17); a holder's spent
    /// meter sweeps the participating set and the bracket opens (D12).
    fn idx_collect_pass(
        &mut self,
        keys: &[&[u8]],
        pass: OldPass,
        max_matches: u32,
    ) -> Result<(), IdxMaintRefusal> {
        for (slot, key) in keys.iter().enumerate() {
            let hash = self.idx.scratch.write_keys[slot].hash;
            let CellStore { arena, index, docs, idx, .. } = self;
            let root = peek_doc_root(arena, index, docs, key, hash);
            let end = idx.collect_step1(pass, slot, root, max_matches)?;
            if matches!(end, OldEnd::Noted(_)) {
                return Ok(());
            }
        }
        Ok(())
    }

    /// The bracket commit-half (ADR-0227 step 6): a key whose admit was
    /// published applies its image stage as staged; a stage whose record
    /// was not written is dropped, and that key, like every key no image
    /// stage covers, is evaluated from the store, then the dedup diff and
    /// the tree ops. Runs after the mutation applied (and, on durable
    /// namespaces, staged); cannot refuse. The admits bound what it
    /// evaluates, so no input reaches the degraded backstop. **A bracket
    /// ends only here** (ADR-0227 D3): there is no abort, so a death the
    /// bracket covered can never be dropped with `old`.
    pub(crate) fn idx_bracket_commit(&mut self, bracket: IndexBracket, mode: MaintMode) {
        let opened = bracket.into_opened();
        if !self.idx.bracket_open() {
            return;
        }
        debug_assert!(opened, "the store's open mark is its own token's");
        self.idx.store_counters.bracket_commits += 1;
        let max_matches = self.cfg.doc_max_path_matches;
        self.idx.debug_assert_left_out();
        self.idx.debug_assert_participation();
        self.idx.park_noted();
        // A published stage's reservation keeps the chunk the next write
        // needs; any other gives back all it took (ADR-0227 D5's release).
        let published = self
            .idx
            .scratch
            .write_keys
            .iter()
            .any(|wk| matches!(wk.admit, AdmitState::Published(Stage::Image | Stage::InPlace)));
        let keep = if published { Keep::Spare } else { Keep::Nothing };
        // The noted keys' bytes, lent out of the scratch for the walk: the
        // evaluation writes the scratch's entry sets and reads no key.
        let key_bytes = core::mem::take(&mut self.idx.scratch.write_key_bytes);
        let mut evaluated = CommitEnd::Fits;
        for slot in 0..self.idx.scratch.write_keys.len() {
            let noted = self.idx.scratch.write_keys[slot];
            if !noted.named {
                continue;
            }
            match noted.admit {
                AdmitState::Published(Stage::Image) => continue,
                // The plant: a stage applied though its record was not written.
                AdmitState::Staged(Stage::Image) if cfg!(inf_canary_stage_without_publish) => {
                    continue;
                }
                AdmitState::Staged(Stage::Image | Stage::InPlace) => {
                    self.idx.store_counters.staged_at_close += 1;
                    self.idx.drop_stage(slot);
                }
                AdmitState::Unadmitted | AdmitState::Published(Stage::InPlace) => {}
            }
            let start = noted.key_off as usize;
            let key = &key_bytes[start..start + usize::from(noted.key_len)];
            let CellStore { arena, index, docs, idx, .. } = self;
            let root = peek_doc_root(arena, index, docs, key, noted.hash);
            debug_assert!(
                idx.scratch.prune_mask == 0 || root.is_some(),
                "a death voids the prune, so a pruned document is alive (ADR-0227 D6)"
            );
            evaluated = idx.collect(noted.hash, root, max_matches);
            if evaluated == CommitEnd::Swept {
                break;
            }
        }
        self.idx.scratch.write_key_bytes = key_bytes;
        if evaluated == CommitEnd::Swept {
            // A holder's stop (ADR-0227 D15, D12): what is evaluated here is
            // bounded by `|old|` and the in-place admits' charge, its scratch
            // owned, so only a lowered removal start, a defect or a plant
            // reaches this. The mutation stands and the participating
            // indexes stop, counted.
            self.idx.sweep_closing();
            self.idx.clear_scratch();
            return;
        }
        let hasher = self.cfg.hasher;
        let CellStore { arena, index, docs, idx, .. } = self;
        idx.apply(mode, &AliasCtx { arena, index, docs, hasher }, max_matches, keep);
    }

    /// `prospect` for `key`'s publication of `idoc` (ADR-0227 D5), on a store
    /// with a live index: the zero-index store's funnel takes `unindexed`, a
    /// constant, on its one branch before any `Result` is built.
    ///
    /// Cold and out of line, a trade for the zero-index store while no wire
    /// command declares an index: its funnel carries none of this code, and
    /// every indexed `JSON.SET` pays the call and the inlining it loses,
    /// ≈ 4 ns on `benches/index_maint.rs`'s one-entry pair, within a run's
    /// placement spread (`#[cold]` is not timed apart from
    /// `#[inline(never)]`). Re-judged once indexed writes are served.
    ///
    /// # Errors
    /// The live lane's refusal; nothing changed.
    #[cold]
    #[inline(never)]
    pub(crate) fn idx_prospect(
        &mut self,
        lane: AdmitLane,
        key: &[u8],
        idoc: &[u8],
    ) -> Result<IdxAdmit, IdxMaintRefusal> {
        let (hash, max_matches) = (self.hash_key(key), self.cfg.doc_max_path_matches);
        self.idx.prospect(lane, hash, key, idoc, max_matches)
    }

    /// The plant: a carried document (`EXPIRE`, `PERSIST`) measured as a
    /// write at the namespace's B; `false` where a holder's stop refuses it.
    #[cfg(inf_canary_expire_measured)]
    pub(crate) fn idx_canary_measure_carried(&mut self, key: &[u8]) -> bool {
        if !self.idx.bracket_open() {
            return true;
        }
        let (hash, max_matches) = (self.hash_key(key), self.cfg.doc_max_path_matches);
        let CellStore { arena, index, docs, idx, .. } = self;
        let Some(root) = peek_doc_root(arena, index, docs, key, hash) else { return true };
        let mark = idx.scratch.mark();
        let measured = idx.measure_insert(Site::Prospect, hash, (root, 0), max_matches);
        idx.scratch.truncate(mark);
        measured.is_ok()
    }

    /// Tests: B, the bracket's caps and a walk's units a tick lowered, the
    /// rows a shipped store cannot reach at a test's size (ADR-0227 D15, D20).
    /// A limit lowers the shipped one and never raises it.
    #[cfg(any(test, feature = "test-support"))]
    pub fn maint_limits_for_test(&mut self, limits: MaintLimits) {
        let shipped = MaintLimits::SHIPPED;
        self.idx.limits = MaintLimits {
            insert_entries_max: limits.insert_entries_max.min(shipped.insert_entries_max),
            entries_max: limits.entries_max.min(shipped.entries_max),
            key_bytes_max: limits.key_bytes_max.min(shipped.key_bytes_max),
            walk_tick_units: limits.walk_tick_units.min(shipped.walk_tick_units),
            removal_entries_max: limits.removal_entries_max.min(shipped.removal_entries_max),
        };
    }

    /// `admit_move` for a rename of `source` onto `target`, on a store with a
    /// live index: the zero-index store's rename takes `unindexed` on its one
    /// branch before any `Result` is built.
    ///
    /// Cold and out of line, the trade `idx_prospect` states: every rename
    /// on an indexed store takes this call, which no bench times.
    ///
    /// # Errors
    /// The refusal; nothing changed.
    #[cold]
    #[inline(never)]
    pub(crate) fn idx_admit_move(
        &mut self,
        source: &[u8],
        target: &[u8],
        record: Option<(inf_alloc::ArenaAddr, usize)>,
    ) -> Result<IdxAdmit, IdxMaintRefusal> {
        let (source_hash, target_hash) = (self.hash_key(source), self.hash_key(target));
        // The count's test first (ADR-0227 D15's move): the source's header
        // and root are read only where a first build is owed its count.
        let owed = record.filter(|_| self.idx.move_owes_count());
        let tape_bytes =
            owed.map(|(addr, _)| self.json_canonical_len(record_at(&self.arena, addr)));
        let max_matches = self.cfg.doc_max_path_matches;
        let CellStore { arena, docs, idx, .. } = self;
        let moved = owed.zip(tape_bytes).and_then(|((addr, len), bytes)| {
            let root = doc::doc_root_at(arena, docs, addr, len);
            debug_assert!(root.is_some(), "a renamed document's record has a root");
            // Widening: a document is under 2³² bytes.
            root.map(|root| (root, TapeBytes(bytes as usize)))
        });
        idx.admit_move((source_hash, source), (target_hash, target), moved, max_matches)
    }

    /// The source's document record, peeked with no read side effect: the
    /// plant `inf_canary_admit_before_resolve` admits before the rename
    /// resolves. A record of another type is `None`, as `rename` passes only
    /// a document's, so the count never measures a string.
    #[cfg(inf_canary_admit_before_resolve)]
    pub(crate) fn idx_peek_record(&self, key: &[u8]) -> Option<(inf_alloc::ArenaAddr, usize)> {
        let hash = self.hash_key(key);
        let addr = self.index.find(hash, |addr| record_at(&self.arena, addr).key() == key)?;
        let view = record_at(&self.arena, addr);
        let doc = view.type_tag() == crate::record::TypeTag::JsonDoc;
        doc.then(|| (addr, view.encoded_len()))
    }

    /// `COPY`'s mini-bracket on its target's store (ADR-0227 D3 rows 4
    /// and 5): the store enters and exits the cell's guard around its
    /// own begin and commit, so a `COPY` inside an open bracket is
    /// refused `NoBracket` before its body runs. The bracket commits on
    /// **every** outcome: the body resolves its target inside it and may
    /// reap an expired indexed target, whose entries leave through the
    /// diff; an unchanged target evaluates to `new = old`, a no-op.
    pub(crate) fn idx_copy_bracket(
        &mut self,
        target: &[u8],
        body: impl FnOnce(&mut CellStore) -> Result<CopyResult, OpError>,
    ) -> Result<CopyResult, OpError> {
        #[cfg(not(inf_canary_mini_skips_guard))]
        self.idx_bracket_enter().map_err(OpError::IndexMaintenance)?;
        let bracket = match self.idx_bracket_begin(&[target], None) {
            Ok(bracket) => bracket,
            Err(refusal) => {
                #[cfg(not(inf_canary_mini_skips_guard))]
                self.idx_bracket_exit();
                return Err(OpError::IndexMaintenance(refusal));
            }
        };
        let result = body(self);
        #[cfg(inf_canary_copy_abort_after_death)]
        if !matches!(result, Ok(CopyResult::Copied)) {
            self.idx_bracket_abort_canary();
        }
        self.idx_bracket_commit(bracket, MaintMode::Strict);
        #[cfg(not(inf_canary_mini_skips_guard))]
        self.idx_bracket_exit();
        result
    }

    /// Today's abort, kept only as the planted bug that proves the
    /// `COPY` row has teeth: it drops `old` after a covered death.
    #[cfg(inf_canary_copy_abort_after_death)]
    fn idx_bracket_abort_canary(&mut self) {
        if self.idx.bracket_open() {
            self.idx.clear_scratch();
        }
    }

    /// The replay arm's pre-half (ADR-0072 D4 / ADR-0227 D7): a bracket
    /// iff the replay dial is armed and the store has a live index,
    /// inside the cell's guard, which it holds around the one record it
    /// applies. Recovery can never refuse a record, so a pre-half
    /// refusal degrades every live index instead (the trees cannot be
    /// maintained truthfully) and replay proceeds unmaintained.
    pub(crate) fn idx_replay_begin(&mut self, key: &[u8]) -> Option<ReplayBracket> {
        let mode = self.idx.replay_mode()?;
        if !self.idx.is_active() {
            return None;
        }
        if self.idx_bracket_enter().is_err() {
            debug_assert!(false, "replay runs no command, so no span holds the guard");
            self.idx.replay_backstop();
            return None;
        }
        match self.idx_bracket_begin(&[key], None) {
            Ok(bracket) => Some(ReplayBracket { bracket, mode }),
            Err(_) => {
                self.idx_bracket_exit();
                self.idx.replay_backstop();
                None
            }
        }
    }

    /// The replay arm's commit-half, then the guard's exit.
    pub(crate) fn idx_replay_end(&mut self, open: ReplayBracket) {
        let ReplayBracket { bracket, mode } = open;
        self.idx_bracket_commit(bracket, mode);
        self.idx_bracket_exit();
    }
}

/// A replayed record's bracket: its token and the dial's mode.
#[must_use = "a replayed record's bracket ends in `idx_replay_end`"]
pub(crate) struct ReplayBracket {
    bracket: IndexBracket,
    mode: MaintMode,
}

impl CellIndexes {
    /// The bracket's end reads the note (ADR-0227 D17): the noted index
    /// parks if a key of the write set changed, published under an admit
    /// or dead where the bracket covers it. A command that changed nothing
    /// leaves it as it was.
    fn park_noted(&mut self) {
        let Some(noted) = self.scratch.noted else { return };
        let changed = self.scratch.write_keys.iter().any(|wk| {
            wk.died || matches!(wk.admit, AdmitState::Published(Stage::Image | Stage::InPlace))
        });
        // The plants: the note does not reach the commit half; it parks the
        // build whatever the command changed.
        let changed = changed || cfg!(inf_canary_unchanged_parks);
        if changed && !cfg!(inf_canary_note_forgotten) {
            self.table.stop(usize::from(noted.ord), noted.cause);
        }
    }

    /// ADR-0227 D12 at the commit-half: every index the bracket can
    /// touch is in the participating set.
    fn debug_assert_participation(&mut self) {
        // A release build pays no plan for a check it cannot make.
        if !cfg!(debug_assertions) || cfg!(inf_canary_lazy_participation) {
            return;
        }
        let absent = self.scratch.prune_mask | self.scratch.noted_mask();
        let mut plan = self.table.plan(Half::Removal(absent));
        while let Some(index) = self.table.next(&mut plan) {
            let ord = index.ord();
            debug_assert!(
                self.scratch.participating & (1 << ord) != 0,
                "index ordinal {ord} can be touched but is not participating"
            );
        }
    }
}

/// Peek a key's document root **without** read side effects: no
/// lazy-expiry reap, no access-tracking touch, and expired-but-
/// unreaped records included — the bracket's pre-image must see the
/// physical record whose entries are in the trees (ADR-0227 D4).
fn peek_doc_root<'a>(
    arena: &'a inf_alloc::Arena,
    index: &Index,
    docs: &'a doc::DocStore,
    key: &[u8],
    hash: u64,
) -> Option<MatchValue<'a>> {
    let addr = index.find(hash, |addr| record_at(arena, addr).key() == key)?;
    let len = record_at(arena, addr).encoded_len();
    doc::doc_root_at(arena, docs, addr, len)
}

#[cfg(test)]
mod tests {
    use super::{AdmitKind, IdxAdmit, NO_SLOT};

    /// A write set's slots at their edges: the first two, and the last below
    /// `NO_SLOT`. As a move's source each also stands where the high half's
    /// three constant codes stand (0, 1 and 2), there beside a key's slot.
    const SLOTS: [u32; 4] = [0, 1, 2, NO_SLOT - 1];

    /// Every kind an admit can say: each constant, and a noted key at every
    /// slot edge with no source and with every source edge.
    fn every_kind() -> Vec<AdmitKind> {
        let mut kinds = vec![AdmitKind::Unindexed, AdmitKind::Unchanged, AdmitKind::Degraded];
        for slot in SLOTS {
            kinds.push(AdmitKind::Noted { slot, source: None });
            kinds.extend(SLOTS.map(|source| AdmitKind::Noted { slot, source: Some(source) }));
        }
        kinds
    }

    /// An admit's word is encoded in `IdxAdmit::of` and decoded in `kind`
    /// alone, so each kind must read back as itself: the oracle is the kind
    /// the word was made from. A bad encode that folds two kinds into one
    /// word (a moveless admit read back as a move from slot 0) is red here.
    #[test]
    fn every_admit_kind_reads_back_from_its_word() {
        let mut made = [false; 4];
        for kind in every_kind() {
            // Names every variant: a new one stops this build until it joins
            // `every_kind` and this table.
            let variant = match kind {
                AdmitKind::Unindexed => 0,
                AdmitKind::Unchanged => 1,
                AdmitKind::Degraded => 2,
                AdmitKind::Noted { .. } => 3,
            };
            made[variant] = true;
            let admit = IdxAdmit::of(kind);
            assert_eq!(admit.kind(), kind, "an admit reads back as the kind it was made from");
            assert_eq!(admit.is_unchanged(), kind == AdmitKind::Unchanged, "{kind:?}");
        }
        assert_eq!(made, [true; 4], "every variant of the kind is made");
    }

    /// A word whose low half names no key and whose high half is no constant's
    /// code is one `IdxAdmit::of` never writes: the decode refuses it.
    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "only `IdxAdmit::of` writes an admit's word")]
    fn a_constant_code_past_the_three_is_refused() {
        let _ = IdxAdmit((3 << 32) | u64::from(NO_SLOT)).kind();
    }
}
