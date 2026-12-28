//! The unit's table row by row, then every order a kernel, a directory and a
//! command can take it in, against a model that keeps its own account.

use super::*;

const NS: NsId = NsId(7);
const FD: RawFd = 40;

fn plan() -> ExtentPlan {
    ExtentPlan::new(NS, ExtentId(3), 9_000).expect("a legal length")
}

fn writing(out: WriteOut, name: Name) -> UnitState {
    UnitState::Writing { extent: plan(), fd: FD, out, name }
}

fn failing(out: FailingOut) -> UnitState {
    UnitState::Failing { extent: plan(), out }
}

fn durable() -> UnitState {
    UnitState::Durable(DurableExtent(plan()))
}

const OWED: Name = Name::Not(Unnamed::Owed);
const ASKED: Name = Name::Not(Unnamed::Asked);

/// ADR-0261 D5's rows, and the ends no row names, each refused.
#[test]
fn a_units_table_is_the_decisions() {
    use UnitEffect::{
        Close, Nothing, Publish, Refuse, RefuseAndClose, RefuseAndThrow, Throw, Write,
    };
    let id = ExtentId(3);
    let fd = FD;
    let opening = || UnitState::Opening(plan());
    let closing = |name| UnitState::Closing { extent: plan(), name };
    let closed = |name| UnitState::Closed { extent: plan(), name };
    // The create.
    assert_eq!(opening().opened(fd), Ok((writing(WriteOut::Owed, OWED), Write { fd })));
    assert_eq!(opening().create_failed(), Ok((UnitState::Free, RefuseAndThrow(id))));
    // Its writes: more to come, then the last with its barrier.
    let body = || writing(WriteOut::Body, ASKED);
    let last = || writing(WriteOut::Last, OWED);
    let barrier = |name| writing(WriteOut::Barrier, name);
    assert_eq!(writing(WriteOut::Owed, ASKED).push_write(Batch::Body), Ok(body()));
    assert_eq!(writing(WriteOut::Owed, OWED).push_write(Batch::Last), Ok(last()));
    assert_eq!(body().write_ended(Ok(())), Ok((writing(WriteOut::Owed, ASKED), Write { fd })));
    assert_eq!(last().write_ended(Ok(())), Ok((barrier(OWED), Nothing)));
    for name in [OWED, ASKED, Name::Durable] {
        assert_eq!(barrier(name).barrier_ended(Ok(())), Ok((closing(name), Close { fd })));
    }
    // An error of each: a linked pair is reaped whole before the close.
    let close_out = || failing(FailingOut::Close);
    let pair_out = || failing(FailingOut::Barrier { fd });
    assert_eq!(body().write_ended(Err(())), Ok((close_out(), RefuseAndClose { fd })));
    assert_eq!(last().write_ended(Err(())), Ok((pair_out(), Refuse)));
    assert_eq!(barrier(OWED).barrier_ended(Err(())), Ok((close_out(), RefuseAndClose { fd })));
    assert_eq!(pair_out().barrier_ended(Err(())), Ok((close_out(), Close { fd })));
    // The close, and the name before it or after.
    assert_eq!(closing(Name::Durable).close_ended(), Ok((durable(), Publish)));
    assert_eq!(closing(OWED).close_ended(), Ok((closed(Unnamed::Owed), Nothing)));
    assert_eq!(closed(Unnamed::Asked).sync_landed(), (durable(), Publish));
    assert_eq!(closed(Unnamed::Owed).sync_landed(), (closed(Unnamed::Owed), Nothing));
    assert_eq!(close_out().close_ended(), Ok((UnitState::Free, Throw(id))));
    // The directory's failure, at each state whose name is not durable.
    assert_eq!(opening().sync_refused(), (failing(FailingOut::Create), Refuse));
    assert_eq!(writing(WriteOut::Owed, OWED).sync_refused(), (close_out(), RefuseAndClose { fd }));
    assert_eq!(body().sync_refused(), (failing(FailingOut::Write { fd }), Refuse));
    assert_eq!(last().sync_refused(), (failing(FailingOut::Last { fd }), Refuse));
    assert_eq!(barrier(ASKED).sync_refused(), (pair_out(), Refuse));
    assert_eq!(closing(ASKED).sync_refused(), (close_out(), Refuse));
    assert_eq!(closed(Unnamed::Owed).sync_refused(), (UnitState::Free, RefuseAndThrow(id)));
    for state in [|| writing(WriteOut::Body, Name::Durable), durable, || UnitState::Free] {
        assert_eq!(state().sync_refused(), (state(), Nothing));
    }
    assert_eq!(failing(FailingOut::Create).opened(fd), Ok((close_out(), Close { fd })));
    assert_eq!(failing(FailingOut::Create).create_failed(), Ok((UnitState::Free, Throw(id))));
    // The end: a receipt, or no end at all.
    assert_eq!(durable().end(), Ok((UnitState::Free, DurableExtent(plan()))));
    assert!(closing(Name::Durable).end().is_err());
}

/// A plan is of a length an extent file can have.
#[test]
fn a_plan_of_a_length_no_extent_has_is_refused() {
    for len in [0, u64::MAX] {
        let refused = ExtentPlan::new(NS, ExtentId(3), len).expect_err("no such extent");
        assert_eq!(refused.kind(), std::io::ErrorKind::InvalidInput, "{len}");
    }
    let plan = plan();
    assert_eq!((plan.ns(), plan.extent_id(), plan.data_len()), (NS, ExtentId(3), 9_000));
}

/// What one unit's kernel, directory and command know, none of it read from the
/// unit.
#[derive(Default)]
struct World {
    /// The operations in the driver: at most one, a linked pair being one.
    create: bool,
    write: Option<Batch>,
    barrier: bool,
    close: bool,
    /// The descriptor open, of a number no walk beside this one has.
    fd: Option<RawFd>,
    /// The extent's own id, the same.
    id: u64,
    bytes_durable: bool,
    /// Whether the descriptor had come when the directory's sync in flight was
    /// pushed; `None` with none in flight.
    sync: Option<bool>,
    name_durable: bool,
    batches_left: u32,
    answers: u32,
    receipts: u32,
    thrown: u32,
}

impl World {
    fn ops_out(&self) -> u32 {
        let write = u32::from(self.write.is_some() || self.barrier);
        u32::from(self.create) + write + u32::from(self.close)
    }

    /// Does what the unit asks, as its owner will.
    fn take(&mut self, state: UnitState, effect: UnitEffect) -> UnitState {
        let close = |world: &mut World, fd: RawFd| {
            assert_eq!(world.fd, Some(fd), "a close of no descriptor of its own");
            assert_eq!(world.ops_out(), 0, "a close beside an operation");
            world.close = true;
        };
        match effect {
            UnitEffect::Nothing => state,
            UnitEffect::Write { fd } => {
                assert_eq!(self.fd, Some(fd), "a write to no descriptor of its own");
                state
            }
            UnitEffect::Close { fd } => {
                close(self, fd);
                state
            }
            UnitEffect::Publish => {
                assert!(self.bytes_durable, "a receipt before its bytes' barrier");
                assert!(self.name_durable, "a receipt before its name's sync");
                let (free, extent) = state.end().expect("published at the receipt");
                assert_eq!(extent.extent_id(), ExtentId(self.id));
                self.receipts += 1;
                self.answers += 1;
                free
            }
            UnitEffect::Refuse => {
                self.answers += 1;
                state
            }
            UnitEffect::RefuseAndClose { fd } => {
                self.answers += 1;
                close(self, fd);
                state
            }
            UnitEffect::RefuseAndThrow(id) => {
                assert_eq!(id, ExtentId(self.id));
                self.answers += 1;
                self.thrown += 1;
                state
            }
            UnitEffect::Throw(id) => {
                assert_eq!(id, ExtentId(self.id));
                self.thrown += 1;
                state
            }
        }
    }
}

/// Every end of every operation, landed or failed, in every order of a unit's
/// ops and its directory's syncs: one answer, one end, at most one operation
/// out, and at `Free` nothing out and no descriptor.
#[test]
fn a_unit_ends_once_with_nothing_out_in_every_order() {
    let mut receipts = 0u32;
    let mut thrown = 0u32;
    for seed in 0..20_000u64 {
        let mut rng = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut draw = |n: u64| {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            (rng >> 20) % n
        };
        // One seed in two injects no fault, so receipts are common.
        let faulty = draw(2) == 0;
        let batches_left = draw(4) as u32;
        let mut world = World { batches_left, create: true, id: seed + 1, ..World::default() };
        let extent = ExtentPlan::new(NS, ExtentId(world.id), 9_000).expect("a legal length");
        let mut unit = UnitState::Free.open(extent).expect("free");
        for step in 0.. {
            assert!(step < 200, "seed {seed}: a unit that never ends: {unit:?}");
            let fails = faulty && draw(8) == 0;
            let ended = if fails { Err(()) } else { Ok(()) };
            let (next, effect) = match draw(4) {
                0 if world.sync.is_none() => {
                    world.sync = Some(world.fd.is_some() || world.bytes_durable);
                    (unit.sync_pushed(), UnitEffect::Nothing)
                }
                1 if world.sync.is_some() => {
                    let covered = world.sync.take().expect("tested");
                    if fails {
                        unit.sync_refused()
                    } else {
                        world.name_durable |= covered;
                        unit.sync_landed()
                    }
                }
                _ if world.create => {
                    world.create = false;
                    if fails {
                        unit.create_failed().expect("a create was out")
                    } else {
                        let fd = FD + (seed % 1_000) as RawFd;
                        world.fd = Some(fd);
                        unit.opened(fd).expect("a create was out")
                    }
                }
                _ if world.barrier => {
                    world.barrier = false;
                    world.bytes_durable = !fails;
                    unit.barrier_ended(ended).expect("a barrier was out")
                }
                _ if world.write.is_some() => {
                    let batch = world.write.take().expect("tested");
                    // A failed write cancels its linked barrier, which ends too.
                    world.barrier = batch == Batch::Last;
                    unit.write_ended(ended).expect("a write was out")
                }
                _ if world.close => {
                    world.close = false;
                    world.fd = None;
                    unit.close_ended().expect("a close was out")
                }
                _ => {
                    // Nothing is out: the unit owes a write, or waits for its name.
                    let owes = matches!(unit, UnitState::Writing { out: WriteOut::Owed, .. });
                    if !owes {
                        // The next draws send the sync it waits for.
                        assert!(matches!(unit, UnitState::Closed { .. }), "seed {seed}: {unit:?}");
                        continue;
                    }
                    let batch = match world.batches_left {
                        0 => Batch::Last,
                        _ => Batch::Body,
                    };
                    world.batches_left = world.batches_left.saturating_sub(1);
                    world.write = Some(batch);
                    (unit.push_write(batch).expect("it owes one"), UnitEffect::Nothing)
                }
            };
            unit = world.take(next, effect);
            assert!(world.ops_out() <= 1, "seed {seed}: two operations of a unit");
            if unit == UnitState::Free {
                break;
            }
        }
        assert_eq!(world.ops_out(), 0, "seed {seed}: an operation out at the end");
        assert_eq!(world.fd, None, "seed {seed}: a descriptor open at the end");
        assert_eq!(world.answers, 1, "seed {seed}: a command answered once");
        assert_eq!(world.receipts + world.thrown, 1, "seed {seed}: published or thrown away");
        receipts += world.receipts;
        thrown += world.thrown;
    }
    assert!(receipts > 5_000, "VACUOUS: {receipts} units ended durable");
    assert!(thrown > 2_000, "VACUOUS: {thrown} units were thrown away");
}

/// An operation's end that no state has out is refused, whatever the state.
#[test]
fn a_unit_refuses_the_end_of_an_operation_it_has_not_out() {
    let free = || UnitState::Free;
    assert!(free().opened(FD).is_err());
    assert!(free().create_failed().is_err());
    assert!(free().write_ended(Ok(())).is_err());
    assert!(free().barrier_ended(Ok(())).is_err());
    assert!(free().close_ended().is_err());
    assert!(free().push_write(Batch::Last).is_err());
    let out = writing(WriteOut::Last, OWED);
    let refused = out.barrier_ended(Ok(())).expect_err("a pair ends in its order");
    assert_eq!(refused.to_string(), "a barrier's end at a unit that is writing");
    assert!(writing(WriteOut::Body, OWED).push_write(Batch::Body).is_err(), "one at a time");
    assert!(UnitState::Opening(plan()).open(plan()).is_err());
}
