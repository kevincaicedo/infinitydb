//! `JsonDoc` record integration (M3-S03, **ADR-0037**): documents are
//! ordinary records — durable, evictable, version-carrying, tier-able
//! with zero special cases (L2). The record value is self-describing via
//! one form byte:
//!
//! ```text
//! common: form:u8 · deltas_since_full:u16 LE · delta_bytes_since_full:u32 LE ·
//!         lineage:u64 LE
//! form 0 InlineTape: common · canonical idoc bytes (≤ doc_inline_bytes_max)
//! form 1 ArenaTape:  common · addr:u64 LE · len:u32 LE
//! form 2 ArenaTree:  common · root:u64 LE · node_bytes:u32 LE ·
//!                    slack_bytes:u32 LE · frozen_len:u32 LE
//! ```
//!
//! Placement is decided by two thresholds with different owners (ADR-0037
//! D2): the **inline** threshold (default 512 B — measured at S20) picks
//! record-inline vs doc-arena; the **morph** threshold (default 4 KiB —
//! ADR-0036 D8, finalized at S16) picks tape blob vs node tree.
//!
//! Lifecycle law (ADR-0037 D3): every record free or overwrite releases
//! the document payload through [`DocStore::release`]; RENAME transfers
//! the handle; COPY deep-copies through canonical frozen bytes.
//! Accounting is exact at every site — the [`DocDomain`] counters
//! reconcile against the doc arena continuously (the S03 storm AC), and
//! S19 wires them into `INFO memory`.

#[cfg(feature = "doc")]
use crate::store::StoreMut;
use crate::store::Unheld;
#[cfg(feature = "doc")]
use crate::store::{Answer, HeldArena, LiveBody};
#[cfg(feature = "doc")]
use inf_alloc::{Arena, ArenaAddr};
#[cfg(feature = "doc")]
use inf_doc::ser::ReplyTooLarge;
#[cfg(feature = "doc")]
use inf_doc::{
    ApplyError, ApplyOp, ArenaDoc, CanonicalDoc, DocError, DocLimits, DocMemReport, DocRef,
    FreezeScratch, MatchValue, ScalarLane, ScalarPatch, TapeDoc, patch_scalar_in_place,
};
#[cfg(feature = "doc")]
use inf_foundation::{HashedKey, time::Nanos};
#[cfg(feature = "doc")]
use inf_log::DocLineage;

#[cfg(feature = "doc")]
use crate::index_maint::{AdmitLane, IdxAdmit, InPlaceAdmit, InsertEnd};
#[cfg(feature = "doc")]
use crate::keyspace::ReplayError;
#[cfg(feature = "doc")]
use crate::limits::{DOC_BODY_BYTES_MAX, DOC_IDOC_BYTES_MAX};
#[cfg(feature = "doc")]
use crate::record::{MAX_EXPIRE_MS, MAX_KEY_LEN, RecordView, TypeTag, bump_version_in_place};
#[cfg(not(feature = "doc"))]
use crate::record::{RecordView, TypeTag};
#[cfg(feature = "doc")]
use crate::replay_note::{DeltaReading, ReplayLife, ReplayNote};
use crate::store::StoreConfig;
#[cfg(feature = "doc")]
use crate::store::{CellStore, OpError, RecordWrite, SetCond, SetExpire, WriteKind, record_at};

#[cfg(feature = "doc")]
pub(crate) const FORM_INLINE: u8 = 0;
#[cfg(feature = "doc")]
pub(crate) const FORM_TAPE: u8 = 1;
#[cfg(feature = "doc")]
pub(crate) const FORM_TREE: u8 = 2;
#[cfg(feature = "doc")]
pub(crate) const VALUE_PREFIX_LEN: usize = 15;

#[cfg(feature = "doc")]
#[derive(Copy, Clone, Default, Debug)]
pub(crate) struct DocCadence {
    deltas: u16,
    bytes: u32,
}

#[cfg(feature = "doc")]
impl DocCadence {
    fn of_note(note: ReplayNote) -> DocCadence {
        let (deltas, bytes) = note.encode();
        DocCadence { deltas, bytes }
    }

    fn note(self) -> Option<ReplayNote> {
        ReplayNote::decode((self.deltas, self.bytes))
    }

    /// The cadence a live write counts from. Replay's note is none, and a
    /// document replayed with a deadline is due: its first path write logs an
    /// image, so no delta of a later life follows a dated one (ADR-0043 A1.2).
    fn live(self, dated: bool) -> DocCadence {
        if self.note().is_none() {
            return self;
        }
        let due = dated && !cfg!(inf_canary_replay_dated_not_due);
        DocCadence { deltas: if due { DOC_FULL_AFTER_DELTAS - 1 } else { 0 }, bytes: 0 }
    }
}

#[cfg(feature = "doc")]
fn cadence_of(value: &[u8]) -> DocCadence {
    debug_assert!(value.len() >= VALUE_PREFIX_LEN);
    DocCadence {
        deltas: u16::from_le_bytes(value[1..3].try_into().expect("2-byte field")),
        bytes: u32::from_le_bytes(value[3..7].try_into().expect("4-byte field")),
    }
}

/// Replay's one meter: it never refuses a logged write and reads no limit
/// (ADR-0217 D7). The planted canary starts it at the store's path entry
/// limit instead, so a delta whose walk passed a lower one is refused at
/// boot.
#[cfg(feature = "doc")]
fn replay_meter(store: &CellStore) -> inf_doc::path::EntryMeter {
    if cfg!(inf_canary_replay_reads_limit) {
        #[allow(clippy::disallowed_methods, reason = "meter: the planted canary's replay start")]
        let planted = inf_doc::path::EntryMeter::with_limit(store.doc_max_path_entries());
        return planted;
    }
    #[allow(clippy::disallowed_methods, reason = "meter: replay never refuses (ADR-0217 D7)")]
    let meter = inf_doc::path::EntryMeter::replay();
    meter
}

#[cfg(feature = "doc")]
fn lineage_of(value: &[u8]) -> DocLineage {
    debug_assert!(value.len() >= VALUE_PREFIX_LEN);
    let raw = u64::from_le_bytes(value[7..15].try_into().expect("8-byte field"));
    DocLineage::new(raw).expect("store-written document lineage is nonzero")
}

#[cfg(feature = "doc")]
pub(crate) fn lineage_of_record(view: RecordView<'_>) -> DocLineage {
    debug_assert_eq!(view.type_tag(), TypeTag::JsonDoc);
    lineage_of(view.value())
}

#[cfg(feature = "doc")]
pub(crate) fn write_lineage(value: &mut [u8], lineage: DocLineage) {
    debug_assert!(value.len() >= VALUE_PREFIX_LEN);
    value[7..15].copy_from_slice(&lineage.get().to_le_bytes());
}

#[cfg(feature = "doc")]
fn write_prefix(out: &mut [u8], form: u8, cadence: DocCadence, lineage: DocLineage) {
    debug_assert!(out.len() >= VALUE_PREFIX_LEN);
    out[0] = form;
    out[1..3].copy_from_slice(&cadence.deltas.to_le_bytes());
    out[3..7].copy_from_slice(&cadence.bytes.to_le_bytes());
    out[7..15].copy_from_slice(&lineage.get().to_le_bytes());
}

/// Document memory-domain counters (ADR-0037 D5). `tape_bytes` +
/// `arena_bytes` partition the doc arena's live bytes exactly;
/// `slack_bytes` ⊆ `arena_bytes` and `intern_bytes`/`inline_bytes` are
/// attribution overlays (inline idoc bytes already live inside
/// `records_live_bytes`). S19 maps these onto the frozen `doc_*` names.
#[derive(Copy, Clone, Default, PartialEq, Eq, Debug)]
pub struct DocDomain {
    /// idoc tape bytes stored as doc-arena blobs (form 1).
    pub tape_bytes: u64,
    /// Tree node/cell bytes in the doc arena, growth slack included (form 2).
    pub arena_bytes: u64,
    /// Unused tree capacity (subset of `arena_bytes`).
    pub slack_bytes: u64,
    /// Interned key-table bytes inside stored tapes (ADR-0038; overlay).
    pub intern_bytes: u64,
    /// idoc bytes stored inline in record values (form 0; overlay).
    pub inline_bytes: u64,
    /// Live inline-form documents.
    pub inline_docs: u64,
    /// Live document records, all forms.
    pub docs_live: u64,
}

/// Move a counter by `after − before` with overflow checks — domain
/// counters may shrink (tree edits free nodes) but never go negative.
#[cfg(feature = "doc")]
pub(crate) fn shift(counter: &mut u64, before: usize, after: usize) {
    *counter = counter
        .checked_add(after as u64)
        .expect("domain counter overflow")
        .checked_sub(before as u64)
        .expect("domain counter underflow");
}

/// Captured description of a record's document payload — taken *before* a
/// record is freed or overwritten, released only after the destructive
/// step succeeds (the OOM-ordering rule, ADR-0037 D3).
#[cfg(feature = "doc")]
#[derive(Copy, Clone, Debug)]
pub(crate) enum DocPayload {
    /// Not a document record.
    None,
    Inline {
        idoc_len: u32,
        dict_len: u32,
    },
    Blob {
        addr: ArenaAddr,
        len: u32,
    },
    Tree {
        root: DocRef,
        mem: DocMemReport,
    },
}

#[cfg(not(feature = "doc"))]
#[derive(Copy, Clone, Debug)]
pub(crate) enum DocPayload {
    None,
}

/// Describe the document payload of the record at `addr` (`None` for
/// non-document records). Free-standing so the destructured `expire_tick`
/// closure can call it.
#[cfg(feature = "doc")]
pub(crate) fn payload_of(arena: &Arena, addr: ArenaAddr, len: usize) -> DocPayload {
    let view = RecordView::new(arena.bytes(addr, len));
    if view.type_tag() != TypeTag::JsonDoc {
        return DocPayload::None;
    }
    let value = view.value();
    match value[0] {
        FORM_INLINE => {
            let idoc = &value[VALUE_PREFIX_LEN..];
            DocPayload::Inline { idoc_len: idoc.len() as u32, dict_len: dict_len_of(idoc) }
        }
        FORM_TAPE => {
            let (addr, len) = decode_tape_handle(value);
            DocPayload::Blob { addr, len }
        }
        FORM_TREE => {
            let (root, mem, _) = decode_tree_handle(value);
            DocPayload::Tree { root, mem }
        }
        form => unreachable!("store-written form byte is 0..=2, got {form}"),
    }
}

#[cfg(not(feature = "doc"))]
pub(crate) fn payload_of(
    arena: &inf_alloc::Arena,
    addr: inf_alloc::ArenaAddr,
    len: usize,
) -> DocPayload {
    debug_assert!(
        RecordView::new(arena.bytes(addr, len)).type_tag() != TypeTag::JsonDoc,
        "JsonDoc records cannot exist without the doc feature"
    );
    DocPayload::None
}

/// The form-agnostic root of the document record at `addr`
/// (`None` for non-document records). Free-standing — the M4.5-S04
/// maintenance hook calls it from destructured death sites and bracket
/// peeks (ADR-0139 D1); `json_get` shares it. Other functions in this file
/// match on the form byte themselves (`payload_of`, `patch_scalar`,
/// `prefetch_root`, `checkpoint_idoc`, `write_frozen`, `canonical_len`,
/// `plain_bytes`), so the dispatch has more than one implementation.
#[cfg(feature = "doc")]
pub(crate) fn doc_root_at<'a>(
    arena: &'a Arena,
    docs: &'a DocStore,
    addr: ArenaAddr,
    len: usize,
) -> Option<MatchValue<'a>> {
    let view = RecordView::new(arena.bytes(addr, len));
    if view.type_tag() != TypeTag::JsonDoc {
        return None;
    }
    let value = view.value();
    Some(match value[0] {
        FORM_INLINE => TapeDoc::from_validated_bytes(&value[VALUE_PREFIX_LEN..]).root(),
        FORM_TAPE => {
            let (baddr, blen) = decode_tape_handle(value);
            let bytes = docs.arena.bytes(baddr, blen as usize);
            TapeDoc::from_validated_bytes(bytes).root()
        }
        FORM_TREE => {
            let (root, mem, _) = decode_tree_handle(value);
            ArenaDoc::from_parts(root, mem).root_value(&docs.arena)
        }
        form => unreachable!("store-written form byte is 0..=2, got {form}"),
    })
}

// ---- handle codecs (store-written bytes only — ADR-0037 D1) ---------------

#[cfg(feature = "doc")]
fn encode_tape_handle(
    addr: ArenaAddr,
    len: u32,
    cadence: DocCadence,
    lineage: DocLineage,
) -> [u8; 27] {
    let mut out = [0u8; 27];
    write_prefix(&mut out, FORM_TAPE, cadence, lineage);
    out[15..23].copy_from_slice(&addr.to_raw().to_le_bytes());
    out[23..27].copy_from_slice(&len.to_le_bytes());
    out
}

#[cfg(feature = "doc")]
fn decode_tape_handle(value: &[u8]) -> (ArenaAddr, u32) {
    debug_assert_eq!(value.len(), 27, "tape handle is exactly 27 bytes");
    let raw = u64::from_le_bytes(value[15..23].try_into().expect("8-byte field"));
    let addr = ArenaAddr::from_raw(raw).expect("store-written handles hold 48-bit addresses");
    let len = u32::from_le_bytes(value[23..27].try_into().expect("4-byte field"));
    (addr, len)
}

#[cfg(feature = "doc")]
fn encode_tree_handle(
    root: DocRef,
    mem: DocMemReport,
    frozen_len: u32,
    cadence: DocCadence,
    lineage: DocLineage,
) -> [u8; 35] {
    debug_assert!(mem.node_bytes <= u32::MAX as usize);
    debug_assert!(mem.slack_bytes <= u32::MAX as usize);
    let mut out = [0u8; 35];
    write_prefix(&mut out, FORM_TREE, cadence, lineage);
    out[15..23].copy_from_slice(&root.to_raw().to_le_bytes());
    out[23..27].copy_from_slice(&(mem.node_bytes as u32).to_le_bytes());
    out[27..31].copy_from_slice(&(mem.slack_bytes as u32).to_le_bytes());
    out[31..35].copy_from_slice(&frozen_len.to_le_bytes());
    out
}

#[cfg(feature = "doc")]
fn decode_tree_handle(value: &[u8]) -> (DocRef, DocMemReport, u32) {
    debug_assert_eq!(value.len(), 35, "tree handle is exactly 35 bytes");
    let raw = u64::from_le_bytes(value[15..23].try_into().expect("8-byte field"));
    let root = DocRef::from_raw(raw).expect("store-written handles hold valid refs");
    let node_bytes = u32::from_le_bytes(value[23..27].try_into().expect("4-byte field")) as usize;
    let slack_bytes = u32::from_le_bytes(value[27..31].try_into().expect("4-byte field")) as usize;
    let frozen_len = u32::from_le_bytes(value[31..35].try_into().expect("4-byte field"));
    (root, DocMemReport { node_bytes, slack_bytes }, frozen_len)
}

/// Interned key-table region length of stored idoc bytes (0 when plain).
#[cfg(all(feature = "doc", feature = "doc-intern-keys"))]
pub(crate) fn dict_len_of(idoc: &[u8]) -> u32 {
    TapeDoc::from_validated_bytes(idoc).dict_len() as u32
}

#[cfg(all(feature = "doc", not(feature = "doc-intern-keys")))]
pub(crate) fn dict_len_of(_idoc: &[u8]) -> u32 {
    0
}

// ---- DocStore --------------------------------------------------------------

/// Per-store document state: the document arena, the domain counters, and
/// a reusable ingest scratch buffer. A fieldless no-op without the `doc`
/// feature (ADR-0037 D7).
pub(crate) struct DocStore {
    /// The document arena, behind the typed free (ADR-0224 D2).
    #[cfg(feature = "doc")]
    pub(crate) arena: HeldArena,
    #[cfg(feature = "doc")]
    pub(crate) domain: DocDomain,
    #[cfg(feature = "doc")]
    scratch: Vec<u8>,
    #[cfg(feature = "doc")]
    freeze: FreezeScratch,
    #[cfg(feature = "doc")]
    next_lineage: u64,
}

/// Feature-neutral snapshot consumed by `CellStore::report`. The live
/// partition stays in `domain`; allocator residency and retained scratch
/// are separate RSS-side domains so overlays are never double-counted.
#[derive(Copy, Clone, Default, Debug)]
pub(crate) struct DocStoreReport {
    pub domain: DocDomain,
    pub resident_bytes: u64,
    pub scratch_bytes: u64,
}

/// A document body's bytes as its `Edited` names them: the record's for an
/// inline body (the body is the record), the blob's for a tape, a tree's
/// nodes and slack, as a retirement measures a payload.
#[cfg(feature = "doc")]
fn body_bytes(payload: DocPayload, record_len: usize) -> u64 {
    match payload {
        DocPayload::None | DocPayload::Inline { .. } => record_len as u64,
        DocPayload::Blob { len, .. } => u64::from(len),
        DocPayload::Tree { mem, .. } => (mem.node_bytes + mem.slack_bytes) as u64,
    }
}

#[cfg(feature = "doc")]
impl DocStore {
    /// The ADR-0043 scalar probe over the record at `(addr, len)` in
    /// whichever form it is stored, its tree's accounting and handle kept.
    /// `admit` is asked once, before the probe's write.
    /// `unheld` is the answer for the document's body: no reader holds it.
    fn patch_scalar(
        &mut self,
        arena: &mut HeldArena,
        (addr, len): (ArenaAddr, usize),
        program: &inf_doc::PathProgram,
        op: &ApplyOp<'_>,
        admit: impl FnOnce() -> ScalarLane,
        unheld: &Unheld,
    ) -> Result<ScalarPatch, ApplyError> {
        let view = RecordView::new(arena.bytes(addr, len));
        let value_off = view.value_offset();
        match view.value()[0] {
            FORM_INLINE => {
                let record = arena.bytes_mut(unheld, len);
                patch_scalar_in_place(
                    &mut record[value_off + VALUE_PREFIX_LEN..],
                    program,
                    op,
                    admit,
                )
            }
            FORM_TAPE => {
                let (_, doc_len) = decode_tape_handle(view.value());
                patch_scalar_in_place(
                    self.arena.bytes_mut(unheld, doc_len as usize),
                    program,
                    op,
                    admit,
                )
            }
            FORM_TREE => {
                let cadence = cadence_of(view.value());
                let lineage = lineage_of(view.value());
                let (_, before, frozen_len) = decode_tree_handle(view.value());
                let (mut doc, tree_arena) = self.arena.lend_tree(unheld, before);
                let verdict = doc.patch_scalar(tree_arena, program, op, admit)?;
                if matches!(verdict, ScalarPatch::Number(_) | ScalarPatch::Toggled(_)) {
                    let after = doc.report();
                    shift(&mut self.domain.arena_bytes, before.node_bytes, after.node_bytes);
                    shift(&mut self.domain.slack_bytes, before.slack_bytes, after.slack_bytes);
                    let handle =
                        encode_tree_handle(doc.root_ref(), after, frozen_len, cadence, lineage);
                    let record = arena.doc_shell_mut(addr, len, unheld);
                    record[value_off..value_off + 35].copy_from_slice(&handle);
                }
                Ok(verdict)
            }
            other => unreachable!("store-written form byte is 0..=2, got {other}"),
        }
    }

    /// A document store over `arena`, which only a store's construction
    /// builds (ADR-0224 D2); a flush takes [`reset`](Self::reset).
    pub(crate) fn new(arena: HeldArena) -> DocStore {
        DocStore {
            arena,
            domain: DocDomain::default(),
            scratch: Vec::new(),
            freeze: FreezeScratch::default(),
            next_lineage: DocLineage::FIRST.get(),
        }
    }

    /// A flush's reset over a fresh `arena`: the lineage is monotonic per
    /// store across a flush (ADR-0043 D6), so a document recreated after
    /// `FLUSH*` never takes an identity the flushed store issued. The
    /// literal names every field, so each new one is kept or restarted here.
    pub(crate) fn reset(&mut self, arena: HeldArena) {
        *self = DocStore {
            arena,
            domain: DocDomain::default(),
            scratch: Vec::new(),
            freeze: FreezeScratch::default(),
            next_lineage: self.next_lineage,
        };
    }

    #[inline]
    /// A document retired while a reader held it is counted by the cell's
    /// retained account, not here: the domain's tape, tree and slack bytes
    /// subtract what the arena keeps (ADR-0212 OD-13).
    pub fn report(&self) -> DocStoreReport {
        let kept = self.arena.retained();
        let mut domain = self.domain;
        domain.tape_bytes -= kept.tape_bytes;
        domain.arena_bytes -= kept.tree_bytes;
        domain.slack_bytes -= kept.slack_bytes;
        DocStoreReport {
            domain,
            resident_bytes: self.arena.report().resident_bytes,
            scratch_bytes: (self.scratch.capacity() + self.freeze.bytes()) as u64,
        }
    }

    /// Logical document bytes held in the dedicated arena. Kept separate
    /// from allocator residency so reconciliation does not become
    /// tautological with the S19 attribution report.
    #[inline]
    pub fn live_bytes(&self) -> u64 {
        self.arena.report().live_bytes
    }

    /// Phase 3 of the staged lookup pipeline (ADR-0044): the record head
    /// was hinted in the preceding pass, so decode only store-written
    /// document framing and hint the first canonical-tape lines. The exact
    /// key check remains in EXECUTE; a fingerprint collision only wastes
    /// these hints.
    #[inline]
    pub fn prefetch_root(&self, view: RecordView<'_>) {
        if view.type_tag() != TypeTag::JsonDoc {
            return;
        }
        let value = view.value();
        let tape = match value[0] {
            FORM_INLINE => &value[VALUE_PREFIX_LEN..],
            FORM_TAPE => {
                let (addr, len) = decode_tape_handle(value);
                self.arena.bytes(addr, len as usize)
            }
            FORM_TREE => return,
            form => unreachable!("store-written form byte is 0..=2, got {form}"),
        };
        inf_simd::prefetch_read(tape.as_ptr());
        if tape.len() > 64 {
            inf_simd::prefetch_read(tape.as_ptr().wrapping_add(64));
        }
    }

    pub(crate) fn allocate_lineage(&mut self) -> DocLineage {
        let lineage = DocLineage::new(self.next_lineage)
            .expect("document lineage space exhausted after 2^64 incarnations");
        self.next_lineage = self.next_lineage.checked_add(1).unwrap_or(0);
        lineage
    }

    fn observe_lineage(&mut self, lineage: DocLineage) {
        if lineage.get() >= self.next_lineage && self.next_lineage != 0 {
            self.next_lineage = lineage.get().checked_add(1).unwrap_or(0);
        }
    }

    /// Release a captured payload no reader holds: frees blob bytes / tree
    /// subtrees and keeps the domain exact. The one choke point (ADR-0037
    /// D3); `unheld` is the hold table's answer for the payload's body.
    pub fn release(&mut self, payload: DocPayload, unheld: Unheld) {
        match payload {
            DocPayload::None | DocPayload::Inline { .. } => {
                self.release_logical(payload);
                return;
            }
            DocPayload::Blob { addr, len } => {
                let dict_len = dict_len_of(self.arena.bytes(addr, len as usize));
                self.arena.free(unheld, len as usize);
                shift(&mut self.domain.tape_bytes, len as usize, 0);
                shift(&mut self.domain.intern_bytes, dict_len as usize, 0);
            }
            DocPayload::Tree { root, mem } => {
                let (tree, arena) = self.arena.lend_tree_to_free(unheld, mem);
                debug_assert!(tree.root_ref() == root, "the answer names another tree");
                tree.free(arena);
                shift(&mut self.domain.arena_bytes, mem.node_bytes, 0);
                shift(&mut self.domain.slack_bytes, mem.slack_bytes, 0);
            }
        }
        self.domain.docs_live -= 1;
    }

    /// Release a payload whose body is its record's, or none: the domain's
    /// counters only, the record retired with it.
    pub fn release_logical(&mut self, payload: DocPayload) {
        match payload {
            DocPayload::None => {}
            DocPayload::Inline { idoc_len, dict_len } => {
                shift(&mut self.domain.inline_bytes, idoc_len as usize, 0);
                shift(&mut self.domain.intern_bytes, dict_len as usize, 0);
                self.domain.inline_docs -= 1;
                self.domain.docs_live -= 1;
            }
            DocPayload::Blob { .. } | DocPayload::Tree { .. } => {
                debug_assert!(false, "a blob or a tree takes the hold table's answer");
            }
        }
    }
}

/// Canonical checkpoint bytes for one live document. Plain tape forms
/// borrow their storage directly; arena trees serialize into the store's
/// recycled freeze buffers (ADR-0043 D7).
#[cfg(feature = "doc")]
pub(crate) fn checkpoint_idoc<'a>(
    docs: &'a mut DocStore,
    view: RecordView<'a>,
) -> Result<&'a [u8], OpError> {
    debug_assert_eq!(view.type_tag(), TypeTag::JsonDoc);
    let stored = match view.value()[0] {
        FORM_INLINE => &view.value()[VALUE_PREFIX_LEN..],
        FORM_TAPE => {
            let (addr, len) = decode_tape_handle(view.value());
            docs.arena.bytes(addr, len as usize)
        }
        FORM_TREE => {
            let (root, mem, _) = decode_tree_handle(view.value());
            return ArenaDoc::from_parts(root, mem)
                .freeze_recycled(&docs.arena, &mut docs.freeze)
                .map_err(op_from_doc);
        }
        form => unreachable!("store-written form byte is 0..=2, got {form}"),
    };
    #[cfg(feature = "doc-intern-keys")]
    if stored[3] & inf_doc::FLAG_INTERNED != 0 {
        inf_doc::intern::unintern_into(stored, &mut docs.scratch);
        return Ok(&docs.scratch);
    }
    Ok(stored)
}

#[cfg(not(feature = "doc"))]
impl DocStore {
    pub fn new(_cfg: &StoreConfig) -> DocStore {
        DocStore {}
    }

    #[inline]
    pub fn report(&self) -> DocStoreReport {
        DocStoreReport::default()
    }

    #[inline]
    pub fn prefetch_root(&self, _view: RecordView<'_>) {}

    pub fn release(&mut self, _payload: DocPayload, _unheld: Unheld) {}

    pub fn release_logical(&mut self, _payload: DocPayload) {}
}

// ---- CellStore document API (feature `doc`) --------------------------------

/// Options for [`StoreMut::json_set`] (root document writes). TTL
/// semantics are the caller's (S11 pins them against the oracle).
#[cfg(feature = "doc")]
#[derive(Copy, Clone, Debug, Default)]
pub struct JsonSetOptions {
    pub cond: SetCond,
    pub expire: SetExpire,
}

#[cfg(feature = "doc")]
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum JsonSetOutcome {
    /// A live document holds the set's value.
    Applied,
    /// NX/XX condition not met.
    Skipped,
    /// The deadline was before the clock's origin: no document is left, an
    /// existing one deleted, and a caller logs the key's delete.
    Removed,
}

/// Result of the allocation-free scalar patch probe (ADR-0043 D1).
/// `None` at the API boundary means the key itself is missing; `Missing`
/// here means the document exists but the simple path does not.
#[cfg(feature = "doc")]
pub type JsonScalarPatch = ScalarPatch;

/// Post-command choice consumed immediately by `stage_durable_effects`.
#[cfg(feature = "doc")]
#[derive(Debug)]
pub enum JsonLogDecision {
    Delta { lineage: DocLineage, base_version: u32, post_len: u32 },
    Full { lineage: DocLineage, version: u32, idoc: Vec<u8>, expire_at_ms: Option<u64> },
}

#[cfg(feature = "doc")]
const DOC_FULL_AFTER_DELTAS: u16 = 64;

#[cfg(feature = "doc")]
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(crate) enum DocReplayOutcome {
    Applied,
    /// ADR-0043 A1.3 (a).
    Rebased,
    /// ADR-0043 A1.3 (b), and (c) where it does not fit; `first` since the
    /// document's image.
    Merged {
        fits: bool,
        first: bool,
    },
    SkippedStale,
    /// Behind a document the image cannot have taken it from.
    Dropped,
    SkippedMissing,
}

/// Durable facts recorded alongside a delta so replay never consults
/// mutable boot-time limits or confuses key incarnations.
#[cfg(feature = "doc")]
#[derive(Copy, Clone, Debug)]
pub(crate) struct DocDeltaWitness {
    pub lineage: DocLineage,
    pub base_version: u32,
    pub match_count: u32,
    pub post_len: u32,
}

/// Metadata stored in the document record prefix alongside canonical bytes.
#[cfg(feature = "doc")]
#[derive(Copy, Clone, Debug)]
pub(crate) struct DocWriteMeta {
    pub lineage: DocLineage,
    pub version: u32,
    pub expire_at_ms: Option<u64>,
    pub cadence: DocCadence,
}

/// A resolved document read: the form-agnostic root plus the record
/// version (the WATCH/CAS epoch — M6 consumes it).
#[cfg(feature = "doc")]
#[derive(Debug)]
pub struct JsonRead<'a> {
    pub root: MatchValue<'a>,
    pub version: u32,
}

#[cfg(feature = "doc")]
impl CellStore {
    /// Canonical full-image size for durable admission, without access
    /// tracking, expiry reaping, or tree freezing. `None` means the key is
    /// absent, expired, or not a document.
    pub fn json_log_image_bytes(&self, key: &[u8], now: Nanos) -> Option<usize> {
        let (addr, _) = self.json_log_record(key, now)?;
        let view = record_at(&self.arena, addr);
        if view.type_tag() != TypeTag::JsonDoc {
            return None;
        }
        Some(self.json_canonical_len(view) as usize)
    }

    /// The namespace's document bounds under the record clamp: what every
    /// live parse and path mutation of this store may produce (ADR-0169
    /// D2). The one answer to "how large and how deep may a document be".
    #[inline]
    pub fn doc_limits(&self) -> DocLimits {
        record_doc_limits(self.cfg.doc_max_depth, self.cfg.doc_max_bytes)
    }

    /// Namespace-resolved ingest limits (M3-S11: the command layer
    /// constructs parsers from the target store's config — that IS the
    /// per-namespace resolution ADR-0039 D5 named). The text axis is the
    /// configured size; the document axes are [`Self::doc_limits`].
    #[inline]
    pub fn doc_parse_limits(&self) -> inf_doc::ParseLimits {
        inf_doc::ParseLimits { doc: self.doc_limits(), max_text: self.cfg.doc_max_bytes }
    }

    /// Namespace-resolved path-text cap (ADR-0217 D12; the S10 cache
    /// enforces it before the lookup).
    #[inline]
    pub fn doc_max_path_bytes(&self) -> usize {
        self.cfg.doc_max_path_bytes
    }

    /// Namespace-resolved match-set cap (ADR-0217 D6's declared product
    /// limit — S22 documents it in the matrix).
    #[inline]
    pub fn doc_max_path_matches(&self) -> u32 {
        self.cfg.doc_max_path_matches
    }

    /// The entries one command's meter starts with on this store (ADR-0244
    /// D1): its namespace's `PATH-ENTRIES-MAX`, else the ceiling.
    #[inline]
    pub fn doc_max_path_entries(&self) -> u64 {
        u64::from(self.cfg.doc_max_path_entries.get())
    }

    /// Namespace-resolved reply budget (ADR-0173 D1): one account for the
    /// whole RESP reply of a `JSON.*` command, `JSON.MGET` across cells
    /// included; a reply that would cross it answers the pinned
    /// `ERR reply too large` in place of everything the command wrote. With
    /// [`crate::Keyspace::ns_doc_reply_limit`], which reads a namespace's
    /// without making its store, the way to a [`ReplyLimit`]: both build it
    /// from the store config, so no number of the budget leaves this crate.
    #[inline]
    pub fn doc_reply_limit(&self) -> ReplyLimit {
        ReplyLimit::configured(&self.cfg)
    }

    /// The document memory domain (S19 wires this into reports/`INFO`).
    #[inline]
    pub fn doc_domain(&self) -> DocDomain {
        self.docs.domain
    }

    /// Doc-arena live bytes — the reconciliation counterpart of
    /// [`doc_domain`](Self::doc_domain) (`tape_bytes + arena_bytes`).
    #[inline]
    pub fn doc_live_bytes(&self) -> u64 {
        self.docs.live_bytes()
    }

    // ---- internals ----

    /// Resolve for post-command log staging without LRU/LFU touch or lazy
    /// expiry mutation. An expired physical residue is logically absent.
    fn json_log_record(&self, key: &[u8], now: Nanos) -> Option<(ArenaAddr, usize)> {
        let hash = self.hash_key(key);
        let arena = &self.arena;
        let addr = self.index.find(hash, |addr| record_at(arena, addr).key() == key)?;
        let view = record_at(arena, addr);
        (!view.is_expired(now)).then_some((addr, view.encoded_len()))
    }

    /// Canonical plain bytes of a resolved document record.
    pub(crate) fn frozen_bytes_of(&self, view: RecordView<'_>) -> Result<Vec<u8>, OpError> {
        self.docs.frozen_bytes(view)
    }

    /// Canonical plain idoc length without materializing an uninterned
    /// image or freezing a tree. This is the exact durable-admission and
    /// cadence byte axis (ADR-0043 D2/D8).
    pub(crate) fn json_canonical_len(&self, view: RecordView<'_>) -> u32 {
        self.docs.canonical_len(view)
    }

    /// Owned plain canonical tape bytes of an inline/blob record —
    /// un-interned if the stored form was interned (ADR-0038 D3).
    fn stored_plain_bytes(&self, view: RecordView<'_>) -> Vec<u8> {
        self.docs.plain_bytes(view)
    }
}

/// A document record's stored bytes, read through the document arena that
/// holds its body: one place for the store's commands and an index read's
/// leg, which holds the arena and this store apart.
#[cfg(feature = "doc")]
impl DocStore {
    /// Canonical plain bytes of a resolved document record: the whole form
    /// of [`write_frozen`](Self::write_frozen), into a buffer of its own.
    pub(crate) fn frozen_bytes(&self, view: RecordView<'_>) -> Result<Vec<u8>, OpError> {
        let mut out = Vec::new();
        let scratch = &mut FreezeScratch::default();
        self.write_frozen(view, &mut out, scratch, inf_doc::limits::DOC_BYTES_MAX)?;
        Ok(out)
    }

    /// Whether `view`'s document is held in the tree form, the one form
    /// [`write_frozen`](Self::write_frozen) freezes under its body bound;
    /// the inline and tape forms are copied or uninterned whole.
    pub(crate) fn is_tree_form(view: RecordView<'_>) -> bool {
        debug_assert_eq!(view.type_tag(), TypeTag::JsonDoc);
        view.value()[0] == FORM_TREE
    }

    /// [`frozen_bytes`](Self::frozen_bytes) appended at the end of `out`,
    /// exactly [`canonical_len`](Self::canonical_len) bytes: a tape copied
    /// or uninterned, a tree frozen with `scratch`'s frames under
    /// `freeze_body_bytes_max` body bytes (`DOC_BYTES_MAX`, but for the
    /// index leg's fault point). The bytes before them stay; on an error
    /// `out` is cut back to its length before the call.
    pub(crate) fn write_frozen(
        &self,
        view: RecordView<'_>,
        out: &mut Vec<u8>,
        scratch: &mut FreezeScratch,
        freeze_body_bytes_max: usize,
    ) -> Result<(), OpError> {
        debug_assert_eq!(view.type_tag(), TypeTag::JsonDoc);
        let value = view.value();
        let stored: &[u8] = match value[0] {
            FORM_INLINE => &value[VALUE_PREFIX_LEN..],
            FORM_TAPE => {
                let (addr, len) = decode_tape_handle(value);
                self.arena.bytes(addr, len as usize)
            }
            FORM_TREE => {
                let (root, mem, _) = decode_tree_handle(value);
                let doc = ArenaDoc::from_parts(root, mem);
                return doc
                    .freeze_append(&self.arena, out, scratch, freeze_body_bytes_max)
                    .map_err(op_from_doc);
            }
            form => unreachable!("store-written form byte is 0..=2, got {form}"),
        };
        #[cfg(feature = "doc-intern-keys")]
        if stored[3] & inf_doc::FLAG_INTERNED != 0 {
            inf_doc::intern::unintern_append(stored, out);
            return Ok(());
        }
        out.extend_from_slice(stored);
        Ok(())
    }

    /// Canonical plain idoc length without materializing an uninterned
    /// image or freezing a tree. This is the exact durable-admission and
    /// cadence byte axis (ADR-0043 D2/D8).
    pub(crate) fn canonical_len(&self, view: RecordView<'_>) -> u32 {
        debug_assert_eq!(view.type_tag(), TypeTag::JsonDoc);
        let value = view.value();
        let stored = match value[0] {
            FORM_INLINE => &value[VALUE_PREFIX_LEN..],
            FORM_TAPE => {
                let (addr, len) = decode_tape_handle(value);
                self.arena.bytes(addr, len as usize)
            }
            FORM_TREE => return decode_tree_handle(value).2,
            form => unreachable!("store-written form byte is 0..=2, got {form}"),
        };
        #[cfg(feature = "doc-intern-keys")]
        if stored[3] & inf_doc::FLAG_INTERNED != 0 {
            return u32::try_from(inf_doc::intern::uninterned_len(stored))
                .expect("idoc length is u24");
        }
        stored.len() as u32
    }

    /// Owned plain canonical tape bytes of an inline/blob record —
    /// un-interned if the stored form was interned (ADR-0038 D3).
    fn plain_bytes(&self, view: RecordView<'_>) -> Vec<u8> {
        let value = view.value();
        let stored: &[u8] = match value[0] {
            FORM_INLINE => &value[VALUE_PREFIX_LEN..],
            FORM_TAPE => {
                let (baddr, blen) = decode_tape_handle(value);
                self.arena.bytes(baddr, blen as usize)
            }
            form => unreachable!("tape bytes exist only for forms 0/1, got {form}"),
        };
        #[cfg(feature = "doc-intern-keys")]
        if stored[3] & inf_doc::FLAG_INTERNED != 0 {
            return inf_doc::intern::unintern(stored);
        }
        stored.to_vec()
    }
}

#[cfg(feature = "doc")]
impl StoreMut<'_> {
    /// The stored bytes of the document `body`, lent for one step of a
    /// stream's emitter (ADR-0229 D9): the body's version, the one its read
    /// holds, keeps its bytes at one address until its last hold returns,
    /// so each step is lent them again and the emitter keeps positions,
    /// never a borrow. An inline body's bytes are its record's; a tape's
    /// are its blob's in the document arena, read with no look at the
    /// record, which a retirement frees unheld. `None` for a body of
    /// another store or instance, or one that is not a stored document (a
    /// tree form is unreachable: its threshold has no config key).
    #[must_use]
    pub fn doc_bytes(&self, body: LiveBody) -> Option<&[u8]> {
        if body.store() != self.store_key() {
            return None;
        }
        match body.payload() {
            DocPayload::Inline { .. } => {
                let value = record_at(&self.store.arena, body.record()).value();
                debug_assert_eq!(value[0], FORM_INLINE, "a held inline body is its record");
                Some(&value[VALUE_PREFIX_LEN..])
            }
            DocPayload::Blob { addr, len } => Some(self.store.docs.arena.bytes(addr, len as usize)),
            DocPayload::None | DocPayload::Tree { .. } => None,
        }
    }
}

#[cfg(feature = "doc")]
impl StoreMut<'_> {
    /// Tests: the match cap lowered under stored documents, which a shipped
    /// store cannot do (it has no setter, so a stored state fits the cap its
    /// holders measure at step 1; ADR-0223 D15). It lowers and never raises.
    #[cfg(any(test, feature = "test-support"))]
    pub fn doc_max_path_matches_for_test(&mut self, max_matches: u32) {
        self.store.cfg.doc_max_path_matches = self.store.cfg.doc_max_path_matches.min(max_matches);
    }

    /// `JSON.SET key $ value` (root set). `idoc` is the receipt of a
    /// canonical plain document (ADR-0169 D4). Version chains like `SET`;
    /// setting over a non-document key is `WrongType` (ADR-0037 D6); a
    /// document no `DocFull` can carry answers `TooLarge` first.
    pub fn json_set(
        &mut self,
        key: &[u8],
        idoc: &CanonicalDoc<'_>,
        opts: JsonSetOptions,
        now: Nanos,
    ) -> Result<JsonSetOutcome, OpError> {
        if key.len() > MAX_KEY_LEN || !doc_fits_record(idoc) {
            return Err(OpError::TooLarge);
        }
        // The lookup, the admit and the record write take this one pair, made
        // under this store's secret (ADR-0232 K1).
        let key = self.hashed(key);
        let existing = self.resolve_pair(key, now);
        let old_view =
            existing.map(|(addr, len)| RecordView::new(self.store.arena.bytes(addr, len)));
        if let Some(v) = old_view
            && v.type_tag() != TypeTag::JsonDoc
        {
            return Err(OpError::WrongType);
        }
        let applies = match opts.cond {
            SetCond::Always => true,
            SetCond::IfAbsent => existing.is_none(),
            SetCond::IfPresent => existing.is_some(),
        };
        if !applies {
            return Ok(JsonSetOutcome::Skipped);
        }
        let version = old_view.map_or(1, |v| v.version().wrapping_add(1));
        let old_deadline = old_view.and_then(|v| v.expire_at_ms());
        let expire_at_ms = match opts.expire {
            SetExpire::Clear => None,
            SetExpire::Keep => old_deadline,
            SetExpire::At(at) => Some((at.0 / 1_000_000).min(MAX_EXPIRE_MS)),
            // Expired at every reading of the clock (ADR-0111 A1): the
            // overwrite is a delete, and a new key never takes a lineage.
            SetExpire::BeforeOrigin => {
                if let Some((addr, len)) = existing {
                    let _ = self.free_record(key.hash().get(), addr, len);
                }
                return Ok(JsonSetOutcome::Removed);
            }
        };
        let lineage =
            old_view.map_or_else(|| self.store.docs.allocate_lineage(), |v| lineage_of(v.value()));
        self.json_write_value(
            key,
            existing,
            idoc,
            DocWriteMeta { lineage, version, expire_at_ms, cadence: DocCadence::default() },
            AdmitLane::Live,
        )?;
        Ok(JsonSetOutcome::Applied)
    }

    /// Read a document as a form-agnostic cursor (expire-on-read applies,
    /// like every read). `WrongType` for non-document records.
    pub fn json_get(&mut self, key: &[u8], now: Nanos) -> Result<Option<JsonRead<'_>>, OpError> {
        let Some((addr, len)) = self.resolve(key, now) else {
            self.store.stats.keyspace_misses += 1;
            return Ok(None);
        };
        self.store.stats.keyspace_hits += 1;
        let view = RecordView::new(self.store.arena.bytes(addr, len));
        if view.type_tag() != TypeTag::JsonDoc {
            return Err(OpError::WrongType);
        }
        let version = view.version();
        let root = doc_root_at(&self.store.arena, &self.store.docs, addr, len)
            .expect("type tag checked: the record is a document");
        Ok(Some(JsonRead { root, version }))
    }

    /// Exact bytes attributable to one document key for
    /// `JSON.DEBUG MEMORY`: record allocation request plus any external
    /// doc-arena allocation request. Shared cell pools and allocator slack
    /// have no honest per-key partition and remain in `INFO memory`; this is
    /// therefore deliberately `partial` relative to RedisJSON.
    pub fn json_memory_usage(&mut self, key: &[u8], now: Nanos) -> Result<Option<u64>, OpError> {
        let Some((addr, len)) = self.resolve(key, now) else { return Ok(None) };
        let view = RecordView::new(self.store.arena.bytes(addr, len));
        if view.type_tag() != TypeTag::JsonDoc {
            return Err(OpError::WrongType);
        }
        let external = match payload_of(&self.store.arena, addr, len) {
            DocPayload::Inline { .. } => 0,
            DocPayload::Blob { len, .. } => u64::from(len),
            DocPayload::Tree { mem, .. } => mem.node_bytes as u64,
            DocPayload::None => unreachable!("the record type was checked above"),
        };
        Ok(Some(len as u64 + external))
    }

    /// Try the ADR-0043 allocation-free same-width scalar lane. The
    /// canonical general planner remains the fallback on `Unsupported`.
    /// A committed patch bumps the record version exactly once.
    pub fn json_patch_scalar(
        &mut self,
        key: &[u8],
        program: &inf_doc::PathProgram,
        op: &ApplyOp<'_>,
        now: Nanos,
    ) -> Result<Option<JsonScalarPatch>, OpError> {
        self.json_patch_scalar_on(key, program, op, now, AdmitLane::Live)
    }

    /// The scalar lane for a live command or a replayed record. The probe
    /// asks its admit once it has decided to write, after every resolve and
    /// before a byte changes (ADR-0223 D5); a declined or refused admit is
    /// the probe's `Unsupported`, so nothing changed (ADR-0099 A1).
    fn json_patch_scalar_on(
        &mut self,
        key: &[u8],
        program: &inf_doc::PathProgram,
        op: &ApplyOp<'_>,
        now: Nanos,
        lane: AdmitLane,
    ) -> Result<Option<JsonScalarPatch>, OpError> {
        let Some((addr, len)) = self.resolve(key, now) else {
            return Ok(None);
        };
        let view = RecordView::new(self.store.arena.bytes(addr, len));
        if view.type_tag() != TypeTag::JsonDoc {
            return Err(OpError::WrongType);
        }
        // A document a reader holds is never patched in place: the general
        // path writes a fresh one and retires this one Held.
        let answer = self.answer_body(addr, payload_of(&self.store.arena, addr, len));
        let Answer::Unheld(unheld) = answer else {
            return Ok(Some(ScalarPatch::Unsupported(inf_doc::Unapplied::held())));
        };
        let hash = self.store.idx.is_active().then(|| self.hash_key(key));
        let measured = self.idx_measure_in_place(lane, (addr, len));
        let mut admitted = None;
        let idx = &mut self.store.idx;
        let admit = || {
            let answer = match hash {
                Some(hash) => idx.admit_in_place(lane, (hash, key), measured),
                None => Ok(InPlaceAdmit::Open(idx.unindexed())),
            };
            let open = matches!(answer, Ok(InPlaceAdmit::Open(_)));
            admitted = Some(answer);
            if open { ScalarLane::Open } else { ScalarLane::Declined }
        };
        let verdict = self.store.docs.patch_scalar(
            &mut self.store.arena,
            (addr, len),
            program,
            op,
            admit,
            &unheld,
        );
        // A probe that errs, declines or is refused wrote nothing (ADR-0099
        // A1): the write access it was lent leaves no edit.
        let verdict = verdict.map_err(op_from_apply).inspect_err(|_| unheld.restored())?;
        match admitted {
            Some(Ok(InPlaceAdmit::Open(admit))) => {
                debug_assert!(matches!(verdict, ScalarPatch::Number(_) | ScalarPatch::Toggled(_)));
                bump_version_in_place(self.store.arena.doc_shell_mut(addr, len, &unheld));
                // The in-place lane's publishing write (ADR-0223 D5, step 5).
                self.store.idx.publish(admit);
                self.store.stats.json_scalar_patches_in_place += 1;
                let log_key = self.log_key(key);
                let arena = &self.store.arena;
                self.lend
                    .edited(&unheld, log_key, || body_bytes(payload_of(arena, addr, len), len));
            }
            Some(Err(refusal)) => {
                unheld.restored();
                return Err(OpError::IndexMaintenance(refusal));
            }
            Some(Ok(InPlaceAdmit::Declined)) | None => unheld.restored(),
        }
        Ok(Some(verdict))
    }

    /// The in-place lane's measure of the unpatched document (ADR-0223 D15),
    /// before the probe borrows the record. A replay measures no admit.
    fn idx_measure_in_place(
        &mut self,
        lane: AdmitLane,
        (addr, len): (ArenaAddr, usize),
    ) -> InsertEnd {
        if lane == AdmitLane::Replay || !self.idx.bracket_open() {
            return InsertEnd::Fits;
        }
        let tape_bytes = self.json_canonical_len(RecordView::new(self.arena.bytes(addr, len)));
        let max_matches = self.cfg.doc_max_path_matches;
        let CellStore { arena, docs, idx, .. } = &mut *self.store;
        let Some(root) = doc_root_at(arena, docs, addr, len) else { return InsertEnd::Fits };
        idx.measure_in_place(root, tape_bytes as usize, max_matches)
    }

    /// Decide and account one durable path mutation after logical commit.
    /// The caller already admitted worst-case full-image bytes, so the
    /// returned choice can be staged without failure (ADR-0043 D5).
    pub fn json_log_delta_decision(
        &mut self,
        key: &[u8],
        delta_record_bytes: usize,
        operand_bytes: usize,
        now: Nanos,
    ) -> Option<JsonLogDecision> {
        let (addr, len) = self.json_log_record(key, now)?;
        let view = RecordView::new(self.store.arena.bytes(addr, len));
        if view.type_tag() != TypeTag::JsonDoc {
            return None;
        }
        let form = view.value()[0];
        let current_bytes = self.json_canonical_len(view) as usize;
        let cadence = cadence_of(view.value()).live(view.expire_at_ms().is_some());
        let prospective = DocCadence {
            deltas: cadence.deltas.saturating_add(1),
            bytes: cadence
                .bytes
                .saturating_add(u32::try_from(delta_record_bytes).unwrap_or(u32::MAX)),
        };
        let full = prospective.deltas >= DOC_FULL_AFTER_DELTAS
            || prospective.bytes as usize >= current_bytes
            || operand_bytes >= current_bytes;
        let version = view.version();
        let lineage = lineage_of(view.value());
        let expire_at_ms = view.expire_at_ms();
        let idoc = full.then(|| {
            self.frozen_bytes_of(view)
                .expect("store-owned valid documents always freeze within the format bound")
        });
        let next = if full { DocCadence::default() } else { prospective };
        write_prefix(self.store.arena.doc_prefix_mut(addr, len), form, next, lineage);
        match idoc {
            Some(idoc) => JsonLogDecision::Full { lineage, version, idoc, expire_at_ms },
            None => JsonLogDecision::Delta {
                lineage,
                base_version: version.wrapping_sub(1) & inf_log::DOC_VERSION_MASK,
                post_len: u32::try_from(current_bytes).expect("idoc length is u24"),
            },
        }
        .into()
    }

    /// Root-set/full-image staging. Resets volatile cadence state.
    pub fn json_log_full(&mut self, key: &[u8], now: Nanos) -> Option<JsonLogDecision> {
        let (addr, len) = self.json_log_record(key, now)?;
        self.json_log_full_resolved(addr, len)
    }

    pub(crate) fn json_log_full_resolved(
        &mut self,
        addr: ArenaAddr,
        len: usize,
    ) -> Option<JsonLogDecision> {
        let view = RecordView::new(self.store.arena.bytes(addr, len));
        if view.type_tag() != TypeTag::JsonDoc {
            return None;
        }
        let version = view.version();
        let lineage = lineage_of(view.value());
        let expire_at_ms = view.expire_at_ms();
        let idoc = self
            .frozen_bytes_of(view)
            .expect("store-owned valid documents always freeze within the format bound");
        let form = view.value()[0];
        write_prefix(
            self.store.arena.doc_prefix_mut(addr, len),
            form,
            DocCadence::default(),
            lineage,
        );
        Some(JsonLogDecision::Full { lineage, version, idoc, expire_at_ms })
    }

    /// Blind idempotent document post-image apply (DocFull/checkpoint).
    pub(crate) fn replay_json_full(
        &mut self,
        key: &[u8],
        lineage: DocLineage,
        version: u32,
        idoc: &[u8],
        life: ReplayLife,
        now: Nanos,
    ) -> Result<(), ReplayError> {
        let idoc = CanonicalDoc::validate(idoc).map_err(ReplayError::InvalidDocument)?;
        if key.len() > MAX_KEY_LEN || !doc_fits_record(&idoc) {
            return Err(ReplayError::Store(OpError::TooLarge));
        }
        let key = self.hashed(key);
        let existing = self.resolve_pair(key, now);
        self.json_write_value(
            key,
            existing,
            &idoc,
            DocWriteMeta {
                lineage,
                version,
                expire_at_ms: None,
                cadence: DocCadence::of_note(ReplayNote::of_image(life)),
            },
            AdmitLane::Replay,
        )
        .map_err(ReplayError::Store)?;
        self.store.docs.observe_lineage(lineage);
        Ok(())
    }

    /// Exactly-once delta apply under ADR-0043's modular u24 rule, and A1.3's
    /// readings of a log an earlier build carried across a restart.
    pub(crate) fn replay_json_delta(
        &mut self,
        key: &[u8],
        witness: DocDeltaWitness,
        program: &inf_doc::PathProgram,
        op: &ApplyOp<'_>,
        life: ReplayLife,
        now: Nanos,
    ) -> Result<DocReplayOutcome, ReplayError> {
        let Some((addr, len)) = self.resolve(key, now) else {
            return Ok(DocReplayOutcome::SkippedMissing);
        };
        let view = RecordView::new(self.store.arena.bytes(addr, len));
        if view.type_tag() != TypeTag::JsonDoc {
            return Ok(DocReplayOutcome::SkippedStale);
        }
        let lineage = lineage_of(view.value());
        // A document replay did not load carries no note: a unit test's.
        let note = cadence_of(view.value()).note().unwrap_or(ReplayNote::of_image(life));
        let stale = if note.image_may_hold(life) {
            DocReplayOutcome::SkippedStale
        } else {
            DocReplayOutcome::Dropped
        };
        if lineage != witness.lineage {
            return if lineage > witness.lineage {
                Ok(stale)
            } else {
                Err(ReplayError::CorruptDocument("document delta lineage is ahead"))
            };
        }
        let expire_at_ms = view.expire_at_ms();
        let (version, form) = (view.version(), view.value()[0]);
        let ahead = witness.base_version.wrapping_sub(version) & inf_log::DOC_VERSION_MASK;
        let reading = note.reading(life, expire_at_ms.is_some(), ahead);
        if ahead != 0 && reading != DeltaReading::Rebased {
            return if ahead > (1 << 23) {
                Ok(stale)
            } else {
                Err(ReplayError::CorruptDocument("document delta base version is ahead"))
            };
        }
        // Every write below carries the six bytes with the value.
        let noted = DocCadence::of_note(note.patched(life, reading));
        write_prefix(self.store.arena.doc_prefix_mut(addr, len), form, noted, lineage);
        match reading {
            DeltaReading::Own => self.replay_witnessed(key, (addr, len), witness, program, op, now),
            DeltaReading::Rebased => {
                let version = version.wrapping_add(1);
                self.write_deadline(key, (addr, len), expire_at_ms, version)
                    .map_err(ReplayError::Store)?;
                let found = self.resolve(key, now).expect("record resolved above");
                self.replay_witnessed(key, found, witness, program, op, now)?;
                Ok(DocReplayOutcome::Rebased)
            }
            DeltaReading::Merged => {
                // Canary: the witness judges the shape, and a loss it does
                // not see goes unsaid (ADR-0043 A1.3 b).
                if cfg!(inf_canary_replay_merge_by_witness)
                    && let Ok(own) =
                        self.replay_witnessed(key, (addr, len), witness, program, op, now)
                {
                    return Ok(own);
                }
                let fits = self.replay_merged(key, (addr, len), witness, program, op, now)?;
                Ok(DocReplayOutcome::Merged { fits, first: !note.merged() })
            }
        }
    }

    /// One delta on the bytes it was made on: its witness holds, or the log
    /// and the document disagree.
    fn replay_witnessed(
        &mut self,
        key: &[u8],
        (addr, len): (ArenaAddr, usize),
        witness: DocDeltaWitness,
        program: &inf_doc::PathProgram,
        op: &ApplyOp<'_>,
        now: Nanos,
    ) -> Result<DocReplayOutcome, ReplayError> {
        let view = RecordView::new(self.store.arena.bytes(addr, len));
        if witness.match_count == 1 && self.json_canonical_len(view) == witness.post_len {
            match self
                .json_patch_scalar_on(key, program, op, now, AdmitLane::Replay)
                .map_err(ReplayError::Store)?
                .expect("record resolved above")
            {
                ScalarPatch::Number(_) | ScalarPatch::Toggled(_) => {
                    return Ok(DocReplayOutcome::Applied);
                }
                ScalarPatch::Missing | ScalarPatch::Skipped => {
                    return Err(ReplayError::CorruptDocument(
                        "document delta produced no live mutation",
                    ));
                }
                ScalarPatch::Unsupported(_) => {}
            }
        }
        // The recorded idoc length bounds the output's body, clamped to the
        // record; replay never reads boot configuration (ADR-0169 D2,
        // ADR-0043 D6).
        let Some(body_bytes) = (witness.post_len as usize).checked_sub(inf_doc::HEADER_LEN) else {
            return Err(ReplayError::CorruptDocument("document delta length is below the header"));
        };
        let doc_limits = record_doc_limits(inf_doc::limits::DEPTH_MAX, body_bytes);
        let view = RecordView::new(self.store.arena.bytes(addr, len));
        let frozen = self.frozen_bytes_of(view).map_err(ReplayError::Store)?;
        let doc = TapeDoc::from_validated_bytes(&frozen);
        let limits = inf_doc::path::EvalLimits { max_matches: witness.match_count };
        let mut meter = replay_meter(self.store);
        let outcome = inf_doc::apply::apply(&doc, program, op, &limits, doc_limits, &mut meter)
            .map_err(ReplayError::InvalidMutation)?;
        let Some(document) = outcome.document else {
            return Err(ReplayError::CorruptDocument("document delta produced no canonical edit"));
        };
        if outcome.results.len() != witness.match_count as usize
            || document.as_bytes().len() != witness.post_len as usize
        {
            return Err(ReplayError::CorruptDocument(
                "document delta replay output disagrees with recorded bounds",
            ));
        }
        let replaced = self
            .json_replace_on(key, &document, now, AdmitLane::Replay)
            .map_err(ReplayError::Store)?;
        debug_assert!(replaced, "record resolved above");
        Ok(DocReplayOutcome::Applied)
    }

    /// One delta an earlier build made without its document's first patch,
    /// applied beside that patch (ADR-0043 A1.3 b). Its witness is of other
    /// bytes, so only its match count bounds it. False where it changes
    /// nothing here (A1.3 c): the version moves and the bytes stay.
    fn replay_merged(
        &mut self,
        key: &[u8],
        (addr, len): (ArenaAddr, usize),
        witness: DocDeltaWitness,
        program: &inf_doc::PathProgram,
        op: &ApplyOp<'_>,
        now: Nanos,
    ) -> Result<bool, ReplayError> {
        use inf_doc::apply::ApplyError;
        use inf_doc::path::EvalError;

        let view = RecordView::new(self.store.arena.bytes(addr, len));
        let frozen = self.frozen_bytes_of(view).map_err(ReplayError::Store)?;
        let doc = TapeDoc::from_validated_bytes(&frozen);
        let doc_limits = record_doc_limits(inf_doc::limits::DEPTH_MAX, usize::MAX);
        let limits = inf_doc::path::EvalLimits { max_matches: witness.match_count };
        let mut meter = replay_meter(self.store);
        let edited = match inf_doc::apply::apply(&doc, program, op, &limits, doc_limits, &mut meter)
        {
            Ok(outcome) => outcome.document,
            Err(
                ApplyError::Overflow
                | ApplyError::NotANumber
                | ApplyError::TooLarge
                | ApplyError::DepthExceeded
                | ApplyError::OutOfBounds
                | ApplyError::Eval(EvalError::TooManyMatches),
            ) => None,
            // No document makes a legal delta of these.
            Err(error @ (ApplyError::RootDelete | ApplyError::Eval(EvalError::TooManyEntries))) => {
                return Err(ReplayError::InvalidMutation(error));
            }
        };
        let fits = edited.is_some();
        let document = match edited {
            Some(document) => document,
            None => CanonicalDoc::validate(&frozen).map_err(ReplayError::InvalidDocument)?,
        };
        let replaced = self
            .json_replace_on(key, &document, now, AdmitLane::Replay)
            .map_err(ReplayError::Store)?;
        debug_assert!(replaced, "record resolved above");
        Ok(fits)
    }

    /// Replace a document's content — the path-mutation shape (S16's
    /// subtree-replace fallback): TTL preserved, version bumps exactly
    /// once, placement re-tiered. `Ok(false)` = key missing.
    pub fn json_replace(
        &mut self,
        key: &[u8],
        idoc: &CanonicalDoc<'_>,
        now: Nanos,
    ) -> Result<bool, OpError> {
        self.json_replace_on(key, idoc, now, AdmitLane::Live)
    }

    fn json_replace_on(
        &mut self,
        key: &[u8],
        idoc: &CanonicalDoc<'_>,
        now: Nanos,
        lane: AdmitLane,
    ) -> Result<bool, OpError> {
        let key = self.hashed(key);
        let Some((addr, len)) = self.resolve_pair(key, now) else {
            return Ok(false);
        };
        let view = RecordView::new(self.store.arena.bytes(addr, len));
        if view.type_tag() != TypeTag::JsonDoc {
            return Err(OpError::WrongType);
        }
        let version = view.version().wrapping_add(1);
        let lineage = lineage_of(view.value());
        let deadline = view.expire_at_ms();
        let cadence = cadence_of(view.value());
        self.json_write_value(
            key,
            Some((addr, len)),
            idoc,
            DocWriteMeta { lineage, version, expire_at_ms: deadline, cadence },
            lane,
        )?;
        Ok(true)
    }

    /// One-way tape → tree morph (ADR-0036 D8; S16 owns the policy of
    /// *when*). A physical re-representation: the version does NOT bump
    /// (§3.4 R3 — replay reproduces versions and morphs are never logged).
    /// `Ok(false)` = key missing; already-tree documents are `Ok(true)`.
    pub fn json_morph(&mut self, key: &[u8], now: Nanos) -> Result<bool, OpError> {
        let Some((addr, len)) = self.resolve(key, now) else {
            return Ok(false);
        };
        let view = RecordView::new(self.store.arena.bytes(addr, len));
        if view.type_tag() != TypeTag::JsonDoc {
            return Err(OpError::WrongType);
        }
        if view.value()[0] == FORM_TREE {
            return Ok(true);
        }
        let version = view.version();
        let lineage = lineage_of(view.value());
        let deadline = view.expire_at_ms();
        let cadence = cadence_of(view.value());
        // Copy the tape out: the blob lives in the arena the tree build
        // must borrow mutably; the tree form is never interned (ADR-0038
        // D3), so interned tapes go through their plain form.
        let plain = self.stored_plain_bytes(view);
        let tape = TapeDoc::from_validated_bytes(&plain);
        let adoc = self
            .store
            .docs
            .arena
            .build_fresh(|arena| ArenaDoc::from_tape(&tape, arena))
            .map_err(op_from_doc)?;
        let mem = adoc.report();
        let handle = encode_tree_handle(adoc.root_ref(), mem, plain.len() as u32, cadence, lineage);
        // A form change: the canonical bytes, and so every entry, are equal.
        let kind = WriteKind::JsonDoc(self.store.idx.unindexed());
        let write = RecordWrite { value: &handle, version, expire_at_ms: deadline, kind };
        match self.write_record_releasing(self.hashed(key), Some((addr, len)), write) {
            Ok(()) => {
                shift(&mut self.store.docs.domain.arena_bytes, 0, mem.node_bytes);
                shift(&mut self.store.docs.domain.slack_bytes, 0, mem.slack_bytes);
                self.store.docs.domain.docs_live += 1;
                Ok(true)
            }
            Err(e) => {
                self.store.docs.arena.build_fresh(|arena| adoc.free(arena));
                Err(e)
            }
        }
    }

    /// Edit a tree-form document in place. `edit` runs against the
    /// rehydrated [`ArenaDoc`] and the doc arena; on `Ok` the record's
    /// handle fields refresh and the version bumps **exactly once**. On
    /// `Err` the version and record stay untouched (physical accounting
    /// still reconciles). `Ok(None)` = key missing. Non-tree forms are
    /// `WrongType`: morph first. It refreshes exact frozen length through
    /// recycled scratch in O(doc).
    ///
    /// Test support only (ADR-0169 D4): it is the one writer of new tree
    /// content that reaches no sink — no receipt, no depth check, no record
    /// bound — so no shipping build may call it (the shipping-feature
    /// fence, ADR-0107 D1). A future in-place engine re-types it by ADR
    /// first, so that it ends in the receipt and the record check. Its
    /// accounting stays pinned meanwhile: `tests/doc_storm.rs` drives it
    /// inside the reconciliation storm and `tests/doc_records.rs` pins the
    /// `Err`/wrong-form/missing arms.
    #[cfg(feature = "test-support")]
    pub fn json_edit_tree<T>(
        &mut self,
        key: &[u8],
        now: Nanos,
        edit: impl FnOnce(&mut ArenaDoc, &mut Arena) -> Result<T, DocError>,
    ) -> Result<Option<T>, OpError> {
        let Some((addr, len)) = self.resolve(key, now) else {
            return Ok(None);
        };
        let view = RecordView::new(self.store.arena.bytes(addr, len));
        if view.type_tag() != TypeTag::JsonDoc || view.value()[0] != FORM_TREE {
            return Err(OpError::WrongType);
        }
        let value_off = view.value_offset();
        let cadence = cadence_of(view.value());
        let lineage = lineage_of(view.value());
        let (root, before, frozen_len_before) = decode_tree_handle(view.value());
        // In place only: a tree a reader holds is refused as a form this
        // edit does not take.
        let payload = DocPayload::Tree { root, mem: before };
        let Answer::Unheld(unheld) = self.answer_body(addr, payload) else {
            return Err(OpError::WrongType);
        };
        let log_key = self.log_key(key);
        let (mut adoc, tree_arena) = self.store.docs.arena.lend_tree(&unheld, before);
        let outcome = edit(&mut adoc, tree_arena);
        let after = adoc.report();
        // The tree is rewritten in both outcomes: a failure may have grown it.
        self.lend.edited(&unheld, log_key, || (after.node_bytes + after.slack_bytes) as u64);
        // Physical accounting reconciles in both outcomes — the tree may
        // have grown before a failure; logical atomicity is S16's plan
        // phase (§3.4 R4), the store's guarantee is version/log untouched.
        shift(&mut self.store.docs.domain.arena_bytes, before.node_bytes, after.node_bytes);
        shift(&mut self.store.docs.domain.slack_bytes, before.slack_bytes, after.slack_bytes);
        let frozen_len = if outcome.is_ok() {
            adoc.freeze_recycled(&self.store.docs.arena, &mut self.store.docs.freeze)
                .map_err(op_from_doc)?
                .len() as u32
        } else {
            frozen_len_before
        };
        let handle = encode_tree_handle(adoc.root_ref(), after, frozen_len, cadence, lineage);
        let record = self.store.arena.doc_shell_mut(addr, len, &unheld);
        record[value_off..value_off + 35].copy_from_slice(&handle);
        match outcome {
            Ok(value) => {
                bump_version_in_place(record);
                Ok(Some(value))
            }
            Err(e) => Err(op_from_doc(e)),
        }
    }

    /// Canonical plain tape bytes for any form — the ADR-0032 D6 contract
    /// (S17's checkpoint walker, M4 demotion, COPY). `Ok(None)` = missing.
    pub fn json_freeze(&mut self, key: &[u8], now: Nanos) -> Result<Option<Vec<u8>>, OpError> {
        let Some((addr, len)) = self.resolve(key, now) else {
            return Ok(None);
        };
        let view = RecordView::new(self.store.arena.bytes(addr, len));
        if view.type_tag() != TypeTag::JsonDoc {
            return Err(OpError::WrongType);
        }
        self.frozen_bytes_of(view).map(Some)
    }

    /// Store `idoc` at `key`, tiering placement per ADR-0037 D2 and
    /// interning per ADR-0038 when enabled. Every piece of new document
    /// content passes here, so its first step refuses a document no
    /// `DocFull` can carry, before it allocates (ADR-0169 D5). Releases
    /// any replaced payload only after the write succeeds; frees this
    /// attempt's allocations on failure (leak-free abort). Its admit,
    /// `prospect`, comes before anything is allocated (ADR-0223 D5): a
    /// refusal leaves everything as it was, and a write refused after it
    /// leaves the key staged, which the commit-half drops.
    pub(crate) fn json_write_value(
        &mut self,
        key: HashedKey<'_>,
        existing: Option<(ArenaAddr, usize)>,
        idoc: &CanonicalDoc<'_>,
        meta: DocWriteMeta,
        lane: AdmitLane,
    ) -> Result<(), OpError> {
        if !doc_fits_record(idoc) {
            return Err(OpError::TooLarge);
        }
        let idoc = idoc.as_bytes();
        // The zero-index store's admit is a constant: no `Result` on its path.
        let admit = if self.idx.is_active() {
            self.idx_prospect(lane, key, idoc).map_err(OpError::IndexMaintenance)?
        } else {
            self.idx.unindexed()
        };
        self.json_publish_value(key, existing, idoc, meta, admit)
    }

    /// `json_write_value`'s placement and write, under its admit.
    fn json_publish_value(
        &mut self,
        key: HashedKey<'_>,
        existing: Option<(ArenaAddr, usize)>,
        idoc: &[u8],
        meta: DocWriteMeta,
        admit: IdxAdmit,
    ) -> Result<(), OpError> {
        let DocWriteMeta { lineage, version, expire_at_ms, cadence } = meta;
        if idoc.len() >= self.store.cfg.doc_morph_bytes_min {
            // Node tree, built from the plain form (trees never intern).
            let tape = TapeDoc::from_validated_bytes(idoc);
            let adoc = self
                .store
                .docs
                .arena
                .build_fresh(|arena| ArenaDoc::from_tape(&tape, arena))
                .map_err(op_from_doc)?;
            let mem = adoc.report();
            let handle =
                encode_tree_handle(adoc.root_ref(), mem, idoc.len() as u32, cadence, lineage);
            let kind = WriteKind::JsonDoc(admit);
            let write = RecordWrite { value: &handle, version, expire_at_ms, kind };
            match self.write_record_releasing(key, existing, write) {
                Ok(()) => {
                    shift(&mut self.store.docs.domain.arena_bytes, 0, mem.node_bytes);
                    shift(&mut self.store.docs.domain.slack_bytes, 0, mem.slack_bytes);
                    self.store.docs.domain.docs_live += 1;
                    Ok(())
                }
                Err(e) => {
                    self.store.docs.arena.build_fresh(|arena| adoc.free(arena));
                    Err(e)
                }
            }
        } else {
            #[cfg(feature = "doc-intern-keys")]
            let interned: Option<Vec<u8>> =
                if self.store.cfg.doc_intern_keys { inf_doc::intern::intern(idoc) } else { None };
            #[cfg(feature = "doc-intern-keys")]
            let stored: &[u8] = interned.as_deref().unwrap_or(idoc);
            #[cfg(not(feature = "doc-intern-keys"))]
            let stored: &[u8] = idoc;
            let dict_len = dict_len_of(stored);
            if stored.len() <= self.store.cfg.doc_inline_bytes_max {
                let mut scratch = core::mem::take(&mut self.store.docs.scratch);
                scratch.clear();
                scratch.resize(VALUE_PREFIX_LEN, 0);
                write_prefix(&mut scratch, FORM_INLINE, cadence, lineage);
                scratch.extend_from_slice(stored);
                let kind = WriteKind::JsonDoc(admit);
                let write = RecordWrite { value: &scratch, version, expire_at_ms, kind };
                let outcome = self.write_record_releasing(key, existing, write);
                self.store.docs.scratch = scratch;
                outcome?;
                shift(&mut self.store.docs.domain.inline_bytes, 0, stored.len());
                shift(&mut self.store.docs.domain.intern_bytes, 0, dict_len as usize);
                self.store.docs.domain.inline_docs += 1;
                self.store.docs.domain.docs_live += 1;
                Ok(())
            } else {
                // A same-size-class overwrite of an existing tape blob
                // rewrites the blob bytes in place instead of paying
                // alloc + copy + release + double accounting per op —
                // the SET path already reuses record slots this way, and
                // the asymmetry was the measured jset-only churn
                // (A/B: .artifacts/m3/jset-server-20260717/). Ordering:
                // the record write commits before blob bytes change, so
                // a refused write leaves the old document fully intact
                // (ADR-0037 D3); the class-local resize is reversible.
                // A blob a reader holds is never rewritten in place.
                if let Some((record_addr, record_len)) = existing
                    && let payload @ DocPayload::Blob { addr: blob_addr, len: blob_len } =
                        payload_of(&self.store.arena, record_addr, record_len)
                    && let Answer::Unheld(unheld) = self.answer_body(record_addr, payload)
                {
                    let old_blob_len = blob_len as usize;
                    let old_dict_len =
                        dict_len_of(self.store.docs.arena.bytes(blob_addr, old_blob_len));
                    if self.store.docs.arena.resize(&unheld, old_blob_len, stored.len()) {
                        let handle =
                            encode_tape_handle(blob_addr, stored.len() as u32, cadence, lineage);
                        let kind = WriteKind::JsonDoc(admit);
                        let write = RecordWrite { value: &handle, version, expire_at_ms, kind };
                        return match self.write_record_carrying(key, existing, write) {
                            Ok(()) => {
                                self.store
                                    .docs
                                    .arena
                                    .bytes_mut(&unheld, stored.len())
                                    .copy_from_slice(stored);
                                shift(
                                    &mut self.store.docs.domain.tape_bytes,
                                    old_blob_len,
                                    stored.len(),
                                );
                                shift(
                                    &mut self.store.docs.domain.intern_bytes,
                                    old_dict_len as usize,
                                    dict_len as usize,
                                );
                                // One live document before and after: docs_live unchanged.
                                // The edit is logged once its record committed.
                                let log_key = self.log_key(key.key());
                                self.lend.edited(&unheld, log_key, || stored.len() as u64);
                                Ok(())
                            }
                            Err(e) => {
                                let restored = self.store.docs.arena.resize(
                                    &unheld,
                                    stored.len(),
                                    old_blob_len,
                                );
                                debug_assert!(restored, "same-class blob resize is reversible");
                                unheld.restored();
                                Err(e)
                            }
                        };
                    }
                }
                let blob = self
                    .store
                    .docs
                    .arena
                    .build_fresh(|arena| {
                        let blob = arena.alloc(stored.len())?;
                        arena.bytes_mut(blob, stored.len()).copy_from_slice(stored);
                        Some(blob)
                    })
                    .ok_or(OpError::OutOfMemory)?;
                let handle = encode_tape_handle(blob, stored.len() as u32, cadence, lineage);
                let kind = WriteKind::JsonDoc(admit);
                let write = RecordWrite { value: &handle, version, expire_at_ms, kind };
                match self.write_record_releasing(key, existing, write) {
                    Ok(()) => {
                        shift(&mut self.store.docs.domain.tape_bytes, 0, stored.len());
                        shift(&mut self.store.docs.domain.intern_bytes, 0, dict_len as usize);
                        self.store.docs.domain.docs_live += 1;
                        Ok(())
                    }
                    Err(e) => {
                        self.store.docs.arena.build_fresh(|arena| arena.free(blob, stored.len()));
                        Err(e)
                    }
                }
            }
        }
    }
}

/// One store's `JSON.*` reply budget (ADR-0173 D1), `doc-max-reply-bytes`:
/// one account for every RESP byte one command's reply contributes, framing
/// included, counted from the command's own mark. It hands out no number:
/// its two operations are the predicate and the one write-ahead stop, so a
/// handler or a cross-cell gather cannot compare a length with the budget
/// by hand or keep a second account. Crossing: `ReplyTooLarge`, which the
/// reply answers as `ERR reply too large` with nothing of the reply served.
#[cfg(feature = "doc")]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct ReplyLimit {
    budget_bytes: usize,
}

#[cfg(feature = "doc")]
impl ReplyLimit {
    /// The budget `cfg` configures: the one place a `ReplyLimit` is built.
    #[inline]
    pub(crate) fn configured(cfg: &StoreConfig) -> ReplyLimit {
        ReplyLimit { budget_bytes: cfg.doc_max_reply_bytes }
    }

    /// Whether a reply of `reply_bytes`, counted from the command's own mark,
    /// fits the budget: the one predicate of the account. Its callers pass
    /// a predicted length (a frame about to be written) or a measured one
    /// (a patched bulk's post-check, a gather's sum).
    #[inline]
    pub fn admits(self, reply_bytes: usize) -> Result<(), ReplyTooLarge> {
        if reply_bytes <= self.budget_bytes { Ok(()) } else { Err(ReplyTooLarge) }
    }

    /// Where a bounded serializer that writes `write_ahead_bytes` ahead of
    /// its check stops: the budget plus that slack, in bytes from the
    /// command's mark. What it lets through is checked by [`Self::admits`]
    /// and rolled back; the one caller is the patched document bulk.
    #[inline]
    pub fn serializer_stop(self, write_ahead_bytes: usize) -> usize {
        self.budget_bytes.saturating_add(write_ahead_bytes)
    }
}

/// The record clamp, spelled once (ADR-0169 D2): a body axis never past
/// what one `DocFull` carries, both axes within the format.
#[cfg(feature = "doc")]
fn record_doc_limits(depth_max: usize, body_bytes_max: usize) -> DocLimits {
    DocLimits::new(depth_max, body_bytes_max.min(DOC_BODY_BYTES_MAX))
}

/// Whether one `DocFull` can carry `idoc` (ADR-0169 D5): the sink's first
/// check and the `json_set` / `replay_json_full` entry checks.
#[cfg(feature = "doc")]
fn doc_fits_record(idoc: &CanonicalDoc<'_>) -> bool {
    idoc.as_bytes().len() <= DOC_IDOC_BYTES_MAX
}

/// Map format-layer errors onto the store's vocabulary: arena pressure is
/// backpressure, size is the record bound; anything else out of a
/// validated document is an internal invariant.
#[cfg(feature = "doc")]
pub(crate) fn op_from_doc(e: DocError) -> OpError {
    match e {
        DocError::ArenaExhausted => OpError::OutOfMemory,
        DocError::TooLarge { .. } => OpError::TooLarge,
        other @ (DocError::Truncated
        | DocError::BadMagic
        | DocError::UnsupportedVersion(_)
        | DocError::UnsupportedFlags(_)
        | DocError::DepthExceeded
        | DocError::BadTag(_)
        | DocError::BadLength
        | DocError::NonCanonical(_)
        | DocError::BadUtf8
        | DocError::BadKey
        | DocError::NonFiniteNumber) => {
            debug_assert!(false, "unexpected DocError from validated document: {other}");
            OpError::TooLarge
        }
    }
}

#[cfg(feature = "doc")]
fn op_from_apply(e: ApplyError) -> OpError {
    match e {
        ApplyError::Overflow => OpError::Overflow,
        ApplyError::NotANumber => OpError::NanOrInf,
        ApplyError::TooLarge => OpError::TooLarge,
        ApplyError::DepthExceeded
        | ApplyError::OutOfBounds
        | ApplyError::RootDelete
        | ApplyError::Eval(_) => {
            debug_assert!(false, "scalar fast path returned an unsupported error: {e}");
            OpError::TooLarge
        }
    }
}

#[cfg(all(test, feature = "doc"))]
mod tests {
    use super::*;
    use crate::CountedAs;

    /// A stream's emitter is lent the stored bytes of the version it holds,
    /// inline or in the document arena, and only by the store whose
    /// instance the version names.
    #[test]
    fn a_documents_stored_bytes_are_lent_by_its_version() {
        let now = Nanos::from_millis(1);
        let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
        let mut ks = crate::Keyspace::new(StoreConfig::default(), &census);
        let mut parser = inf_doc::JsonParser::new();
        let small = parser.parse(br#"{"a":1}"#).expect("doc");
        let pad = format!(r#"{{"pad":"{}"}}"#, "x".repeat(20_000));
        let large = parser.parse(pad.as_bytes()).expect("doc");
        let mut store = ks.lend(crate::Lent::Db(0)).expect("db 0");
        for (key, idoc) in [(b"inline".as_slice(), &small), (b"tape", &large)] {
            let receipt = CanonicalDoc::validate(idoc).expect("canonical");
            store.json_set(key, &receipt, JsonSetOptions::default(), now).expect("set");
        }
        let resolved = store.resolve(b"tape", now).expect("stored");
        let tape = payload_of(&store.store.arena, resolved.0, resolved.1);
        assert!(matches!(tape, DocPayload::Blob { .. }), "past the inline bound: a tape");
        for (key, idoc) in [(b"inline".as_slice(), &small), (b"tape", &large)] {
            let body = store.open_body(key, now, CountedAs::KeyRead).expect("stored").body();
            let lent = store.doc_bytes(body).expect("a document of this store");
            assert_eq!(lent, idoc.as_slice(), "the stored bytes, whole");
            assert!(inf_doc::LentEmit::new(lent).is_ok(), "the emitter begins at their root");
        }
        let body = store.open_body(b"inline", now, CountedAs::KeyRead).expect("stored").body();
        let other = ks.lend(crate::Lent::Db(1)).expect("db 1");
        assert!(other.doc_bytes(body).is_none(), "another store lends none");
    }

    const NOW: Nanos = Nanos::from_millis(1);

    /// ADR-0169 D5: the one sink every writer reaches refuses an idoc no
    /// `DocFull` can carry — 16,777,201 bytes, one over the record value cap
    /// less the document value prefix — and the store is unchanged.
    #[test]
    fn json_write_value_refuses_an_idoc_no_doc_full_holds() {
        let over = crate::record::MAX_VAL_LEN - VALUE_PREFIX_LEN + 1;
        // `{"s":…}`: header 8, object header 4, key 2, str24 header 4.
        let text = "x".repeat(over - 18);
        let value =
            inf_doc::model::Value::Obj(vec![("s".into(), inf_doc::model::Value::Str(text))]);
        let idoc = inf_doc::model::encode(&value).expect("under the format ceiling");
        assert_eq!(idoc.len(), over);
        let mut keyspace_store = crate::Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let mut store = keyspace_store.db_mut(0);
        let meta = DocWriteMeta {
            lineage: DocLineage::FIRST,
            version: 1,
            expire_at_ms: None,
            cadence: DocCadence::default(),
        };
        let idoc = CanonicalDoc::validate(&idoc).expect("within the format ceiling");
        let key = store.hashed(b"doc");
        let written = store.json_write_value(key, None, &idoc, meta, AdmitLane::Live);
        assert_eq!(written, Err(OpError::TooLarge));
        assert!(store.json_freeze(b"doc", NOW).unwrap().is_none(), "nothing stored");
        assert_eq!(store.doc_domain().docs_live, 0, "no document accounted");
        assert_eq!(store.doc_live_bytes(), 0, "no doc-arena bytes held");
    }
}
