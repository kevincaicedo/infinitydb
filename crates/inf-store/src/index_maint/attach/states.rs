//! Each attach entry's state and *kept* bit, by ordinal, with the masks a
//! plan reads in place of a pass over them (ADR-0223 table 2, D15, D18). The
//! one type that holds them, in a module of its own: its fields are private
//! here, so neither the table nor its other children write a state, a bit or
//! a mask but through [`EntryStates::set_state`], [`EntryStates::set_kept`]
//! and [`EntryStates::recount`], and the masks move with each write.

use super::{AttachState, Kept};

/// Each state's and each *kept* value's ordinals, derived from the entries.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct StateMasks {
    /// `Loaded` or `Converged`: the holders.
    pub(super) holding: u64,
    /// `Building(_)`.
    pub(super) building: u64,
    /// `Queued`.
    pub(super) queued: u64,
    /// `Queued`, `Parked(_)` or `Vetoed`: those an insert half counts kept.
    pub(super) waiting: u64,
    /// *kept*: `Yes` or `Struck(_)`.
    pub(super) kept: u64,
    /// `Struck(_)`, by any walk.
    pub(super) struck: u64,
}

impl StateMasks {
    /// The masks of `slots`, counted one entry at a time.
    fn count(slots: &[Slot]) -> StateMasks {
        let mut masks = StateMasks::default();
        for (ord, slot) in slots.iter().enumerate() {
            masks.place_state(ord, slot.state);
            masks.place_kept(ord, slot.kept);
        }
        masks
    }

    /// `ord`'s bit moved to the masks of `state`.
    fn place_state(&mut self, ord: usize, state: AttachState) {
        let bit = 1u64 << ord;
        for mask in [&mut self.holding, &mut self.building, &mut self.queued, &mut self.waiting] {
            *mask &= !bit;
        }
        match state {
            AttachState::Loaded | AttachState::Converged => self.holding |= bit,
            AttachState::Building(_) => self.building |= bit,
            AttachState::Queued => {
                self.queued |= bit;
                self.waiting |= bit;
            }
            AttachState::Parked(_) | AttachState::Vetoed(_) => self.waiting |= bit,
        }
    }

    /// `ord`'s bit moved to the masks of `kept`.
    fn place_kept(&mut self, ord: usize, kept: Kept) {
        let bit = 1u64 << ord;
        self.kept &= !bit;
        self.struck &= !bit;
        match kept {
            Kept::No => {}
            Kept::Yes => self.kept |= bit,
            Kept::Struck(_) => {
                self.kept |= bit;
                self.struck |= bit;
            }
        }
    }
}

/// One entry's state and *kept* bit.
#[derive(Copy, Clone, Debug)]
struct Slot {
    state: AttachState,
    kept: Kept,
}

/// Where an install or a `DROP` moves the ordinals.
#[derive(Copy, Clone, Debug)]
pub(super) enum OrdinalMove {
    /// An entry appended, queued, *kept* as given.
    Install(Kept),
    /// The entry at this ordinal removed; those above it move down one.
    Remove(usize),
}

/// The entries' states and *kept* bits by ordinal, and their masks.
#[derive(Default)]
pub(super) struct EntryStates {
    slots: Vec<Slot>,
    masks: StateMasks,
}

impl EntryStates {
    pub(super) fn state(&self, ord: usize) -> AttachState {
        self.slots[ord].state
    }

    pub(super) fn kept(&self, ord: usize) -> Kept {
        self.slots[ord].kept
    }

    /// The masks, a copy: writing it moves nothing.
    pub(super) fn masks(&self) -> StateMasks {
        self.masks
    }

    /// Every entry's state, by ordinal.
    pub(super) fn states(&self) -> impl Iterator<Item = AttachState> + '_ {
        self.slots.iter().map(|slot| slot.state)
    }

    /// The one writer of an entry's state: its masks move with it.
    pub(super) fn set_state(&mut self, ord: usize, state: AttachState) {
        self.slots[ord].state = state;
        self.masks.place_state(ord, state);
        self.debug_assert_masks();
    }

    /// The one writer of an entry's *kept* bit: its masks move with it.
    pub(super) fn set_kept(&mut self, ord: usize, kept: Kept) {
        self.slots[ord].kept = kept;
        self.masks.place_kept(ord, kept);
        self.debug_assert_masks();
    }

    /// The ordinals moved by an install or a `DROP`, the masks counted again.
    pub(super) fn recount(&mut self, moved: OrdinalMove) {
        match moved {
            OrdinalMove::Install(kept) => {
                self.slots.push(Slot { state: AttachState::Queued, kept })
            }
            OrdinalMove::Remove(ord) => {
                self.slots.remove(ord);
            }
        }
        self.masks = StateMasks::count(&self.slots);
    }

    /// The masks are the slots' (debug builds): a write that moved one and
    /// not the other is caught at the write.
    fn debug_assert_masks(&self) {
        if cfg!(debug_assertions) {
            let counted = StateMasks::count(&self.slots);
            debug_assert_eq!(self.masks, counted, "the state masks drifted from the entries");
        }
    }
}
