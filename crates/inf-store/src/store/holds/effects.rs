//! The retained account's effect log: what
//! the cell's hold table did, one act an effect, in the model's effect
//! order, armed by the harness alone and drained by the plane at each
//! step's end. It exists under `test-support` only: without the
//! feature `retained!` expands to nothing, and `retained_cause!` and
//! `retained_key!` to their death alone, so no effect is built, no branch
//! compiled and no type of the log named.

#[cfg(feature = "test-support")]
pub use imp::{
    EffectKey, EffectLog, EffectOwner, FreedBody, RetainedEffect, RetainedRead, RetiredCause,
};

/// Pushes one effect into `$holds`'s log (a `CellHolds` or a `CellLend`)
/// when the harness armed it: one load and one branch unarmed, the effect
/// built only when armed.
#[cfg(feature = "test-support")]
macro_rules! retained {
    (lend $lend:expr, $effect:expr) => {
        if $lend.retained_log().armed() {
            let effect = $effect;
            $lend.retained_log().push(effect);
        }
    };
    ($holds:expr, $effect:expr) => {
        if $holds.effects.armed() {
            let effect = $effect;
            $holds.effects.push(effect);
        }
    };
}
#[cfg(not(feature = "test-support"))]
macro_rules! retained {
    (lend $lend:expr, $effect:expr) => {};
    ($holds:expr, $effect:expr) => {};
}
pub(crate) use retained;

/// The cause register's guard: `$death`, a death that moves an
/// expired- or evicted-key counter, retires under `$cause`, and the
/// register reads `Step` again after it.
#[cfg(feature = "test-support")]
macro_rules! retained_cause {
    ($lend:expr, $cause:ident, $death:expr) => {{
        $lend.retained_log().cause = $crate::store::RetiredCause::$cause;
        let death = $death;
        $lend.retained_log().cause = $crate::store::RetiredCause::Step;
        death
    }};
}
#[cfg(not(feature = "test-support"))]
macro_rules! retained_cause {
    ($lend:expr, $cause:ident, $death:expr) => {
        $death
    };
}
pub(crate) use retained_cause;

/// The death entry's key hash for the `Retired` its retirement pushes
/// (ADR-0229 A2): set at each choke point a retirement passes,
/// where the hash is in hand. Evaluated only when the log is armed.
#[cfg(feature = "test-support")]
macro_rules! retained_key {
    ($lend:expr, $hash:expr) => {
        if $lend.retained_log().armed() {
            let hash = $hash;
            $lend.retained_log().key_hash = hash;
        }
    };
}
#[cfg(not(feature = "test-support"))]
macro_rules! retained_key {
    ($lend:expr, $hash:expr) => {};
}
pub(crate) use retained_key;

/// The key hash a `Captured` books its version to (ADR-0229 A2), carried
/// by the body its open read, so each capture of a many-key open names its
/// own key. Without `test-support` it is empty: no hash is computed.
#[cfg(feature = "test-support")]
#[derive(Clone, Copy, Debug)]
pub(crate) struct LogKey(pub(crate) u64);
#[cfg(not(feature = "test-support"))]
#[derive(Clone, Copy, Debug)]
pub(crate) struct LogKey;

impl LogKey {
    /// A capture no key names: a test's hold taken by the act alone.
    #[cfg(all(test, feature = "test-support"))]
    pub(crate) const NONE: LogKey = LogKey(0);
    #[cfg(all(test, not(feature = "test-support")))]
    pub(crate) const NONE: LogKey = LogKey;
}

#[cfg(feature = "test-support")]
mod imp {
    use super::super::{Lent, VersionKey};
    use crate::store::{ArenaKind, EndCause, Refused, StreamKind};

    /// A version's identity as the log reports it: a [`VersionKey`]'s parts,
    /// plain, so the port keys its books by them.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
    pub struct EffectKey {
        pub store: Lent,
        pub instance: u64,
        pub arena: ArenaKind,
        pub addr: u64,
    }

    impl From<VersionKey> for EffectKey {
        fn from(key: VersionKey) -> EffectKey {
            EffectKey {
                store: key.store,
                instance: key.instance.get(),
                arena: key.arena,
                addr: key.addr,
            }
        }
    }

    /// An owner record's handle: its slot and generation. It names a stream
    /// from its `Opened` to the batch that holds its `Ended`.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
    pub struct EffectOwner {
        pub slot: u32,
        pub generation: u32,
    }

    impl EffectOwner {
        pub(crate) fn of(id: super::super::OwnerId) -> EffectOwner {
            EffectOwner { slot: id.index(), generation: id.generation() }
        }
    }

    /// A `Retired`'s cause, the register's.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum RetiredCause {
        Step,
        Expiry,
        Eviction,
    }

    /// What a `Freed` frees: a stored version, or a stream's own bytes.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum FreedBody {
        Version(EffectKey),
        Own(EffectOwner),
    }

    /// One act of the retained account, one kind of the model's each.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum RetainedEffect {
        /// `unlink`: a version leaves its key; `bytes` as its free releases
        /// them; `held` the answer; `key_hash` the death entry's key.
        Retired { version: EffectKey, bytes: u64, held: bool, cause: RetiredCause, key_hash: u64 },
        /// `free`: bytes freed, in the store instance `at`.
        Freed { body: FreedBody, at: u64 },
        /// `edit`: an unheld version rewritten in place to `bytes`;
        /// `key_hash` its key's, so a document's record rewritten beside its
        /// body's effect reads as that document's shell.
        Edited { version: EffectKey, bytes: u64, key_hash: u64 },
        /// `arena_drop`: a store instance's Held and Queued versions and the
        /// own bytes of every stream on it.
        StoreDropped { store: Lent, instance: u64 },
        /// `admit`: a stream opened on the lent store.
        Opened { owner: EffectOwner, kind: StreamKind, store: Lent, instance: u64 },
        /// `refuse`: what the refused open asked.
        Refused { clause: Refused, references: u32, own_bytes: u64 },
        /// `link`: the store's live version of a key the open captured;
        /// `key_hash` that key's, which the port books it to.
        Captured { owner: EffectOwner, version: EffectKey, key_hash: u64 },
        /// `alloc` of own bytes.
        OwnCharged { owner: EffectOwner, bytes: u64 },
        /// `return`: one hold record walked at a stream's end.
        Returned { owner: EffectOwner, version: EffectKey },
        /// `doom`: the reference clause's mark.
        Revoked { owner: EffectOwner },
        /// `end`: a stream's end, the cap that ended it or none.
        Ended { owner: EffectOwner, capped: Option<EndCause> },
        /// `ask`: a `Next` marked.
        Asked { owner: EffectOwner },
        /// `read`: a pull whose sources are whole.
        Pulled { owner: EffectOwner },
    }

    /// The cell's retained account read at a drain. S0 fills two of
    /// the model's five counts; kept, result and reserve read `None`.
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct RetainedRead {
        pub charge_bytes: u64,
        pub high_water_bytes: u64,
        pub cap_bytes: u64,
        /// The holder's count, in `REPLY_HOLD_REFERENCE_BYTES` units.
        pub references: u32,
        pub holds_live: u32,
        pub held: u32,
        pub queued: u32,
        /// The Queued versions in their order, oldest first.
        pub queue: Vec<FreedBody>,
        pub stall_ms: u64,
        pub releases_per_turn: u32,
        /// The keyspace's fold: `evicted_keys`, and `expired_lazy` +
        /// `expired_active`.
        pub evicted_keys: u64,
        pub expired_keys: u64,
        /// The most effects one step pushed (`retained_log_high_water`).
        pub log_high_water: u64,
        /// The cell's clock at the drain, milliseconds.
        pub now_ms: u64,
        pub kept_bytes: Option<u64>,
        pub result_bytes: Option<u64>,
        pub reserve_bytes: Option<u64>,
    }

    /// The log: reserved once to the bound the harness arms it with, never
    /// grown; full is a stop. It carries the cause register.
    #[derive(Debug)]
    pub struct EffectLog {
        armed: bool,
        bound: usize,
        effects: Vec<RetainedEffect>,
        high_water: usize,
        pub(crate) cause: RetiredCause,
        pub(crate) key_hash: u64,
        /// The cap whose end `end_stream` is running: `end_capped`'s.
        pub(crate) capped: Option<EndCause>,
        pub(crate) read: RetainedRead,
    }

    impl EffectLog {
        pub(crate) fn new() -> EffectLog {
            EffectLog {
                armed: false,
                bound: 0,
                effects: Vec::new(),
                high_water: 0,
                cause: RetiredCause::Step,
                key_hash: 0,
                capped: None,
                read: RetainedRead::default(),
            }
        }

        /// Arms the log at `bound` effects a step; the read's queue is
        /// reserved to `queue` versions, the table's R.
        pub(crate) fn arm(&mut self, bound: usize, queue: usize) {
            assert!(!self.armed, "a retained effect log is armed once");
            self.effects.reserve_exact(bound);
            self.read.queue.reserve_exact(queue);
            self.bound = bound;
            self.armed = true;
        }

        #[inline]
        pub(crate) fn armed(&self) -> bool {
            self.armed
        }

        /// One effect in: a full log stops the cell, never drops.
        pub(crate) fn push(&mut self, effect: RetainedEffect) {
            assert!(
                self.effects.len() < self.bound,
                "the retained effect log is full: {} effects in one step, the first {:?}",
                self.bound,
                self.effects.first(),
            );
            self.effects.push(effect);
            self.high_water = self.high_water.max(self.effects.len());
        }

        pub(crate) fn batch(&self) -> &[RetainedEffect] {
            &self.effects
        }

        pub(crate) fn clear(&mut self) {
            self.effects.clear();
        }

        pub(crate) fn high_water(&self) -> usize {
            self.high_water
        }
    }
}
