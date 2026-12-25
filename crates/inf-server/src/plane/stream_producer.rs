//! A producer cell's stream slots and their identities (ADR-0229 D4 as A1
//! reads it, D9): one slot an owner record, indexed by the record's slot,
//! and one word a stream, `owner_generation`, that a consumer echoes in
//! every step.
//!
//! The word is two fields: the low [`STREAM_SLOT_BITS`] its slot's index,
//! the high 48 a counter the cell keeps, read before the open's capacity
//! test and raised only when the open takes its slot. The counter never
//! wraps: the open that finds it at [`STREAM_OPENS_MAX`] stops the cell
//! before its capacity test, so no slot, hold or own byte exists for it. A
//! step answers only when its word equals its slot's, whole, so a spent
//! identity never names its slot's next occupant; an index at or past the
//! cell's slots answers `Stale` before it indexes.
//!
//! The owner record's own handle never crosses the wire: its slab's
//! generation wraps, legal there only because no holder of an old handle
//! remains when a slot frees, and a consumer holds what the wire carried.

use core::num::NonZeroU64;

use inf_foundation::bounded::CapError;
use inf_store::{Ended, StreamOwner};

/// Bits of an identity that name its producer slot. Unit: bits. Owner:
/// [`OwnerGeneration`]. Crossing: none; the const assertion below holds the
/// owner records' ceiling to them, a build error past it.
pub(super) const STREAM_SLOT_BITS: u32 = 16;

/// Opens that took a slot, a producer cell, a process's life: the counter's
/// 48 bits (ADR-0229 A1). Unit: opens. Owner: [`ProducerStreams`].
/// Crossing: the open that finds the counter here stops the cell before its
/// capacity test; INF 8.9 years at 10^6 opens a second on one cell.
pub(super) const STREAM_OPENS_MAX: u64 = (1 << (u64::BITS - STREAM_SLOT_BITS)) - 1;

const SLOT_MASK: u64 = (1 << STREAM_SLOT_BITS) - 1;

const _: () = assert!(inf_store::REPLY_STREAM_OWNERS_MAX <= 1 << STREAM_SLOT_BITS);

/// A stream's identity at its producer: the counter over the slot's index.
/// Minted only by [`ProducerStreams`]'s open; a step's word is
/// [`OwnerGeneration::named`], unchecked until its slot's lookup compares
/// it whole.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct OwnerGeneration(NonZeroU64);

impl OwnerGeneration {
    /// The identity of the open the counter's `count` names, in `owner`'s
    /// slot. `count` is at least 1, so the word is never zero.
    fn mint(count: u64, owner: &StreamOwner) -> OwnerGeneration {
        debug_assert!(count >= 1, "a counter of opens begins at 1");
        debug_assert!(count <= STREAM_OPENS_MAX, "the open at the counter's end stopped the cell");
        let index = u64::from(owner.index());
        debug_assert!(index <= SLOT_MASK, "an owner record's slot fits the identity's field");
        let word = (count << STREAM_SLOT_BITS) | index;
        OwnerGeneration(NonZeroU64::new(word).expect("the count's field is at least 1"))
    }

    /// A step's word as the wire carried it: its lookup is its check.
    pub(super) fn named(word: NonZeroU64) -> OwnerGeneration {
        OwnerGeneration(word)
    }

    /// The slot the word names, unchecked against the cell's slots: the
    /// mask's 16 bits fit any `usize`.
    fn index(self) -> usize {
        (self.0.get() & SLOT_MASK) as usize
    }

    /// The word, as `StreamId::owner_generation` carries it.
    pub(super) fn word(self) -> NonZeroU64 {
        self.0
    }
}

/// One stream's slot: its identity, the sequence its next `Next` must
/// carry, its owner record and its source, which the open measured.
#[derive(Debug)]
pub(super) struct ProducerSlot<T> {
    generation: OwnerGeneration,
    sequence: u64,
    owner: StreamOwner,
    pub(super) source: T,
}

impl<T> ProducerSlot<T> {
    /// The sequence the next `Next` carries.
    pub(super) fn sequence(&self) -> u64 {
        self.sequence
    }

    /// A served `Next` moves the sequence on; sequences are unreachable at
    /// `u64` (ADR-0229 D4), so the add is checked.
    pub(super) fn advance(&mut self) {
        self.sequence = self.sequence.checked_add(1).expect("a stream's sequences end past u64");
    }

    /// The owner record, for the hold table's step.
    pub(super) fn owner(&self) -> &StreamOwner {
        &self.owner
    }
}

/// A producer cell's S slots, built whole at the cell's boot (ADR-0229 D3,
/// D9), and its counter of opens.
#[derive(Debug)]
pub(super) struct ProducerStreams<T> {
    slots: Box<[Option<ProducerSlot<T>>]>,
    /// Slots in use, at most S: moved where a slot is taken or freed, so
    /// MAINTAIN reads it without a walk of the slots.
    in_use: u32,
    /// Opens that took a slot in this process's life.
    opened: u64,
    /// `reply_steps_diagnosed`, per cell: Nexts of a sequence other than
    /// their slot's, answered nothing (ADR-0229 D4).
    diagnosed: u64,
}

impl<T> ProducerStreams<T> {
    /// S slots, every one free, the counter at zero.
    ///
    /// # Errors
    /// `CapError::Layout` for an S of zero or past the owner records'
    /// ceiling; `Alloc` for a refused allocation, before the cell serves.
    pub(super) fn new(streams_max: u32) -> Result<ProducerStreams<T>, CapError> {
        if streams_max == 0 || streams_max > inf_store::REPLY_STREAM_OWNERS_MAX {
            return Err(CapError::Layout);
        }
        let count = usize::try_from(streams_max).map_err(|_| CapError::Layout)?;
        let mut slots = Vec::new();
        slots.try_reserve_exact(count).map_err(|_| CapError::Alloc)?;
        slots.resize_with(count, || None);
        Ok(ProducerStreams { slots: slots.into_boxed_slice(), in_use: 0, opened: 0, diagnosed: 0 })
    }

    /// An open in its Prepared: the counter read, then `capacity`, the hold
    /// table's capacity test and its acts, then the slot taken and the
    /// identity minted. `capacity` hears of each stream a cap ended through
    /// the callback it is handed, which frees that stream's slot here and
    /// hands its identity and source to `capped`.
    ///
    /// # Errors
    /// The capacity test's refusal: no slot taken, no identity spent.
    ///
    /// # Panics
    /// At the counter's end, before the capacity test: the cell stops
    /// (ADR-0229 D4 as A1 reads it; ADR-0177 D7's form).
    pub(super) fn open<R>(
        &mut self,
        capacity: impl FnOnce(&mut dyn FnMut(Ended)) -> Result<StreamOwner, R>,
        source: T,
        capped: &mut dyn FnMut(OwnerGeneration, T),
    ) -> Result<OwnerGeneration, R> {
        let late_stop = cfg!(inf_canary_reply_ident_exhaustion_after_effects);
        if !late_stop {
            self.stop_at_end();
        }
        // The plant: the counter raised before the capacity test, so a
        // refused open spends an identity.
        let early = cfg!(inf_canary_reply_ident_refused_spends);
        if early {
            self.opened += 1;
        }
        let owner = capacity(&mut |ended| {
            // The plant: the end is left to the victim's own step, so its
            // slot stays in use.
            if cfg!(inf_canary_reply_stream_victim_keeps_slot) {
                return;
            }
            if let Some(slot) = self.end_capped(&ended) {
                capped(slot.generation, slot.source);
            }
        })?;
        if late_stop {
            self.stop_at_end();
        }
        Ok(self.occupy(owner, source, early))
    }

    /// The step whose word is `generation`: its slot when the word equals
    /// the slot's, whole; `None`, which answers `Stale`, for an index at or
    /// past the cell's slots, a free slot or another stream's.
    pub(super) fn step(&mut self, generation: OwnerGeneration) -> Option<&mut ProducerSlot<T>> {
        let slot = self.slot_named(generation.index())?;
        slot.as_mut().filter(|slot| slot.generation == generation)
    }

    /// The stream's terminal step frees its slot and hands back its owner
    /// record, which the hold table ends in the same step; `None` for a
    /// word that names no stream, which [`Self::step`] answered `Stale`.
    pub(super) fn end(&mut self, generation: OwnerGeneration) -> Option<(StreamOwner, T)> {
        let named = self.slots.get_mut(generation.index())?;
        if named.as_ref().is_none_or(|slot| slot.generation != generation) {
            return None;
        }
        let slot = named.take()?;
        self.in_use -= 1;
        Some((slot.owner, slot.source))
    }

    /// `reply_streams_in_use`, per cell: the slots in use.
    pub(super) fn streams_in_use(&self) -> u32 {
        self.in_use
    }

    /// Slots in use, and S, each at most S, a `u32`: the count, checked
    /// against a walk of the slots.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn in_use(&self) -> (u32, u32) {
        let used = self.slots.iter().filter(|slot| slot.is_some()).count();
        debug_assert_eq!(used, self.in_use as usize, "the count is the slots in use");
        (self.in_use, self.slots.len() as u32)
    }

    /// Opens that took a slot in this process's life.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn opened(&self) -> u64 {
        self.opened
    }

    /// A Next of another sequence than its slot's, diagnosed.
    pub(super) fn note_diagnosed(&mut self) {
        self.diagnosed += 1;
    }

    /// `reply_steps_diagnosed`, per cell.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn diagnosed(&self) -> u64 {
        self.diagnosed
    }

    /// The slot an index names: read against S before it indexes (I30).
    fn slot_named(&mut self, index: usize) -> Option<&mut Option<ProducerSlot<T>>> {
        // The plant: the index read unchecked, so a step of index S
        // indexes past the table.
        if cfg!(inf_canary_reply_ident_index_unchecked) {
            return Some(&mut self.slots[index]);
        }
        self.slots.get_mut(index)
    }

    /// The open at the counter's end stops the cell (I29).
    fn stop_at_end(&self) {
        if self.opened >= STREAM_OPENS_MAX && !cfg!(inf_canary_reply_ident_generation_wraps) {
            panic!("a producer cell's stream identities are spent: {STREAM_OPENS_MAX} opens");
        }
    }

    /// The open takes its slot: the counter rises by one (unless the plant
    /// raised it already) and the identity is minted.
    fn occupy(&mut self, owner: StreamOwner, source: T, raised: bool) -> OwnerGeneration {
        // The plant: a generation reused early, the counter raised by the
        // cell's first open alone, so a reused slot mints its last
        // occupant's word again.
        let reused = cfg!(inf_canary_reply_generation_reused_early) && self.opened > 0;
        if !raised && !reused {
            self.opened += 1;
        }
        // The plant: the counter masked at its width, so it wraps to 1 and
        // a spent identity names its slot's next occupant.
        let count = if cfg!(inf_canary_reply_ident_generation_wraps) {
            (self.opened - 1) % STREAM_OPENS_MAX + 1
        } else {
            self.opened
        };
        let generation = OwnerGeneration::mint(count, &owner);
        let slot = &mut self.slots[generation.index()];
        // The plant's victim keeps the slot the opener's record names, and
        // the test's oracle reads the count.
        debug_assert!(
            slot.is_none() || cfg!(inf_canary_reply_stream_victim_keeps_slot),
            "an owner record's slot is free when the record is"
        );
        *slot = Some(ProducerSlot { generation, sequence: 0, owner, source });
        self.in_use += 1;
        generation
    }

    /// A cap ended a stream in another open's Prepared: its record is free,
    /// so its slot is, and nothing is sent; its consumer learns `Stale` at
    /// its next step (ADR-0229 D9).
    fn end_capped(&mut self, ended: &Ended) -> Option<ProducerSlot<T>> {
        let slot = self.slots[ended.index() as usize].take();
        debug_assert!(
            slot.as_ref().is_some_and(|slot| ended.names(&slot.owner)),
            "a cap ends a stream in its slot",
        );
        self.in_use -= u32::from(slot.is_some());
        slot
    }

    /// Sets the counter, so a test reaches its end.
    #[cfg(test)]
    pub(super) fn set_opened_for_test(&mut self, opened: u64) {
        self.opened = opened;
    }
}

/// A producer slot's stride, the slot type's size: `empty_idle_rss`'s bill
/// reads it, S of them a cell, one exact allocation at the cell's boot.
#[cfg(all(feature = "doc", test))]
pub(super) const PRODUCER_SLOT_BYTES: usize =
    size_of::<Option<ProducerSlot<source::StreamSource>>>();

#[cfg(feature = "doc")]
#[path = "stream_producer/source.rs"]
mod source;
#[cfg(feature = "query")]
pub(in crate::plane) use source::{FetchOpen, Unmeasured, WithinReplyLimit, measure_fetched};
#[cfg(feature = "doc")]
pub(super) use source::{ProducerOut, route_stream_step};
#[cfg(feature = "doc")]
pub(crate) use source::{StreamMark, WholeOpen};

#[cfg(test)]
#[path = "stream_producer_tests.rs"]
mod stream_producer_tests;
