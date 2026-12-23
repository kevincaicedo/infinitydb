//! The fair cursor a peer (ADR-0249 D3): which connection's stream steps
//! next toward it.
//!
//! What a stream owes its producer is its entry's
//! ([`super::stream_budget`]); a connection with such an entry has a bit
//! toward that producer here, and no node, waiter or wake. One pass an
//! iteration goes over the bits from where the last one stopped and gives
//! each connection found one turn, one step, while the peer has a progress
//! credit free. It is owed when a bit is set, and when a result returned a
//! credit beside one; the cell does not park while it is.

use inf_foundation::CellId;

use super::stream_budget::Owes;

/// The bits of a word.
const WORD_BITS: u32 = u64::BITS;

/// A connection slot a bit, and a bit a word of them that holds one, so a
/// search reads one word in 4,096 slots.
#[derive(Debug)]
struct SlotSet {
    words: Box<[u64]>,
    held: Box<[u64]>,
}

/// A bit's place: its word, and its bit there.
fn place(bit: u32) -> (usize, u64) {
    ((bit / WORD_BITS) as usize, 1 << (bit % WORD_BITS))
}

/// The first bit of `words` at `from` or after it.
fn first_from(words: &[u64], from: u32) -> Option<u32> {
    let (at, bit) = place(from);
    let head = words.get(at)? & !(bit - 1);
    let rest = words.iter().copied().skip(at + 1);
    let found = core::iter::once(head).chain(rest).position(|word| word != 0)?;
    let at = at + found;
    let word = if found == 0 { head } else { words[at] };
    Some(u32::try_from(at).ok()? * WORD_BITS + word.trailing_zeros())
}

impl SlotSet {
    fn new(slots: u32) -> SlotSet {
        let words = slots.div_ceil(WORD_BITS);
        let zeroed = |bits: u32| vec![0; bits.div_ceil(WORD_BITS) as usize].into_boxed_slice();
        SlotSet { words: zeroed(slots), held: zeroed(words) }
    }

    fn insert(&mut self, slot: u32) {
        let (at, bit) = place(slot);
        self.words[at] |= bit;
        let (at, bit) = place(slot / WORD_BITS);
        self.held[at] |= bit;
    }

    fn remove(&mut self, slot: u32) {
        let (at, bit) = place(slot);
        self.words[at] &= !bit;
        if self.words[at] == 0 {
            let (at, bit) = place(slot / WORD_BITS);
            self.held[at] &= !bit;
        }
    }

    fn is_empty(&self) -> bool {
        self.held.iter().all(|&word| word == 0)
    }

    /// The first slot at `from` or after it.
    fn at_or_after(&self, from: u32) -> Option<u32> {
        let (at, bit) = place(from);
        let here = self.words.get(at)? & !(bit - 1);
        if here != 0 {
            return Some(from - from % WORD_BITS + here.trailing_zeros());
        }
        let word = first_from(&self.held, from / WORD_BITS + 1)?;
        Some(word * WORD_BITS + self.words[word as usize].trailing_zeros())
    }
}

/// The connections with a step to make toward one peer, and the slot the
/// next turn is searched from.
#[derive(Debug)]
struct PeerTurns {
    wanting: SlotSet,
    next: u32,
}

/// A consumer cell's cursors, one a peer.
#[derive(Debug)]
pub(super) struct StepCursor {
    peers: Box<[PeerTurns]>,
    /// The pass is owed.
    owed: bool,
}

impl StepCursor {
    /// The cursors of `cell`, over `slots` connection slots; a peer's bits
    /// are allocated here, and none toward the cell itself.
    pub(super) fn new(cells: u16, cell: CellId, slots: u32) -> StepCursor {
        let turns = |peer| {
            let wanting = SlotSet::new(if peer == cell.0 { 0 } else { slots });
            PeerTurns { wanting, next: 0 }
        };
        StepCursor { peers: (0..cells).map(turns).collect(), owed: false }
    }

    /// The connection at `slot` has a step to make toward the producer that
    /// `owes` names, if it names one.
    pub(super) fn want(&mut self, slot: u32, owes: Owes) {
        if let Some(peer) = owes.producer() {
            self.peers[usize::from(peer.0)].wanting.insert(slot);
            self.owed = true;
        }
    }

    /// A result from `peer` was read, so its step's credit is free again.
    pub(super) fn credit_returned(&mut self, peer: CellId) {
        // Canary: the credit owes no pass, so a step that found none waits
        // for the next one wanted.
        let owes_none = cfg!(inf_canary_reply_credit_owes_no_pass);
        if !self.peers[usize::from(peer.0)].wanting.is_empty() && !owes_none {
            self.owed = true;
        }
    }

    pub(super) fn owed(&self) -> bool {
        self.owed
    }

    /// Whether the pass is owed, for the pass that starts here: whatever
    /// bits it leaves wait for a credit, whose return owes the next one, so
    /// the cell may park over them.
    pub(super) fn begin(&mut self) -> bool {
        // Canary: the flag stands while a bit does, and the cell never parks.
        if cfg!(inf_canary_reply_pass_keeps_flag) {
            return self.owed;
        }
        core::mem::take(&mut self.owed)
    }

    /// The connection slot whose turn it is toward `peer`; the next turn is
    /// searched past it.
    pub(super) fn turn(&mut self, peer: CellId) -> Option<u32> {
        let turns = &mut self.peers[usize::from(peer.0)];
        // Canary: every search starts at the first slot.
        let next = if cfg!(inf_canary_reply_cursor_restarts) { 0 } else { turns.next };
        let slot = turns.wanting.at_or_after(next).or_else(|| turns.wanting.at_or_after(0))?;
        turns.next = slot + 1;
        Some(slot)
    }

    /// The connection at `slot` has no further step to make toward `peer`.
    pub(super) fn done(&mut self, peer: CellId, slot: u32) {
        self.peers[usize::from(peer.0)].wanting.remove(slot);
    }

    /// The bits' and the cursors' own allocations.
    #[cfg(test)]
    pub(super) fn bytes(&self) -> usize {
        let bits = |turns: &PeerTurns| turns.wanting.words.len() + turns.wanting.held.len();
        let bits: usize = self.peers.iter().map(bits).sum();
        size_of_val::<[PeerTurns]>(&self.peers) + bits * size_of::<u64>()
    }
}

#[cfg(test)]
#[path = "stream_cursor_tests.rs"]
mod stream_cursor_tests;
