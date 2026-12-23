//! The control writer's index book (ADR-0216 D2, D4, D20): the catalog's
//! index records, sorted by id, and the two identity counters. It is seeded
//! from the boot catalog, only a delta or a namespace drop the writer
//! accepted changes it, and it is a payload's whole index section.
//!
//! Every step is a function of the book, the live namespaces and one
//! message: no file, no clock, no handle. The writer swaps `META` and
//! answers around it.
//!
//! | Message | Accepted when | The record after | Else |
//! |---|---|---|---|
//! | `Create` | the id and the generation are the counters' next | `Declared` | `NotNext` |
//! | | and the namespace is live | | `NamespaceGone` |
//! | | and not tiered (ADR-0216 D3, D11.4) | | `NamespaceTiered` |
//! | | and the name is free in it | | `NameExists` |
//! | | and the book holds fewer than 64 | | `TooMany` |
//! | `Retire` | a record holds the exact pair, any state | gone | `UnknownPair` |
//! | `Rebuild` | a record holds `(id, old)`, any state | `new`, `Backfilling` | `UnknownPair` |
//! | | and `new` is the counter's next | | `NotNext` |
//! | a namespace `DROP` | the writer accepted it | every one of its records gone | |
//! | readiness | the exact pair, `Declared` or `Backfilling` | `Ready`: applied | |
//! | | the exact pair, `Ready` | unchanged: confirmed | dropped |
//!
//! | Invariant | Enforced by |
//! |---|---|
//! | one record an id, in id order: a `Create` names the counter's next | assert (I) |
//! | one live record a namespace and name: `Create`'s third row | assert (I) |
//! | at most [`INDEXES_PER_NODE_MAX`] records: `Create`'s fourth | assert (I) |
//! | an id and a generation are accepted once: each counter is past every record | assert (I) |
//! | no readiness delta creates or regresses: [`ReadinessDelta`] names a pair alone | type |
//! | the decoder reads what is declared: [`IndexDeclaration`]'s one constructor | type |
//! | no record is `Dropping`: the seed drops it, no row writes it | test only: a decode rule |

// ADR-0144 D2/D3: a decoder scope; docs/lint-scopes.tsv names its tier per lint family.
#![cfg_attr(
    not(test),
    deny(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_possible_wrap,
        clippy::arithmetic_side_effects
    )
)]

use inf_log::NsId;

use super::IndexCatalog;
#[cfg(any(feature = "doc", inf_canary_idx_readiness_creates))]
use crate::index_key::IndexKeyType;
use crate::index_registry::{INDEXES_PER_NODE_MAX, IndexId, IndexSpec, IndexState};
use crate::limits::{INDEX_GENERATIONS_EXHAUSTED, INDEX_IDS_EXHAUSTED};
use crate::ns::ddl::{IndexRefusal, IndexVerdict};
use crate::ns::{FIRST_NAMED_NS_ID, NsSpec};

// A spent counter is the value with no successor, so the one checked
// successor of a delta's id or generation is the exhaustion check too.
const _: () = assert!(INDEX_IDS_EXHAUSTED.checked_add(1).is_none());
const _: () = assert!(INDEX_GENERATIONS_EXHAUSTED.checked_add(1).is_none());

/// One index at one generation: what a delta, a receipt and a readiness
/// delta name.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct IndexPair {
    /// The index's id, declared once and never reused.
    pub id: IndexId,
    /// Its generation: each `Create` and `Rebuild` takes the counter's next.
    pub generation: u64,
}

/// A `Rebuild`: the generation it replaces and the one it declares.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct IndexRebuild {
    /// The index.
    pub id: IndexId,
    /// The generation its record holds.
    pub old: u64,
    /// The generation counter's next.
    pub new: u64,
}

/// A new index's declaration. Its one constructor runs the decoder's own
/// checks of a name and a program, so the writer never emits a record the
/// next boot refuses; it has no state, so a `Create` declares and nothing
/// more (ADR-0216 D2).
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct IndexDeclaration {
    spec: IndexSpec,
}

impl IndexDeclaration {
    /// The declaration of `pair` on `ns`.
    ///
    /// # Errors
    /// `InvalidName` or `InvalidProgram`, as the catalog decoder refuses
    /// them.
    #[cfg(feature = "doc")]
    pub fn try_new(
        pair: IndexPair,
        ns: NsId,
        name: Vec<u8>,
        program: Vec<u8>,
        key_type: IndexKeyType,
    ) -> Result<IndexDeclaration, crate::index_registry::IndexError> {
        use crate::index_registry::{IndexError, validate_index_program};
        if !crate::index_registry::valid_index_name(&name) {
            return Err(IndexError::InvalidName);
        }
        validate_index_program(&program).map_err(IndexError::InvalidProgram)?;
        let IndexPair { id, generation } = pair;
        let state = IndexState::Declared;
        let spec = IndexSpec { id, generation, ns, name, program, key_type, state };
        Ok(IndexDeclaration { spec })
    }

    /// The pair it declares: what its receipt names.
    #[must_use]
    pub fn pair(&self) -> IndexPair {
        IndexPair { id: self.spec.id, generation: self.spec.generation }
    }
}

/// A declaration delta: one index DDL program's, sent under the DDL ticket
/// and awaited (ADR-0216 D2, D3).
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum IndexDelta {
    /// Declares a new index.
    Create(IndexDeclaration),
    /// Removes the record of exactly this pair; its name is free.
    Retire(IndexPair),
    /// Moves the record of exactly `(id, old)` to its next generation.
    Rebuild(IndexRebuild),
}

/// Cell 0's report that every cell serves this pair (ADR-0216 D20). It
/// carries no declaration, so it can neither create, regress nor resurrect
/// one.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct ReadinessDelta(pub IndexPair);

/// What the book made of a readiness delta (ADR-0216 D20).
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
#[must_use = "only an applied delta writes META, and only a dropped one is stale"]
pub enum Readiness {
    /// The record is `Ready` from now: `META` is written.
    Applied,
    /// It was `Ready` already: nothing is written.
    Confirmed,
    /// No record holds the pair: nothing changes, `idx_delta_stale` + 1.
    Dropped,
}

/// One accepted delta's change, decided whole before the book moves.
enum Step {
    Insert { at: usize, record: IndexSpec, next_id: u32, next_generation: u64 },
    Remove { at: usize },
    Rebuild { at: usize, generation: u64, next_generation: u64 },
}

/// The writer's index book (ADR-0216 D1): see the module's tables.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct IndexBook {
    /// The payload's index section. Its backing is reserved to the cap at
    /// the seed, so no acceptance allocates.
    section: IndexCatalog,
}

impl IndexBook {
    /// The book of a boot: the decoded section's records less any
    /// `Dropping` one, which is read as retired (ADR-0216 D8), and its
    /// counters as they are.
    #[must_use]
    pub fn seed(boot: &IndexCatalog) -> IndexBook {
        let mut entries = Vec::with_capacity(INDEXES_PER_NODE_MAX);
        let seeded = |record: &&IndexSpec| {
            record.state != IndexState::Dropping || cfg!(inf_canary_idx_seed_keeps_dropping)
        };
        entries.extend(boot.entries.iter().filter(seeded).cloned());
        entries.sort_unstable_by_key(|record: &IndexSpec| record.id);
        let (mut next_id, mut next_generation) = (boot.next_id, boot.next_generation);
        // Canary: the counters are read back from the records, so an id a
        // retirement freed is the next one again after a boot.
        if cfg!(inf_canary_idx_boot_counters_from_book) {
            let past = |top: Option<u64>| top.unwrap_or(0).checked_add(1).unwrap_or(1);
            next_generation = past(entries.iter().map(|r| r.generation).max());
            let id = past(entries.iter().map(|r| u64::from(r.id.0)).max());
            next_id = u32::try_from(id).unwrap_or(next_id);
        }
        IndexBook { section: IndexCatalog { next_id, next_generation, entries } }
    }

    /// The index section of the next payload: the book as it is.
    #[must_use]
    pub fn section(&self) -> &IndexCatalog {
        &self.section
    }

    /// One declaration delta against the book, the `namespaces` the writer
    /// last wrote and the two counters (ADR-0216 D2, D4). A numbered
    /// database is live, and a named namespace `namespaces` holds. An acceptance
    /// moves the record and the counters together, before any payload; a
    /// refusal moves nothing. One pass of the book's records, and for a
    /// `Create` one of the namespaces, whose payload it shapes next.
    pub fn apply(&mut self, delta: IndexDelta, namespaces: &[NsSpec]) -> IndexVerdict {
        match self.plan(delta, namespaces) {
            Ok(step) => {
                self.commit(step);
                self.assert_whole();
                IndexVerdict::Accepted
            }
            Err(refusal) => {
                if cfg!(inf_canary_idx_refusal_moves_state) {
                    self.section.entries.clear();
                }
                IndexVerdict::Refused(refusal)
            }
        }
    }

    /// The acceptance table, the first row that refuses.
    fn plan(&self, delta: IndexDelta, namespaces: &[NsSpec]) -> Result<Step, IndexRefusal> {
        let IndexCatalog { next_id, next_generation, entries } = &self.section;
        let any_next = cfg!(inf_canary_idx_accepts_not_next);
        match delta {
            IndexDelta::Create(IndexDeclaration { spec }) => {
                let is_next = spec.id.0 == *next_id && spec.generation == *next_generation;
                let next_id = spec.id.0.checked_add(1).ok_or(IndexRefusal::NotNext)?;
                let next_generation =
                    spec.generation.checked_add(1).ok_or(IndexRefusal::NotNext)?;
                if !is_next && !any_next {
                    return Err(IndexRefusal::NotNext);
                }
                let named = namespaces.iter().find(|e| e.id == spec.ns);
                let live = spec.ns.0 < FIRST_NAMED_NS_ID || named.is_some();
                if !live && !cfg!(inf_canary_idx_create_ignores_namespace) {
                    return Err(IndexRefusal::NamespaceGone);
                }
                let tiered = named.is_some_and(|e| e.tier.is_some());
                if tiered && !cfg!(inf_canary_idx_tiered_accepted) {
                    return Err(IndexRefusal::NamespaceTiered);
                }
                let taken = entries.iter().any(|r| r.ns == spec.ns && r.name == spec.name);
                if taken && !cfg!(inf_canary_idx_create_ignores_name) {
                    return Err(IndexRefusal::NameExists);
                }
                if entries.len() >= INDEXES_PER_NODE_MAX && !cfg!(inf_canary_idx_cap_unchecked) {
                    return Err(IndexRefusal::TooMany);
                }
                let at = entries.partition_point(|r| r.id < spec.id);
                Ok(Step::Insert { at, record: spec, next_id, next_generation })
            }
            IndexDelta::Retire(pair) => {
                let by_id = cfg!(inf_canary_idx_retire_by_id);
                let exact =
                    |r: &IndexSpec| r.id == pair.id && (r.generation == pair.generation || by_id);
                let at = entries.iter().position(exact).ok_or(IndexRefusal::UnknownPair)?;
                Ok(Step::Remove { at })
            }
            IndexDelta::Rebuild(IndexRebuild { id, old, new }) => {
                let any_old = cfg!(inf_canary_idx_rebuild_ignores_old);
                let exact = |r: &IndexSpec| r.id == id && (r.generation == old || any_old);
                let at = entries.iter().position(exact).ok_or(IndexRefusal::UnknownPair)?;
                // Canary: a rebuild is legal from `Ready` alone, as the
                // registry's is; the table has no state column (ADR-0216 D2).
                if cfg!(inf_canary_idx_rebuild_needs_ready)
                    && entries.get(at).is_some_and(|r| r.state != IndexState::Ready)
                {
                    return Err(IndexRefusal::UnknownPair);
                }
                let is_next = new == *next_generation;
                let next_generation = new.checked_add(1).ok_or(IndexRefusal::NotNext)?;
                if !is_next && !any_next {
                    return Err(IndexRefusal::NotNext);
                }
                Ok(Step::Rebuild { at, generation: new, next_generation })
            }
        }
    }

    /// A planned step, whole and infallible: its position was read from
    /// this book under this borrow's caller.
    fn commit(&mut self, step: Step) {
        let section = &mut self.section;
        match step {
            Step::Insert { at, record, next_id, next_generation } => {
                section.entries.insert(at, record);
                section.next_id = next_id;
                section.next_generation = next_generation;
            }
            Step::Remove { at } => {
                section.entries.remove(at);
            }
            Step::Rebuild { at, generation, next_generation } => {
                let record = &mut section.entries[at];
                record.generation = generation;
                record.state = IndexState::Backfilling;
                section.next_generation = next_generation;
            }
        }
    }

    /// One readiness delta (ADR-0216 D20): it can only set the one record
    /// of its exact pair to `Ready`.
    pub fn ready(&mut self, delta: ReadinessDelta) -> Readiness {
        let ReadinessDelta(pair) = delta;
        let any_generation = cfg!(inf_canary_idx_readiness_ignores_generation);
        let exact = |r: &&mut IndexSpec| {
            r.id == pair.id && (r.generation == pair.generation || any_generation)
        };
        let Some(record) = self.section.entries.iter_mut().find(exact) else {
            #[cfg(inf_canary_idx_readiness_creates)]
            self.section.entries.push(IndexSpec {
                id: pair.id,
                generation: pair.generation,
                ns: NsId(0),
                name: b"xa".to_vec(),
                program: vec![1, 0, 1],
                key_type: IndexKeyType::Bool,
                state: IndexState::Ready,
            });
            // Canary: the pair it names is declared, `Ready`.
            return if cfg!(inf_canary_idx_readiness_creates) {
                Readiness::Applied
            } else {
                Readiness::Dropped
            };
        };
        match record.state {
            IndexState::Ready => Readiness::Confirmed,
            IndexState::Declared if cfg!(inf_canary_idx_backfilling_only) => Readiness::Dropped,
            IndexState::Declared | IndexState::Backfilling => {
                record.state = IndexState::Ready;
                Readiness::Applied
            }
            // Never in the book; read as no record.
            IndexState::Dropping => Readiness::Dropped,
        }
    }

    /// A namespace `DROP` the writer accepted takes its index records with
    /// it, in the same payload (ADR-0216 D2).
    pub fn drop_namespace(&mut self, ns: NsId) {
        self.section.entries.retain(|r| r.ns != ns || cfg!(inf_canary_ns_index_record_kept));
    }

    /// The hint at `slot`, a function of the book alone (ADR-0216 D20): the
    /// generation of the record at that rank if it is `Ready`, else 0.
    #[must_use]
    pub fn hint(&self, slot: usize) -> u64 {
        let ready = |r: &&IndexSpec| r.state == IndexState::Ready;
        self.section.entries.get(slot).filter(ready).map_or(0, |r| r.generation)
    }

    /// Assert (I): what one accepted delta may never leave, since every
    /// payload after it would carry it. At most 64 records, at DDL rate.
    fn assert_whole(&self) {
        // Each of these plants is the oracle's to see.
        if cfg!(any(
            inf_canary_idx_accepts_not_next,
            inf_canary_idx_create_ignores_name,
            inf_canary_idx_cap_unchecked,
        )) {
            return;
        }
        let IndexCatalog { next_id, next_generation, entries } = &self.section;
        assert!(entries.len() <= INDEXES_PER_NODE_MAX, "the index book passed its cap");
        let mut rest = entries.as_slice();
        while let [record, after @ ..] = rest {
            let counted = record.id.0 < *next_id && record.generation < *next_generation;
            assert!(counted, "an index counter is not past a record");
            assert!(after.first().is_none_or(|r| record.id < r.id), "two index records an id");
            let twin = after.iter().any(|r| r.ns == record.ns && r.name == record.name);
            assert!(!twin, "two live indexes a namespace and name");
            rest = after;
        }
    }
}
