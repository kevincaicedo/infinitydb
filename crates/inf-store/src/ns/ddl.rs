//! The catalog writer's answer to a DDL request (ADR-0189 D2): the
//! verdict, the slot it is answered through, the catalog word, and the
//! receipt an accepted answer carries. A namespace request and an index
//! declaration delta (ADR-0216 D2) are answered by one protocol; each has
//! its own refusals, so neither's token can read the other's.
//!
//! The catalog writer is `META`'s single writer and the catalog epoch's
//! single owner. It numbers each request as it dequeues it, so epochs
//! follow queue order and no sender takes one. A DDL request carries the
//! writer half of an [`AnswerSlot`]; its sender keeps the reader half in
//! a [`Requested`] token. Once an accepted request's `META` write has
//! returned, or at once for a refused one, the writer stores the slot and
//! then the word, each with Release ([`CatalogEpochs::answer`]). The word
//! is the highest answered epoch: every request numbered at or below it
//! is answered, each accepted one durable, and it never decreases. A token
//! reads its own slot and nothing else, so no other request's swap can
//! answer it.
//!
//! What the types prove and what rests on review: a receipt is minted only
//! by an accepted answer read through its own token (`Requested::answer`)
//! or by a leg's epoch read against a word that covers it
//! (`DropPersisted::from_leg`); its fields are private and no other code
//! builds one. That the word read is the node's own — one writer a node,
//! its `CatalogEpochs` made by the control plane at boot, and every token
//! and leg read against `ControlHandle::catalog_word` — and that an
//! `Accepted` answer follows its `META` write (one function, the writer's
//! `answer`, and its planted canary) rest on review: this crate cannot name
//! the control plane, so no type here can tie a word to it.

use core::marker::PhantomData;
use core::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::Arc;

use inf_foundation::grants::DirectoryPublished;
use inf_log::NsId;

use crate::catalog::{IndexPair, IndexRebuild};
use crate::ns::NsSpec;

/// What the writer decided on one request (ADR-0189 D3), refused with one
/// of the request's own refusals `F`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Verdict<F> {
    /// The request's change is in a `META` the writer wrote and synced.
    Accepted,
    /// Refused before any effect: nothing was written and nothing moved
    /// but the epoch and the word.
    Refused(F),
}

/// The verdict on a namespace request (ADR-0189 D3).
pub type DdlVerdict = Verdict<DdlRefusal>;

/// The verdict on an index declaration delta (ADR-0216 D2, D4).
pub type IndexVerdict = Verdict<IndexRefusal>;

/// Why the writer refused a namespace request. The refusals are their own
/// enum so that a refused answer cannot carry an acceptance.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum DdlRefusal {
    /// A `CREATE` whose name the export already holds.
    NameExists,
    /// Another DDL is pending: unreachable while the DDL ticket admits one
    /// program at a time, so the program answers it as an internal error.
    PendingConflict,
    /// A `CREATE` whose id is not the namespace-id counter's next, or a
    /// counter with no id left: unreachable while each `CREATE` reserves
    /// its id under the DDL ticket and nothing else moves the counter, so
    /// the program answers it as an internal error. Its id is never
    /// committed (ADR-0148 D4).
    IdNotNext,
    /// A durable `CREATE`, or a `DROP` that leaves a tombstone, found no
    /// tombstone slot free at the writer's fold (ADR-0189 D6), and why.
    TombstoneCapacity(TombstoneHeld),
    /// A tiered `CREATE` found every tiered namespace lifetime of the node
    /// held, after the writer's reclaim of every grant each cell's receipt
    /// releases (ADR-0148 D1, D2), and why.
    TieredCapacity(TieredHeld),
}

/// Why the writer refused an index declaration delta (ADR-0216 D2, D4):
/// the first that holds of the rows its verb has.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum IndexRefusal {
    /// The id or the generation named is not its counter's next, or the
    /// counter is spent: unreachable while a program reserves both under
    /// the DDL ticket, so the program answers it as an internal error.
    NotNext,
    /// A `Create` on a namespace that is not live.
    NamespaceGone,
    /// A `Create` on a tiered namespace, whose payload the decoder refuses.
    NamespaceTiered,
    /// A `Create` whose name a live index of its namespace holds.
    NameExists,
    /// A `Create` over `INDEXES_PER_NODE_MAX` records.
    TooMany,
    /// A `Retire` or a `Rebuild` whose exact `(id, generation)` no record
    /// holds.
    UnknownPair,
}

/// Why every tiered namespace lifetime of the node is held (ADR-0148 D1,
/// ADR-0172 D3), from the writer's grant book at the request.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum TieredHeld {
    /// A held grant is Retiring: a dropped namespace's owners have not all
    /// ended on every cell, and the grant returns once they have, with no
    /// operator (`-TRYAGAIN tiered namespace capacity in use`).
    Busy,
    /// Every grant names a live namespace: one returns only when a client
    /// drops one (`-ERR tiered namespace limit reached`).
    Limit,
}

/// Why the tombstone book holds every slot a durable DDL needs (ADR-0189
/// D6), from the writer's fold at the request: the first that holds.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum TombstoneHeld {
    /// Retiring the paceable tombstones makes room: every cell applied
    /// their drops, and once every cell publishes a checkpoint issued now,
    /// they are ready. The program paces once and asks again.
    Paceable,
    /// A held slot returns without an operator, but no pacing checkpoint
    /// frees one: the client retries (`-TRYAGAIN catalog capacity in use`).
    Busy,
    /// Every held slot returns only after an operator acts or a restart
    /// re-stamps it: `-ERR catalog limit reached`.
    Limit,
}

/// A slot's verdict code: 0 is reserved for "unanswered".
const VERDICT_ACCEPTED: u8 = 1;
const VERDICT_NAME_EXISTS: u8 = 2;
const VERDICT_PENDING_CONFLICT: u8 = 3;
const VERDICT_ID_NOT_NEXT: u8 = 4;
const VERDICT_TOMBSTONE_PACEABLE: u8 = 5;
const VERDICT_TOMBSTONE_BUSY: u8 = 6;
const VERDICT_TOMBSTONE_LIMIT: u8 = 7;
const VERDICT_TIERED_BUSY: u8 = 8;
const VERDICT_TIERED_LIMIT: u8 = 9;

const VERDICT_INDEX_NOT_NEXT: u8 = 2;
const VERDICT_INDEX_NAMESPACE_GONE: u8 = 3;
const VERDICT_INDEX_NAME_EXISTS: u8 = 4;
const VERDICT_INDEX_TOO_MANY: u8 = 5;
const VERDICT_INDEX_UNKNOWN_PAIR: u8 = 6;
const VERDICT_INDEX_NAMESPACE_TIERED: u8 = 7;

impl<F: RefusalFamily> Verdict<F> {
    fn code(self) -> u8 {
        match self {
            Verdict::Accepted => VERDICT_ACCEPTED,
            Verdict::Refused(refusal) => refusal.code(),
        }
    }

    /// The verdict a slot's code names; every code the writer stores.
    fn from_code(code: u8) -> Verdict<F> {
        if code == VERDICT_ACCEPTED {
            return Verdict::Accepted;
        }
        match F::from_code(code) {
            Some(refusal) => Verdict::Refused(refusal),
            None => unreachable!("an answered slot holds verdict code {code}"),
        }
    }
}

impl sealed::RefusalCode for DdlRefusal {
    fn code(self) -> u8 {
        match self {
            DdlRefusal::NameExists => VERDICT_NAME_EXISTS,
            DdlRefusal::PendingConflict => VERDICT_PENDING_CONFLICT,
            DdlRefusal::IdNotNext => VERDICT_ID_NOT_NEXT,
            DdlRefusal::TombstoneCapacity(held) => match held {
                TombstoneHeld::Paceable => VERDICT_TOMBSTONE_PACEABLE,
                TombstoneHeld::Busy => VERDICT_TOMBSTONE_BUSY,
                TombstoneHeld::Limit => VERDICT_TOMBSTONE_LIMIT,
            },
            DdlRefusal::TieredCapacity(held) => match held {
                TieredHeld::Busy => VERDICT_TIERED_BUSY,
                TieredHeld::Limit => VERDICT_TIERED_LIMIT,
            },
        }
    }

    fn from_code(code: u8) -> Option<DdlRefusal> {
        Some(match code {
            VERDICT_NAME_EXISTS => DdlRefusal::NameExists,
            VERDICT_PENDING_CONFLICT => DdlRefusal::PendingConflict,
            VERDICT_ID_NOT_NEXT => DdlRefusal::IdNotNext,
            VERDICT_TOMBSTONE_PACEABLE => DdlRefusal::TombstoneCapacity(TombstoneHeld::Paceable),
            VERDICT_TOMBSTONE_BUSY => DdlRefusal::TombstoneCapacity(TombstoneHeld::Busy),
            VERDICT_TOMBSTONE_LIMIT => DdlRefusal::TombstoneCapacity(TombstoneHeld::Limit),
            VERDICT_TIERED_BUSY => DdlRefusal::TieredCapacity(TieredHeld::Busy),
            VERDICT_TIERED_LIMIT => DdlRefusal::TieredCapacity(TieredHeld::Limit),
            _ => return None,
        })
    }
}

impl RefusalFamily for DdlRefusal {}

impl sealed::RefusalCode for IndexRefusal {
    fn code(self) -> u8 {
        match self {
            IndexRefusal::NotNext => VERDICT_INDEX_NOT_NEXT,
            IndexRefusal::NamespaceGone => VERDICT_INDEX_NAMESPACE_GONE,
            IndexRefusal::NameExists => VERDICT_INDEX_NAME_EXISTS,
            IndexRefusal::TooMany => VERDICT_INDEX_TOO_MANY,
            IndexRefusal::UnknownPair => VERDICT_INDEX_UNKNOWN_PAIR,
            IndexRefusal::NamespaceTiered => VERDICT_INDEX_NAMESPACE_TIERED,
        }
    }

    fn from_code(code: u8) -> Option<IndexRefusal> {
        Some(match code {
            VERDICT_INDEX_NOT_NEXT => IndexRefusal::NotNext,
            VERDICT_INDEX_NAMESPACE_GONE => IndexRefusal::NamespaceGone,
            VERDICT_INDEX_NAME_EXISTS => IndexRefusal::NameExists,
            VERDICT_INDEX_TOO_MANY => IndexRefusal::TooMany,
            VERDICT_INDEX_UNKNOWN_PAIR => IndexRefusal::UnknownPair,
            VERDICT_INDEX_NAMESPACE_TIERED => IndexRefusal::NamespaceTiered,
            _ => return None,
        })
    }
}

impl RefusalFamily for IndexRefusal {}

/// One request's answer: the epoch the writer numbered it (0 until it is
/// answered) and the verdict, stored before the epoch.
#[derive(Debug, Default)]
struct Slot {
    epoch: AtomicU64,
    verdict: AtomicU8,
}

/// The writer half of one request's answer slot, consumed by its answer:
/// a verdict of the request's own family `F` and no other.
#[derive(Debug)]
pub struct AnswerSlot<F = DdlRefusal>(Arc<Slot>, PhantomData<fn(F)>);

/// The catalog word: the highest epoch the writer has answered.
#[derive(Debug, Default)]
pub struct CatalogWord(AtomicU64);

impl CatalogWord {
    /// Every request numbered at or below `epoch` is answered, and each
    /// accepted one is durable.
    #[must_use]
    pub fn covers(&self, epoch: u64) -> bool {
        self.0.load(Ordering::Acquire) >= epoch
    }

    /// The highest answered epoch (0 before the first answer).
    #[must_use]
    pub fn load(&self) -> u64 {
        self.0.load(Ordering::Acquire)
    }
}

/// The epoch the writer took for the request it dequeued: answered once,
/// by [`CatalogEpochs::answer`].
#[derive(Debug)]
#[must_use = "every numbered request is answered"]
pub struct TakenEpoch(u64);

impl TakenEpoch {
    /// The epoch's value.
    #[must_use]
    pub fn get(&self) -> u64 {
        self.0
    }
}

/// The writer's half of the catalog epoch and the word: the one owner that
/// numbers requests and stores the word (one per boot, the writer's).
#[derive(Debug)]
pub struct CatalogEpochs {
    word: Arc<CatalogWord>,
    /// The last epoch taken (0 before the first request).
    last: u64,
}

impl CatalogEpochs {
    /// One boot's epochs, from 1, and the word their readers share.
    #[must_use]
    pub fn new() -> (CatalogEpochs, Arc<CatalogWord>) {
        let word = Arc::new(CatalogWord::default());
        (CatalogEpochs { word: Arc::clone(&word), last: 0 }, word)
    }

    /// Numbers the request just dequeued. 2⁶⁴ − 1 requests in one boot is
    /// ≈ 5.8 × 10⁵ years at 10⁶ a second: past it the writer stops the node.
    pub fn take(&mut self) -> TakenEpoch {
        let next = self.last.checked_add(1).expect("catalog epochs exhausted in one boot");
        self.last = next;
        TakenEpoch(next)
    }

    /// The planted canary: the epoch its sender took at send.
    #[cfg(inf_canary_ns_epoch_at_send)]
    pub fn take_numbered(&mut self, epoch: u64) -> TakenEpoch {
        self.last = epoch;
        TakenEpoch(epoch)
    }

    /// Answers the request `taken` numbered: its slot first, when it has
    /// one, then the word, each with Release, so a reader woken by the
    /// word's edge reads its slot. An `Accepted` answer is given only after
    /// the request's `META` write returned. `published` is the tiered grant
    /// directory's publish of this answer's stores (ADR-0148 D2): made
    /// before the word, so a cell that reads an epoch reads the directory
    /// that goes with it.
    pub fn answer<F: RefusalFamily>(
        &mut self,
        taken: TakenEpoch,
        slot: Option<AnswerSlot<F>>,
        verdict: Verdict<F>,
        _published: DirectoryPublished,
    ) {
        debug_assert_eq!(taken.0, self.last, "requests are answered in the order they are taken");
        if let Some(AnswerSlot(slot, _)) = slot {
            slot.verdict.store(verdict.code(), Ordering::Relaxed);
            slot.epoch.store(taken.0, Ordering::Release);
        }
        self.word.0.store(taken.0, Ordering::Release);
    }
}

mod sealed {
    use core::fmt::Debug;

    /// Built only by an answer: no code outside this module mints one.
    pub trait Accepted {
        /// What the request named, kept by its token.
        type Named: Debug;
        fn accepted(named: Self::Named, epoch: u64) -> Self;
    }

    /// A refusal's slot code, apart from `0` and the accepted one.
    pub trait RefusalCode: Copy + Debug {
        fn code(self) -> u8;
        fn from_code(code: u8) -> Option<Self>;
    }
}

/// The refusals of one kind of request: [`DdlRefusal`], [`IndexRefusal`].
pub trait RefusalFamily: sealed::RefusalCode {}

/// A receipt (ADR-0189 D4): the writer accepted the request after its
/// `META` write returned, and the word covered its epoch when the receipt
/// was read.
pub trait Receipt: sealed::Accepted {
    /// Why the writer refuses this receipt's request.
    type Refusal: RefusalFamily;
}

macro_rules! receipt {
    (
        $(#[$doc:meta])* $name:ident, $refusal:ty,
        $(#[$named_doc:meta])* $named:ident: $type:ty
    ) => {
        $(#[$doc])*
        #[derive(Debug)]
        pub struct $name {
            $named: $type,
            epoch: u64,
        }

        impl $name {
            $(#[$named_doc])*
            #[must_use]
            pub fn $named(&self) -> $type {
                self.$named
            }

            /// The epoch the request was answered at: the one a leg of
            /// this DDL carries, and the one a teardown hold waits for.
            #[must_use]
            pub fn fan_epoch(&self) -> u64 {
                self.epoch
            }
        }

        impl sealed::Accepted for $name {
            type Named = $type;
            fn accepted($named: $type, epoch: u64) -> $name {
                $name { $named, epoch }
            }
        }

        impl Receipt for $name {
            type Refusal = $refusal;
        }
    };
}

receipt!(
    /// An accepted `CREATE`: `META` names the namespace.
    CreatePersisted, DdlRefusal,
    /// The namespace the request named.
    id: NsId
);
receipt!(
    /// An accepted `DROP`: `META` lacks the namespace, and a durable one's
    /// tombstone is in its place.
    DropPersisted, DdlRefusal,
    /// The namespace the request named.
    id: NsId
);
receipt!(
    /// An accepted `SET`: `META` holds the namespace's new configuration.
    SetPersisted, DdlRefusal,
    /// The namespace the request named.
    id: NsId
);
receipt!(
    /// An accepted `Create` delta: `META` holds the declaration, `Declared`
    /// (ADR-0216 D2).
    IndexDeclared, IndexRefusal,
    /// The declared index.
    pair: IndexPair
);
receipt!(
    /// An accepted `Retire` delta: `META` lacks the record (ADR-0216 D2).
    IndexRetired, IndexRefusal,
    /// The retired index, at the generation it held.
    pair: IndexPair
);
receipt!(
    /// An accepted `Rebuild` delta: `META` holds the record at its new
    /// generation, `Backfilling` (ADR-0216 D2).
    IndexRebuilt, IndexRefusal,
    /// The rebuilt index, with both generations.
    rebuild: IndexRebuild
);

/// A leg whose epoch the catalog word does not cover: the writer has not
/// answered it, so no cell may apply it (ADR-0189 D4). Unreachable while
/// the origin fans only after its own receipt, read against the same word.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct NotDurable {
    /// The epoch the leg carried.
    pub epoch: u64,
    /// The word when the leg was read.
    pub word: u64,
}

impl DropPersisted {
    /// A peer's receipt for the `DROP` leg of namespace `id` the origin
    /// fanned at `epoch` (ADR-0189 D4): the word covers the epoch, so the
    /// writer accepted that drop after its `META` write returned. Epoch 0 is
    /// never answered (epochs count from 1).
    ///
    /// # Errors
    /// [`NotDurable`] when the word is below `epoch`, or `epoch` is 0.
    pub fn from_leg(id: NsId, epoch: u64, word: &CatalogWord) -> Result<DropPersisted, NotDurable> {
        if epoch == 0 || !word.covers(epoch) {
            return Err(NotDurable { epoch, word: word.load() });
        }
        Ok(DropPersisted { id, epoch })
    }
}

/// A leg's epoch, once the catalog word covers it (ADR-0189 D4): the
/// writer answered it, after its `META` write returned. Epoch 0 is never
/// answered (epochs count from 1).
fn leg_epoch(epoch: u64, word: &CatalogWord) -> Result<u64, NotDurable> {
    if epoch == 0 || !word.covers(epoch) {
        return Err(NotDurable { epoch, word: word.load() });
    }
    Ok(epoch)
}

impl IndexDeclared {
    /// A peer's receipt for the apply leg of the `Create` of `pair` the
    /// origin fanned at `epoch` (ADR-0216 D3): as
    /// [`DropPersisted::from_leg`], the word covers the epoch.
    ///
    /// # Errors
    /// [`NotDurable`] when the word is below `epoch`, or `epoch` is 0.
    pub fn from_leg(
        pair: IndexPair,
        epoch: u64,
        word: &CatalogWord,
    ) -> Result<IndexDeclared, NotDurable> {
        Ok(IndexDeclared { pair, epoch: leg_epoch(epoch, word)? })
    }
}

impl IndexRetired {
    /// A peer's receipt for the apply leg of the `Retire` of `pair`, as
    /// [`IndexDeclared::from_leg`].
    ///
    /// # Errors
    /// [`NotDurable`] when the word is below `epoch`, or `epoch` is 0.
    pub fn from_leg(
        pair: IndexPair,
        epoch: u64,
        word: &CatalogWord,
    ) -> Result<IndexRetired, NotDurable> {
        Ok(IndexRetired { pair, epoch: leg_epoch(epoch, word)? })
    }
}

impl IndexRebuilt {
    /// A peer's receipt for the apply leg of `rebuild`, as
    /// [`IndexDeclared::from_leg`].
    ///
    /// # Errors
    /// [`NotDurable`] when the word is below `epoch`, or `epoch` is 0.
    pub fn from_leg(
        rebuild: IndexRebuild,
        epoch: u64,
        word: &CatalogWord,
    ) -> Result<IndexRebuilt, NotDurable> {
        Ok(IndexRebuilt { rebuild, epoch: leg_epoch(epoch, word)? })
    }
}

/// What a cell's keyspace held when it applied a `DROP` (ADR-0189 D4,
/// D5): the namespace it removed, or nothing, which is a peer that never
/// applied its `CREATE` leg or a rollback whose origin never applied its
/// own. Either is an applied drop.
#[derive(Debug, PartialEq, Eq)]
pub enum DropApplied {
    /// The namespace was here and is gone; its spec as it was.
    Removed(NsSpec),
    /// The namespace was not here.
    Absent,
}

/// One sent request's reader half: not `Clone`, so one requester holds
/// it, and [`Requested::answer`] consumes it, so it yields one receipt.
#[derive(Debug)]
pub struct Requested<R: Receipt> {
    slot: Arc<Slot>,
    named: R::Named,
    receipt: PhantomData<fn() -> R>,
}

/// What a token's slot answers.
#[derive(Debug)]
pub enum Answer<R: Receipt> {
    /// Not answered yet: the token, to ask again on the word's next edge.
    Pending(Requested<R>),
    /// Refused before any effect.
    Refused(R::Refusal),
    /// Accepted, and durable.
    Accepted(R),
}

/// A slot for one DDL request on `named`: the writer half travels with the
/// request, the token stays with its sender.
#[must_use]
pub fn answer_slot<R: Receipt>(named: R::Named) -> (AnswerSlot<R::Refusal>, Requested<R>) {
    let slot = Arc::new(Slot::default());
    let writer = AnswerSlot(Arc::clone(&slot), PhantomData);
    (writer, Requested { slot, named, receipt: PhantomData })
}

impl<R: Receipt> Requested<R> {
    /// The answer once the writer stored it and `word` covers its epoch.
    #[must_use]
    pub fn answer(self, word: &CatalogWord) -> Answer<R> {
        let epoch = self.slot.epoch.load(Ordering::Acquire);
        if epoch == 0 || !word.covers(epoch) {
            return Answer::Pending(self);
        }
        match Verdict::from_code(self.slot.verdict.load(Ordering::Relaxed)) {
            Verdict::Accepted => Answer::Accepted(R::accepted(self.named, epoch)),
            Verdict::Refused(refusal) => Answer::Refused(refusal),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index_registry::IndexId;

    /// A directory publish with nothing staged: the token every answer takes.
    fn published() -> DirectoryPublished {
        inf_foundation::grants::GrantDirectory::new(
            inf_foundation::grants::DirectoryPayload::try_new().expect("a directory"),
        )
        .1
        .publish()
    }

    /// A token reads its own slot and nothing else: a later request's
    /// answer moves the word past an unanswered earlier one without
    /// answering it, and each answer carries its own epoch and verdict.
    #[test]
    fn a_token_answers_only_from_its_own_slot() {
        let (mut epochs, word) = CatalogEpochs::new();
        let (first_slot, first) = answer_slot::<CreatePersisted>(NsId(16));
        let (second_slot, second) = answer_slot::<DropPersisted>(NsId(17));
        let first = match first.answer(&word) {
            Answer::Pending(token) => token,
            Answer::Refused(_) | Answer::Accepted(_) => panic!("answered before the writer ran"),
        };
        // The writer dequeues the second request first: queue order.
        let taken = epochs.take();
        assert_eq!(taken.get(), 1);
        epochs.answer(taken, Some(second_slot), DdlVerdict::Accepted, published());
        let receipt = match second.answer(&word) {
            Answer::Accepted(receipt) => receipt,
            Answer::Pending(_) | Answer::Refused(_) => panic!("the answered token is accepted"),
        };
        assert_eq!((receipt.id(), receipt.fan_epoch()), (NsId(17), 1));
        let first = match first.answer(&word) {
            Answer::Pending(token) => token,
            Answer::Refused(_) | Answer::Accepted(_) => panic!("another request's answer"),
        };
        // A request with no slot (a readiness swap) moves the word.
        let taken = epochs.take();
        epochs.answer(taken, None, DdlVerdict::Accepted, published());
        assert!(word.covers(2));
        let first = match first.answer(&word) {
            Answer::Pending(token) => token,
            Answer::Refused(_) | Answer::Accepted(_) => panic!("still not its answer"),
        };
        let taken = epochs.take();
        epochs.answer(
            taken,
            Some(first_slot),
            DdlVerdict::Refused(DdlRefusal::NameExists),
            published(),
        );
        assert!(matches!(first.answer(&word), Answer::Refused(DdlRefusal::NameExists)));
        assert_eq!(word.load(), 3, "the word is the highest answered epoch");
    }

    /// A peer's `DROP` receipt needs the word to cover its leg's epoch.
    #[test]
    fn a_leg_receipt_needs_the_word_to_cover_its_epoch() {
        let (mut epochs, word) = CatalogEpochs::new();
        let ns = NsId(16);
        let early = DropPersisted::from_leg(ns, 1, &word).err();
        assert_eq!(early, Some(NotDurable { epoch: 1, word: 0 }), "the word is below the epoch");
        let taken = epochs.take();
        epochs.answer(taken, None, DdlVerdict::Accepted, published());
        let receipt = DropPersisted::from_leg(ns, 1, &word).expect("the word covers epoch 1");
        assert_eq!((receipt.id(), receipt.fan_epoch()), (ns, 1));
        assert!(DropPersisted::from_leg(ns, 2, &word).is_err(), "an epoch past the word");
        assert!(DropPersisted::from_leg(ns, 0, &word).is_err(), "epoch 0 is never answered");
    }

    /// An index delta's token mints its receipt from its own accepted
    /// answer, with the pair it named, and reads its own family's refusal.
    #[test]
    fn an_index_receipt_names_the_pair_its_token_asked_for() {
        let (mut epochs, word) = CatalogEpochs::new();
        let pair = IndexPair { id: IndexId(3), generation: 9 };
        let rebuild = IndexRebuild { id: IndexId(3), old: 9, new: 11 };
        let (declare_slot, declare) = answer_slot::<IndexDeclared>(pair);
        let (rebuild_slot, rebuilt) = answer_slot::<IndexRebuilt>(rebuild);
        let (retire_slot, retire) = answer_slot::<IndexRetired>(pair);
        let declare = match declare.answer(&word) {
            Answer::Pending(token) => token,
            Answer::Refused(_) | Answer::Accepted(_) => panic!("answered before the writer ran"),
        };
        let taken = epochs.take();
        epochs.answer(taken, Some(declare_slot), IndexVerdict::Accepted, published());
        let taken = epochs.take();
        epochs.answer(taken, Some(rebuild_slot), IndexVerdict::Accepted, published());
        let taken = epochs.take();
        let refused = IndexVerdict::Refused(IndexRefusal::UnknownPair);
        epochs.answer(taken, Some(retire_slot), refused, published());
        let Answer::Accepted(receipt) = declare.answer(&word) else {
            panic!("an accepted Create's token mints its receipt")
        };
        assert_eq!((receipt.pair(), receipt.fan_epoch()), (pair, 1));
        let Answer::Accepted(receipt) = rebuilt.answer(&word) else {
            panic!("an accepted Rebuild's token mints its receipt")
        };
        assert_eq!((receipt.rebuild(), receipt.fan_epoch()), (rebuild, 2));
        assert!(matches!(retire.answer(&word), Answer::Refused(IndexRefusal::UnknownPair)));
    }

    /// Every verdict survives its slot's code.
    #[test]
    fn every_verdict_round_trips_its_code() {
        for verdict in [
            IndexVerdict::Accepted,
            IndexVerdict::Refused(IndexRefusal::NotNext),
            IndexVerdict::Refused(IndexRefusal::NamespaceGone),
            IndexVerdict::Refused(IndexRefusal::NameExists),
            IndexVerdict::Refused(IndexRefusal::TooMany),
            IndexVerdict::Refused(IndexRefusal::UnknownPair),
            IndexVerdict::Refused(IndexRefusal::NamespaceTiered),
        ] {
            assert_eq!(IndexVerdict::from_code(verdict.code()), verdict);
        }
        for verdict in [
            DdlVerdict::Accepted,
            DdlVerdict::Refused(DdlRefusal::NameExists),
            DdlVerdict::Refused(DdlRefusal::PendingConflict),
            DdlVerdict::Refused(DdlRefusal::IdNotNext),
            DdlVerdict::Refused(DdlRefusal::TombstoneCapacity(TombstoneHeld::Paceable)),
            DdlVerdict::Refused(DdlRefusal::TombstoneCapacity(TombstoneHeld::Busy)),
            DdlVerdict::Refused(DdlRefusal::TombstoneCapacity(TombstoneHeld::Limit)),
            DdlVerdict::Refused(DdlRefusal::TieredCapacity(TieredHeld::Busy)),
            DdlVerdict::Refused(DdlRefusal::TieredCapacity(TieredHeld::Limit)),
        ] {
            assert_eq!(DdlVerdict::from_code(verdict.code()), verdict);
        }
    }
}
