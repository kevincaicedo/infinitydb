//! A connection's subscriptions (ADR-0248 D8): its channels and its patterns, each an ordered set
//! of names with their standing, under one byte account. The maps are private to this file, so a
//! name is found, gained and ended in O(log S), the one walk of a set is metered under test, and
//! nothing outside copies one.

use std::collections::BTreeMap;

use inf_wire::{Domain, Refusal};

use super::SubKind;
use crate::limits::CONN_SUBSCRIPTION_BYTES_MAX;

// The bytes below are `pubsub_cost_tests::the_charge_covers_what_a_node_holds`' readings of a
// counting allocator, of names subscribed in ascending order, which leaves a tree's nodes half
// full, and in shuffled order, which leaves them two-thirds full. A name's text is beside them, at
// each copy the `chunk` its allocation takes, so a length that rounds up is charged what it holds.

/// Heap bytes of a name in its connection's set beside its text, within 10 % in either order.
const HELD_NAME_OVERHEAD: usize = 30;
/// What the charge takes for a name's two copies on its subscriber's cell, the connection's and the
/// cell's list's, beside their text: the higher reading, rounded up.
const NEAR_COPIES_OVERHEAD: u64 = 158;
/// The same for one cell's entry of the routing index, beside its text and its count a cell.
const INDEX_ENTRY_OVERHEAD: u64 = 96;

/// What an allocation of `length` bytes takes of the heap: a header of 8 bytes and granules of 16,
/// 32 bytes at least. The empty name allocates nothing.
fn chunk(length: usize) -> u64 {
    match length {
        0 => 0,
        _ => (length as u64 + 8).next_multiple_of(16).max(32),
    }
}

/// Where a name of a connection stands: the lists hold its confirmed names, the reserved sets the
/// others (ADR-0248 D1).
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(crate) enum Standing {
    /// Between its subscription's dispatch and its confirm step.
    Reserved,
    Confirmed,
}

/// One kind's names of a connection, ordered by their bytes.
#[derive(Debug, Default)]
pub(crate) struct NameSet {
    names: BTreeMap<Box<[u8]>, Standing>,
}

impl NameSet {
    pub(crate) fn len(&self) -> usize {
        self.names.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.names.is_empty()
    }

    /// Whether `name` is held, reserved or confirmed.
    pub(crate) fn holds(&self, name: &[u8]) -> bool {
        self.look_up(name);
        self.names.contains_key(name)
    }

    /// The first `count` names in order, each with its standing: the set's one walk.
    pub(crate) fn first(&self, count: usize) -> impl Iterator<Item = (&[u8], Standing)> {
        self.names.iter().take(count).map(|(name, standing)| {
            meter::entry();
            (&name[..], *standing)
        })
    }

    /// Whether `name` was gained: `false` where it was held, its standing unmoved.
    fn gain(&mut self, name: &[u8], standing: Standing) -> bool {
        self.look_up(name);
        let before = self.names.len();
        self.names.entry(Box::from(name)).or_insert(standing);
        self.names.len() > before
    }

    fn end(&mut self, name: &[u8]) -> Option<Box<[u8]>> {
        self.look_up(name);
        self.names.remove_entry(name).map(|(name, _)| name)
    }

    fn end_first(&mut self) -> Option<Box<[u8]>> {
        let (name, _) = self.names.pop_first()?;
        meter::entry();
        Some(name)
    }

    /// One descent of the map, which its caller makes.
    fn look_up(&self, name: &[u8]) {
        meter::lookup();
        // Canary: a lookup walks to its name.
        if cfg!(inf_canary_subs_scan) {
            core::hint::black_box(self.first(self.len()).find(|(held, _)| *held >= name));
        }
    }

    /// The chunks of the names, read off them: a debug build's check, which no meter counts.
    #[cfg(debug_assertions)]
    fn recounted_bytes(&self) -> u64 {
        self.names.keys().map(|name| chunk(name.len())).sum()
    }
}

/// A connection's subscriptions: `None` until it holds a name and once it holds none again, so a
/// context built for one command, an apply's among them, makes and drops nothing. No `Clone`: a
/// command that runs under the connection's context borrows the set whole.
#[derive(Debug, Default)]
pub struct Subscriptions {
    held: Option<Box<Sets>>,
}

/// The two sets of a connection that holds a name, and the chunks of each one's names, kept.
#[derive(Debug, Default)]
struct Sets {
    channels: NameSet,
    patterns: NameSet,
    channel_bytes: u32,
    pattern_bytes: u32,
}

/// What a connection that holds no name reads.
static NO_NAMES: Sets = Sets {
    channels: NameSet { names: BTreeMap::new() },
    patterns: NameSet { names: BTreeMap::new() },
    channel_bytes: 0,
    pattern_bytes: 0,
};

impl Sets {
    fn len(&self) -> usize {
        self.channels.len() + self.patterns.len()
    }

    fn parts(&mut self, kind: SubKind) -> (&mut NameSet, &mut u32) {
        match kind {
            SubKind::Channel => (&mut self.channels, &mut self.channel_bytes),
            SubKind::Pattern => (&mut self.patterns, &mut self.pattern_bytes),
        }
    }
}

/// A command's names, their charge within the bound (ADR-0248 D8): the one way to gain one.
#[derive(Debug)]
#[must_use = "an admitted command's names are gained"]
pub(crate) struct Admitted<'n> {
    kind: SubKind,
    names: &'n [&'n [u8]],
}

impl<'n> Admitted<'n> {
    pub(crate) fn kind(&self) -> SubKind {
        self.kind
    }

    /// The names not gained yet, in the command's order.
    pub(crate) fn names(&self) -> &'n [&'n [u8]] {
        self.names
    }

    /// The first `count` names, a window's, gained as the command was admitted: whole. Between two
    /// windows its connection gains no other name, since its pump runs nothing else.
    pub(crate) fn take_first(&mut self, count: usize) -> Admitted<'n> {
        let (first, rest) = self.names.split_at(count);
        self.names = rest;
        Admitted { kind: self.kind, names: first }
    }
}

impl Subscriptions {
    /// The names held, of both kinds: what a confirmation counts.
    pub(crate) fn len(&self) -> usize {
        self.held.as_deref().map_or(0, Sets::len)
    }

    /// Whether the connection subscribes to nothing.
    pub(crate) fn is_empty(&self) -> bool {
        self.held.is_none()
    }

    pub(crate) fn names(&self, kind: SubKind) -> &NameSet {
        let sets = self.sets();
        match kind {
            SubKind::Channel => &sets.channels,
            SubKind::Pattern => &sets.patterns,
        }
    }

    fn sets(&self) -> &Sets {
        self.held.as_deref().unwrap_or(&NO_NAMES)
    }

    /// Frees the sets where the last name has ended.
    fn free_empty(&mut self) {
        self.held = self.held.take().filter(|sets| sets.len() > 0);
    }

    /// The sets' heap bytes, an estimate over kept numbers: MAINTAIN reads it of every connection
    /// each iteration, so it reads no name.
    pub(crate) fn own_bytes(&self) -> usize {
        let Some(sets) = self.held.as_deref() else { return 0 };
        // Canary: the names are summed.
        if cfg!(inf_canary_subs_sweep_sums) {
            for set in [&sets.channels, &sets.patterns] {
                core::hint::black_box(
                    set.first(set.len()).map(|(name, _)| name.len()).sum::<usize>(),
                );
            }
        }
        let texts = sets.channel_bytes as usize + sets.pattern_bytes as usize;
        chunk(size_of::<Sets>()) as usize + texts + sets.len() * HELD_NAME_OVERHEAD
    }

    /// What the held names are charged for on a node of `cells`.
    fn account(&self, cells: u16) -> u64 {
        let sets = self.sets();
        let kept = [
            (SubKind::Channel, sets.channels.len(), sets.channel_bytes),
            (SubKind::Pattern, sets.patterns.len(), sets.pattern_bytes),
        ];
        let charged = |(kind, count, bytes)| charge(kind, count as u64, u64::from(bytes), cells);
        kept.into_iter().map(charged).sum()
    }

    /// Whether the connection may gain a command's `names` within `CONN_SUBSCRIPTION_BYTES_MAX`, on
    /// a node of `cells`: all of them or, refused, none. The names held already are looked up, and
    /// left out of the charge, only where the whole command's would pass the bound; one repeated in
    /// the command is charged at each repeat, so a refusal can come early by them, never late.
    pub(crate) fn admits<'n>(
        &self,
        kind: SubKind,
        names: &'n [&'n [u8]],
        cells: u16,
    ) -> Result<Admitted<'n>, Refusal> {
        let room = bound().saturating_sub(self.account(cells));
        let fits = |(count, bytes)| charge(kind, count, bytes, cells) <= room;
        let held = self.names(kind);
        if fits(tally(names.iter().copied()))
            || fits(tally(names.iter().copied().filter(|name| !held.holds(name))))
            // Canary: no bound.
            || cfg!(inf_canary_subs_unbounded)
        {
            return Ok(Admitted { kind, names });
        }
        Err(Refusal::LimitReached(Domain::Subscription))
    }

    /// Gains the admitted names in the command's order. `each` reads a name, whether it is new, and
    /// the names then held.
    pub(crate) fn gain(
        &mut self,
        admitted: Admitted<'_>,
        standing: Standing,
        mut each: impl FnMut(&[u8], bool, usize),
    ) {
        let Admitted { kind, names } = admitted;
        for &name in names {
            let sets = &mut **self.held.get_or_insert_default();
            let (set, bytes) = sets.parts(kind);
            let gained = set.gain(name, standing);
            if gained {
                // Admitted: the sum stays below the bound, a `u32` that charges each byte thrice.
                *bytes += chunk(name.len()) as u32;
            }
            each(name, gained, sets.len());
        }
        self.assert_account();
    }

    /// The confirm step of a reserved name.
    pub(crate) fn confirm(&mut self, kind: SubKind, name: &[u8]) {
        let set = self.held.as_deref_mut().map(|sets| sets.parts(kind).0);
        let standing = set.and_then(|set| {
            set.look_up(name);
            set.names.get_mut(name)
        });
        debug_assert_eq!(standing.as_deref(), Some(&Standing::Reserved), "a name confirms once");
        if let Some(standing) = standing {
            *standing = Standing::Confirmed;
        }
    }

    /// Ends one subscription: the name, `None` where it is not held.
    pub(crate) fn end(&mut self, kind: SubKind, name: &[u8]) -> Option<Vec<u8>> {
        let (set, bytes) = self.held.as_deref_mut()?.parts(kind);
        let name = ended(set.end(name)?, bytes);
        self.free_empty();
        Some(name)
    }

    /// Ends the first names of `kinds`, each kind's in name order and `count` of them together at
    /// most: a step of a close, or a bare form's. `each` reads a name and the names then held.
    pub(crate) fn end_first(
        &mut self,
        kinds: &[SubKind],
        count: usize,
        mut each: impl FnMut(SubKind, Vec<u8>, usize),
    ) {
        // Canary: a step takes every name.
        let mut room = if cfg!(inf_canary_subs_slice_whole) { usize::MAX } else { count };
        let Some(sets) = self.held.as_deref_mut() else { return };
        for &kind in kinds {
            while room > 0 {
                let (set, bytes) = sets.parts(kind);
                let Some(name) = set.end_first() else { break };
                let name = ended(name, bytes);
                each(kind, name, sets.len());
                room -= 1;
            }
        }
        self.free_empty();
        self.assert_account();
    }

    /// The kept bytes are the names', and the sets stand for a name, read at the end of each
    /// command that moves them.
    pub(crate) fn assert_account(&self) {
        #[cfg(debug_assertions)]
        if let Some(sets) = self.held.as_deref() {
            debug_assert!(sets.len() > 0, "a connection that holds no name keeps no sets");
            for (set, bytes) in
                [(&sets.channels, sets.channel_bytes), (&sets.patterns, sets.pattern_bytes)]
            {
                debug_assert_eq!(
                    set.recounted_bytes(),
                    u64::from(bytes),
                    "the kept bytes are the names'"
                );
            }
        }
    }

    /// Holds `name` confirmed, as a command does.
    #[cfg(test)]
    pub(crate) fn hold_for_test(&mut self, kind: SubKind, name: &[u8]) {
        let (set, bytes) = self.held.get_or_insert_default().parts(kind);
        if set.gain(name, Standing::Confirmed) {
            *bytes += chunk(name.len()) as u32;
        }
    }

    /// Canary: the set copied, name by name.
    #[cfg(inf_canary_subs_mirror_copies)]
    pub(crate) fn copied(&self) -> Subscriptions {
        let copied = |set: &NameSet| NameSet {
            names: set
                .first(set.len())
                .map(|(name, standing)| (Box::from(name), standing))
                .collect(),
        };
        let sets = self.held.as_deref().map(|sets| Sets {
            channels: copied(&sets.channels),
            patterns: copied(&sets.patterns),
            channel_bytes: sets.channel_bytes,
            pattern_bytes: sets.pattern_bytes,
        });
        Subscriptions { held: sets.map(Box::new) }
    }

    /// Canary: the sets of a context that holds no name.
    #[cfg(inf_canary_apply_subscriptions_kept)]
    pub(crate) fn boxed_empty() -> Subscriptions {
        Subscriptions { held: Some(Box::default()) }
    }
}

/// An ended name, its bytes out of its set's sum.
fn ended(name: Box<[u8]>, bytes: &mut u32) -> Vec<u8> {
    let held = chunk(name.len()) as u32;
    debug_assert!(held <= *bytes, "a held name's bytes are in the sum");
    *bytes = bytes.saturating_sub(held);
    name.into_vec()
}

/// How many `names` there are, and their chunks together.
fn tally<'n>(names: impl Iterator<Item = &'n [u8]>) -> (u64, u64) {
    names.fold((0, 0), |(count, bytes), name| (count + 1, bytes + chunk(name.len())))
}

/// The bytes a node of `cells` holds for `count` names of one connection, their chunks `bytes`
/// together (ADR-0248 D8): the connection's copy and its cell's list's, then the routing index's, a
/// channel's at its owner and a pattern's on every cell. A name others hold too is charged whole
/// to each. A command's bytes are below 2^40 and the cells below 2^16, so no product wraps.
fn charge(kind: SubKind, count: u64, bytes: u64, cells: u16) -> u64 {
    let near = 2 * bytes + count * NEAR_COPIES_OVERHEAD;
    let entry = bytes + count * (INDEX_ENTRY_OVERHEAD + chunk(4 * usize::from(cells)));
    match kind {
        SubKind::Channel => near + entry,
        SubKind::Pattern => near + u64::from(cells) * entry,
    }
}

/// `CONN_SUBSCRIPTION_BYTES_MAX`, or what a test on this thread lowered it to.
fn bound() -> u64 {
    #[cfg(test)]
    if let Some(lowered) = meter::LOWERED.get() {
        return lowered;
    }
    u64::from(CONN_SUBSCRIPTION_BYTES_MAX)
}

/// A test's meter of what the sets of its thread's connections were read for, and its lowered
/// bound: nothing in any other build. Beside the sets and not in them, so a connection keeps its
/// size and the reads outlive it.
mod meter {
    #[cfg(test)]
    use core::cell::Cell;

    #[cfg(test)]
    thread_local! {
        static READS: Cell<super::SetReads> =
            const { Cell::new(super::SetReads { lookups: 0, entries: 0 }) };
        pub(super) static LOWERED: Cell<Option<u64>> = const { Cell::new(None) };
    }

    /// One name looked up.
    pub(super) fn lookup() {
        #[cfg(test)]
        READS.set(super::SetReads { lookups: READS.get().lookups + 1, ..READS.get() });
    }

    /// One entry a walk yielded.
    pub(super) fn entry() {
        #[cfg(test)]
        READS.set(super::SetReads { entries: READS.get().entries + 1, ..READS.get() });
    }

    #[cfg(test)]
    pub(super) fn take() -> super::SetReads {
        READS.take()
    }
}

/// What a test's meter read of the sets: names looked up, and entries walked.
#[cfg(test)]
#[derive(Copy, Clone, PartialEq, Eq, Debug, Default)]
pub(crate) struct SetReads {
    pub(crate) lookups: usize,
    pub(crate) entries: usize,
}

#[cfg(test)]
impl SetReads {
    /// This thread's reads since the last call.
    pub(crate) fn take() -> SetReads {
        meter::take()
    }
}

/// Lowers this thread's bound to `bytes`; `None` puts the shipped one back.
#[cfg(test)]
pub(crate) fn lower_bound_for_test(bytes: Option<u64>) {
    meter::LOWERED.set(bytes);
}

/// The charge of one name `length` bytes long.
#[cfg(test)]
pub(crate) fn charge_for_test(kind: SubKind, length: usize, cells: u16) -> u64 {
    charge(kind, 1, chunk(length), cells)
}
