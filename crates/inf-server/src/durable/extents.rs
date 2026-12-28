//! A cell's extents in the making, and the syncs of the directories that name
//! them (ADR-0261 D4, D5): sixteen units and one state a grant position, both
//! the durable cell's, so its stop reads them.
//!
//! No count bounds the driver's operations: a unit has at most one out and a
//! directory at most one sync, each by the state it is in.
//!
//! **The attach (ADR-0255 D7).** A namespace's directory is made where its owner
//! is attached, `ns-N` in the shard's and `cold` in `ns-N`, and three syncs are
//! owed for it, one at a time: the shard's directory, `ns-N`, `cold/`. The first
//! two are asked once a life. Until they ended, a power cut may take the whole
//! directory, so nothing that names a file under it is made durable: no frame
//! that may name an extent is sealed ([`Extents::names_awaited`]), and no
//! checkpoint's unit, which lists the tier files, is staged
//! ([`Extents::names_owed`]).

use core::mem;

use inf_foundation::DirFd;
use inf_foundation::grants::{GrantPos, POSITIONS};
use inf_log::NsId;
use inf_log::blob::{ExtentPlan, UnitDefect, UnitEffect, UnitState, UnitStep};
use inf_log::fs::{SegmentDir, SegmentFile};
use inf_log::limits::EXTENT_SEAL_WINDOW_ENTRIES;
use inf_runtime::{CompletionToken, IoOp, TokenClass};

use crate::tier_cell::LifetimeHold;

/// The cell's units.
const UNITS: usize = EXTENT_SEAL_WINDOW_ENTRIES as usize;

/// One unit's place: its state, and the count of its uses, a token's
/// generation. It is used again only once its last operation was reaped.
struct Unit {
    uses: u32,
    state: UnitState,
}

/// The cell's units, numbered 0 to 15: a token's slot.
pub(crate) struct BlobUnits {
    units: [Unit; UNITS],
}

/// How an operation of a unit ended.
#[cfg_attr(not(test), expect(dead_code, reason = "the extent path pushes none yet"))]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum UnitEvent {
    Opened {
        fd: std::os::fd::RawFd,
    },
    CreateFailed,
    Write(Result<(), ()>),
    Barrier(Result<(), ()>),
    /// The close, whatever it answered.
    Closed,
}

impl BlobUnits {
    fn new() -> BlobUnits {
        BlobUnits { units: core::array::from_fn(|_| Unit { uses: 0, state: UnitState::Free }) }
    }

    /// Takes a free unit for `extent`: its create's token, `None` with none
    /// free.
    #[cfg_attr(not(test), expect(dead_code, reason = "the extent path takes none yet"))]
    pub(crate) fn open(&mut self, extent: ExtentPlan) -> Option<CompletionToken> {
        let at = self.units.iter().position(|unit| unit.state == UnitState::Free)?;
        let unit = &mut self.units[at];
        unit.uses = unit.uses.wrapping_add(1);
        unit.state = UnitState::Opening(extent);
        Some(CompletionToken::new(TokenClass::TierCreate, at as u32, unit.uses))
    }

    /// An operation of the unit `token` names ended: what the unit asks next.
    ///
    /// # Errors
    /// No unit has it out: a token of another use, or of no operation of this
    /// one. Past it the completion would end another extent's.
    #[cfg_attr(not(test), expect(dead_code, reason = "the extent path pushes none yet"))]
    pub(crate) fn ended(
        &mut self,
        token: CompletionToken,
        event: UnitEvent,
    ) -> Result<UnitEffect, UnitDefect> {
        const STALE: UnitDefect =
            UnitDefect { event: "an operation's end", state: "another use's, or none" };
        let unit = self.units.get_mut(token.slot() as usize).ok_or(STALE)?;
        if unit.uses != token.generation() {
            return Err(STALE);
        }
        let state = mem::replace(&mut unit.state, UnitState::Free);
        let (next, effect) = step(state, event)?;
        unit.state = next;
        Ok(effect)
    }

    /// A sync of `ns`'s directory is pushed: the units whose descriptor came are
    /// marked, and the mark is the sync's to land.
    fn sync_pushed(&mut self, ns: NsId) -> Covered {
        self.each_of(ns, |state| (state.sync_pushed(), UnitEffect::Nothing));
        Covered { ns }
    }

    /// That sync ended well.
    fn sync_landed(&mut self, covered: Covered) {
        self.each_of(covered.ns, UnitState::sync_landed);
    }

    /// Steps every unit of `ns`.
    fn each_of(&mut self, ns: NsId, step: impl Fn(UnitState) -> (UnitState, UnitEffect)) {
        for unit in self.units.iter_mut().filter(|unit| unit.state.ns() == Some(ns)) {
            let (next, effect) = step(mem::replace(&mut unit.state, UnitState::Free));
            unit.state = next;
            debug_assert_eq!(effect, UnitEffect::Nothing, "no unit is taken yet");
        }
    }

    /// Units that are not free.
    fn out(&self) -> u32 {
        self.units.iter().map(|unit| u32::from(unit.state != UnitState::Free)).sum()
    }
}

/// One unit's step by what ended.
fn step(state: UnitState, event: UnitEvent) -> UnitStep {
    match event {
        UnitEvent::Opened { fd } => state.opened(fd),
        UnitEvent::CreateFailed => state.create_failed(),
        UnitEvent::Write(ended) => state.write_ended(ended),
        UnitEvent::Barrier(ended) => state.barrier_ended(ended),
        UnitEvent::Closed => state.close_ended(),
    }
}

/// The marks a sync in flight will make durable: the units of `ns` whose
/// descriptor came before its push. Made at the push, spent at the sync's end.
#[derive(Debug)]
struct Covered {
    ns: NsId,
}

/// A namespace's hold for the syncs of its directory (ADR-0261 D4): its
/// position is given to nobody while one is owed or in the driver, and `cold`'s
/// descriptor, which its owner keeps, stays open under it.
pub(crate) struct DirSyncOut {
    pub(crate) ns: NsId,
    pub(crate) cold: Option<DirFd>,
    #[allow(dead_code, reason = "held for its drop")]
    pub(crate) hold: LifetimeHold,
}

/// Which of the attach's directories is synced next, with the handles the later
/// ones need: each closes once its own sync ended.
enum Step<File> {
    /// The shard's directory, which names `ns-N`.
    Shard { shard: SegmentDir<File>, ns: SegmentDir<File> },
    /// `ns-N`, which names `cold`.
    Namespace { ns: SegmentDir<File> },
    /// `cold/`, which names the extents.
    Cold,
}

/// One directory sync that is owed or out.
struct DirSync<File> {
    step: Step<File>,
    out: DirSyncOut,
}

impl<File: SegmentFile> DirSync<File> {
    /// The directory the sync is of.
    fn dir(&self) -> DirFd {
        let fd = match &self.step {
            Step::Shard { shard, .. } => shard.dir_fd(),
            Step::Namespace { ns } => ns.dir_fd(),
            Step::Cold => self.out.cold,
        };
        fd.expect("the plane's handles have fds")
    }

    /// Whether the directory `cold/` itself may still be lost to a power cut.
    fn owes_names(&self) -> bool {
        match self.step {
            Step::Shard { .. } | Step::Namespace { .. } => true,
            Step::Cold => false,
        }
    }

    /// What the attach owes once this one ended.
    fn next(self) -> Option<DirSync<File>> {
        let DirSync { step, out } = self;
        let step = match step {
            Step::Shard { shard: _synced, ns } => Step::Namespace { ns },
            Step::Namespace { ns: _synced } => Step::Cold,
            Step::Cold => return None,
        };
        Some(DirSync { step, out })
    }
}

/// One namespace's directory, by its grant position (ADR-0261 D4).
enum DirState<File> {
    /// No sync is out; one may be owed.
    Idle(Option<DirSync<File>>),
    /// One is, with the marks it lands: `cold/`'s own sync alone names an
    /// extent, and the other two have none.
    Syncing(DirSync<File>, Option<Covered>),
}

struct NsDir<File> {
    /// The count of this position's syncs: a token's generation.
    syncs: u32,
    state: DirState<File>,
}

/// The directories an attach opened, their syncs owed.
pub(crate) struct Attached<File> {
    pub(crate) pos: GrantPos,
    pub(crate) shard: SegmentDir<File>,
    pub(crate) ns: SegmentDir<File>,
    pub(crate) out: DirSyncOut,
}

/// The cell's extents and its namespaces' directories.
pub(crate) struct Extents<File> {
    units: BlobUnits,
    dirs: [NsDir<File>; POSITIONS],
    /// The positions that owe a sync, bit `p` for position `p`.
    owed: u64,
    /// The positions whose directory a power cut may still take: neither of its
    /// own two names is durable before the attach's second sync ended.
    unnamed: u64,
    /// Those of them with an extent made under it.
    awaited: u64,
}

impl<File: SegmentFile> Extents<File> {
    pub(crate) fn new() -> Extents<File> {
        let dirs = core::array::from_fn(|_| NsDir { syncs: 0, state: DirState::Idle(None) });
        Extents { units: BlobUnits::new(), dirs, owed: 0, unnamed: 0, awaited: 0 }
    }

    /// A namespace is attached: its three syncs are owed from here.
    pub(crate) fn attach(&mut self, dirs: Attached<File>) {
        let Attached { pos, shard, ns, out } = dirs;
        let state = &mut self.dirs[pos.index()].state;
        assert!(
            matches!(state, DirState::Idle(None)),
            "attach-over-a-sync: a grant position given out with a directory's sync owed"
        );
        // Canary: the names of `ns-N` and `cold` are left to the kernel.
        let step = if cfg!(inf_canary_attach_names_unsynced) {
            Step::Cold
        } else {
            Step::Shard { shard, ns }
        };
        let sync = DirSync { step, out };
        self.unnamed |= u64::from(sync.owes_names()) << pos.index();
        *state = DirState::Idle(Some(sync));
        self.owed |= 1 << pos.index();
    }

    /// Pushes each sync that is owed, one a directory.
    pub(crate) fn issue(&mut self, mut push: impl FnMut(IoOp)) {
        while self.owed != 0 {
            let at = self.owed.trailing_zeros() as usize;
            self.owed &= !(1 << at);
            let dir = &mut self.dirs[at];
            match mem::replace(&mut dir.state, DirState::Idle(None)) {
                DirState::Idle(Some(sync)) => {
                    dir.syncs = dir.syncs.wrapping_add(1);
                    let token = CompletionToken::new(TokenClass::DirSync, at as u32, dir.syncs);
                    push(IoOp::DirSync { fd: sync.dir(), token });
                    // Canary: a directory's sync beside its own.
                    #[cfg(inf_canary_dir_sync_twice)]
                    push(IoOp::DirSync { fd: sync.dir(), token });
                    let covered = match sync.step {
                        Step::Shard { .. } | Step::Namespace { .. } => None,
                        Step::Cold => Some(self.units.sync_pushed(sync.out.ns)),
                    };
                    dir.state = DirState::Syncing(sync, covered);
                }
                other @ (DirState::Idle(None) | DirState::Syncing(..)) => {
                    debug_assert!(false, "a position owes a sync by its state");
                    dir.state = other;
                }
            }
        }
    }

    /// The directory's sync `token` names ended well: the next is owed.
    pub(crate) fn synced(&mut self, token: CompletionToken) {
        let at = token.slot() as usize;
        let dir = &mut self.dirs[at];
        assert!(dir.syncs == token.generation(), "a directory's sync of another generation ended");
        let DirState::Syncing(sync, covered) = mem::replace(&mut dir.state, DirState::Idle(None))
        else {
            unreachable!("a directory's sync ended with none out");
        };
        if let Some(covered) = covered {
            self.units.sync_landed(covered);
        }
        let next = sync.next();
        if !next.as_ref().is_some_and(DirSync::owes_names) {
            self.unnamed &= !(1 << at);
            self.awaited &= self.unnamed;
        }
        self.owed |= u64::from(next.is_some()) << at;
        dir.state = DirState::Idle(next);
    }

    /// An extent was made under `pos`'s directory, its record to be staged.
    pub(crate) fn note_extent(&mut self, pos: GrantPos) {
        self.awaited |= self.unnamed & (1 << pos.index());
    }

    /// Whether the staged frame may name an extent whose directory a power cut
    /// may take: it is not sealed until the syncs ended.
    pub(crate) fn names_awaited(&self) -> bool {
        self.awaited != 0
    }

    /// Whether a power cut may take the directory of any namespace attached
    /// here, with every tier file in it: a checkpoint's unit lists those files
    /// and is not staged until the syncs ended.
    pub(crate) fn names_owed(&self) -> bool {
        // Canary: a unit is staged over directories a cut may take.
        self.unnamed != 0 && !cfg!(inf_canary_unit_before_attach_syncs)
    }

    /// Units not free, and directories with a sync owed or in the driver.
    pub(crate) fn out(&self) -> (u32, u32) {
        let syncing = self.dirs.iter().filter(|dir| !matches!(dir.state, DirState::Idle(None)));
        (self.units.out(), syncing.count() as u32)
    }
}

#[cfg(test)]
#[path = "extents_tests.rs"]
mod extents_tests;
