//! The directories' syncs and the units' marks, driven by hand: what is pushed,
//! in what order, and what each end releases.

use std::path::Path;
use std::rc::Rc;

use inf_foundation::grants::{DirectoryPayload, GrantDirectory};
use inf_log::blob::{Batch, ExtentId, Name, Unnamed};
use inf_log::fs::SegmentFs;
use inf_log::fs::sim::SimDisk;

use super::*;

type SimFile = <SimDisk as SegmentFs>::File;

const NS: NsId = NsId(7);

/// A disk with one namespace's directories, and its owner's token.
struct Rig {
    disk: SimDisk,
    extents: Extents<SimFile>,
    owner: Rc<()>,
    cold: DirFd,
    _cold: SegmentDir<SimFile>,
    pos: GrantPos,
}

impl Rig {
    fn new() -> Rig {
        let disk = SimDisk::new();
        disk.create_dir_all(Path::new("shard-0/ns-7/cold")).expect("made");
        let held = disk.open_dir(Path::new("shard-0/ns-7/cold")).expect("opens");
        let cold = held.dir_fd().expect("a simulated descriptor");
        let (_, writer) = GrantDirectory::new(DirectoryPayload::try_new().expect("allocates"));
        let pos = writer.positions().nth(5).expect("sixty-four positions");
        Rig { disk, extents: Extents::new(), owner: Rc::new(()), cold, _cold: held, pos }
    }

    fn attach(&mut self) {
        let open = |dir: &str| self.disk.open_dir(Path::new(dir)).expect("opens");
        let hold = LifetimeHold::of(&self.owner);
        let out = DirSyncOut { ns: NS, cold: Some(self.cold), hold };
        let (shard, ns) = (open("shard-0"), open("shard-0/ns-7"));
        self.extents.attach(Attached { pos: self.pos, shard, ns, out });
    }

    fn issued(&mut self) -> Vec<(DirFd, CompletionToken)> {
        let mut pushed = Vec::new();
        self.extents.issue(|op| match op {
            IoOp::DirSync { fd, token } => pushed.push((fd, token)),
            other => panic!("a directory's sync alone is pushed: {other:?}"),
        });
        pushed
    }

    fn held(&self) -> bool {
        Rc::strong_count(&self.owner) > 1
    }
}

/// The shard's directory, `ns-N`, `cold/`: one at a time, each of the next
/// generation, the namespace held from the attach to the third one's end.
#[test]
fn an_attach_syncs_three_directories_one_at_a_time_and_holds_its_namespace() {
    let mut rig = Rig::new();
    rig.attach();
    assert!(rig.held(), "held while the first is owed");
    let mut fds = Vec::new();
    for turn in 1..=3u32 {
        assert_eq!(rig.extents.out(), (0, 1), "a sync owed holds a stop as one pushed does");
        let pushed = rig.issued();
        let [(fd, token)] = pushed[..] else { panic!("one sync a turn: {pushed:?}") };
        assert_eq!(token.class(), TokenClass::DirSync);
        assert_eq!((token.slot() as usize, token.generation()), (rig.pos.index(), turn));
        assert!(rig.issued().is_empty(), "one sync of a directory at a time");
        assert_eq!(rig.extents.out(), (0, 1));
        assert!(rig.held());
        fds.push(fd);
        rig.extents.synced(token);
    }
    assert_eq!(fds[2], rig.cold, "the last is of cold/ itself");
    assert_ne!(fds[0], fds[1]);
    assert!(rig.issued().is_empty(), "three, and no more");
    assert_eq!(rig.extents.out(), (0, 0));
    assert!(!rig.held(), "the third one's end gives the namespace back");
}

/// A frame waits for the two names above the extent, from the extent's making
/// to the second sync's end; `cold/`'s own sync is none of them, for the
/// extent's making syncs that directory itself.
#[test]
fn a_frame_that_may_name_an_extent_waits_for_its_directorys_own_names() {
    let mut rig = Rig::new();
    rig.attach();
    assert!(!rig.extents.names_awaited(), "no extent was made");
    rig.extents.note_extent(rig.pos);
    for awaited in [true, false, false] {
        let (_, token) = rig.issued()[0];
        rig.extents.note_extent(rig.pos);
        rig.extents.synced(token);
        assert_eq!(rig.extents.names_awaited(), awaited, "after sync {}", token.generation());
    }
    rig.extents.note_extent(rig.pos);
    assert!(!rig.extents.names_awaited(), "its names are durable for the owner's life");
}

/// A sync covers the units whose descriptor came before its push, and no other.
#[test]
fn a_directorys_sync_names_the_units_opened_before_its_push() {
    let mut rig = Rig::new();
    let units = &mut rig.extents.units;
    let plan = |id| ExtentPlan::new(NS, ExtentId(id), 100).expect("legal");
    let before = units.open(plan(1)).expect("a free unit");
    let after = units.open(plan(2)).expect("a free unit");
    let other = ExtentPlan::new(NsId(8), ExtentId(1), 100).expect("legal");
    let elsewhere = units.open(other).expect("a free unit");
    let opened = |units: &mut BlobUnits, token| {
        units.ended(token, UnitEvent::Opened { fd: 9 }).expect("its create was out")
    };
    assert_eq!(opened(units, before), UnitEffect::Write { fd: 9 });
    assert_eq!(opened(units, elsewhere), UnitEffect::Write { fd: 9 });
    let covered = units.sync_pushed(NS);
    assert_eq!(opened(units, after), UnitEffect::Write { fd: 9 });
    units.sync_landed(covered);
    for (token, effect) in [
        (before, UnitEffect::Publish),
        (after, UnitEffect::Nothing),
        (elsewhere, UnitEffect::Nothing),
    ] {
        let state = &mut units.units[token.slot() as usize].state;
        *state = mem::replace(state, UnitState::Free).push_write(Batch::Last).expect("owed");
        assert_eq!(units.ended(token, UnitEvent::Write(Ok(()))), Ok(UnitEffect::Nothing));
        let close = UnitEffect::Close { fd: 9 };
        assert_eq!(units.ended(token, UnitEvent::Barrier(Ok(()))), Ok(close));
        assert_eq!(units.ended(token, UnitEvent::Closed), Ok(effect), "{token:?}");
    }
}

/// Every directory that owes a sync has it pushed in one pass.
#[test]
fn one_pass_pushes_each_owed_sync() {
    let mut rig = Rig::new();
    rig.attach();
    let first = rig.pos;
    let (_, writer) = GrantDirectory::new(DirectoryPayload::try_new().expect("allocates"));
    rig.pos = writer.positions().nth(9).expect("sixty-four positions");
    rig.attach();
    let slots: Vec<_> = rig.issued().iter().map(|(_, token)| token.slot() as usize).collect();
    assert_eq!(slots, [first.index(), rig.pos.index()], "both in one pass");
}

/// An extent's name is in `cold/`: the sync of the shard's directory or of
/// `ns-N`, ended while its unit is out, proves nothing of it, and `cold/`'s own
/// does.
#[test]
fn the_sync_of_a_directory_above_cold_names_no_extent() {
    let mut rig = Rig::new();
    rig.attach();
    let extent = ExtentPlan::new(NS, ExtentId(1), 100).expect("legal");
    let unit = rig.extents.units.open(extent).expect("a free unit");
    let ended = |rig: &mut Rig, event| rig.extents.units.ended(unit, event).expect("it was out");
    assert_eq!(ended(&mut rig, UnitEvent::Opened { fd: 9 }), UnitEffect::Write { fd: 9 });
    let state = &mut rig.extents.units.units[unit.slot() as usize].state;
    *state = mem::replace(state, UnitState::Free).push_write(Batch::Last).expect("owed");
    for above in ["the shard's directory", "ns-N"] {
        let (_, token) = rig.issued()[0];
        rig.extents.synced(token);
        let UnitState::Writing { name, .. } = &rig.extents.units.units[0].state else {
            panic!("the unit writes");
        };
        assert_eq!(*name, Name::Not(Unnamed::Owed), "NAMED BY THE SYNC OF {above}");
    }
    let (_, token) = rig.issued()[0];
    rig.extents.synced(token);
    assert_eq!(ended(&mut rig, UnitEvent::Write(Ok(()))), UnitEffect::Nothing);
    assert_eq!(ended(&mut rig, UnitEvent::Barrier(Ok(()))), UnitEffect::Close { fd: 9 });
    assert_eq!(ended(&mut rig, UnitEvent::Closed), UnitEffect::Publish, "cold/'s sync names it");
}

/// The names are owed from the attach to the second sync's end, at every
/// position that has them so, whichever of two ends first, whether an extent
/// was made or none.
#[test]
fn a_directorys_names_are_owed_until_each_attachs_second_sync_ended() {
    for held in [0, 1] {
        let mut rig = Rig::new();
        assert!(!rig.extents.names_owed());
        rig.attach();
        let (_, writer) = GrantDirectory::new(DirectoryPayload::try_new().expect("allocates"));
        rig.pos = writer.positions().nth(9).expect("sixty-four positions");
        rig.attach();
        let shards = rig.issued();
        rig.extents.synced(shards[1 - held].1);
        let own = rig.issued();
        rig.extents.synced(own[0].1);
        assert!(rig.extents.names_owed(), "the attach {held} has neither of its names");
        rig.extents.synced(shards[held].1);
        let last = rig.issued();
        assert!(rig.extents.names_owed(), "the attach {held} has one of its two names");
        last.iter().for_each(|(_, token)| rig.extents.synced(*token));
        assert!(!rig.extents.names_owed(), "cold/'s own sync is none of them");
    }
}

/// Sixteen are out at most, and a completion of another use ends nothing.
#[test]
fn a_seventeenth_unit_is_refused_and_a_stale_token_ends_nothing() {
    let mut units = BlobUnits::new();
    let plan = |id| ExtentPlan::new(NS, ExtentId(id), 100).expect("legal");
    let tokens: Vec<_> = (0..UNITS as u64).map(|id| units.open(plan(id + 1))).collect();
    assert!(tokens.iter().all(Option::is_some));
    assert_eq!((units.open(plan(99)), units.out()), (None, 16));
    let first = tokens[0].expect("sixteen");
    let thrown = UnitEffect::RefuseAndThrow(ExtentId(1));
    assert_eq!(units.ended(first, UnitEvent::CreateFailed), Ok(thrown));
    let again = units.open(plan(50)).expect("the unit that ended");
    assert_eq!((again.slot(), again.generation()), (first.slot(), first.generation() + 1));
    assert!(units.ended(first, UnitEvent::CreateFailed).is_err(), "another use's");
    let past = CompletionToken::new(TokenClass::ExtentWrite, UNITS as u32, 1);
    assert!(units.ended(past, UnitEvent::Write(Ok(()))).is_err(), "no unit's");
    assert_eq!(units.out(), 16);
}
