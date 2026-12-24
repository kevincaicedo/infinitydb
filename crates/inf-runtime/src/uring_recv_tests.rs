//! What a receive's last completion leaves its arm to do. Each completion is handed to the driver
//! and nothing is submitted, for no kernel can be asked to end a receive behind its disarm, or
//! behind the arm of the connection that took its descriptor's number.

use inf_alloc::{BufferPool, LeaseKind};

use super::{OpState, RecvArm, UringConfig, UringDriver, judge_recv};
use crate::driver::{Completion, CompletionResult, RawFd};
use crate::ring::RingEntries;
use crate::token::{CompletionToken, TokenClass};

/// No descriptor of this process: the receives armed here stay in the backlog.
const FD: RawFd = 1 << 20;
/// The numbers a driver gives its first operation and its second.
const OP: u64 = 1;
const NEIGHBOURS_OP: u64 = 2;
/// One it gives none.
const SUCCESSOR: u64 = 1 << 40;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Op {
    /// A multishot receive whose last completion names a buffer of the kernel's.
    Lent,
    /// One whose last completion names none.
    Multishot,
    Oneshot,
    /// The watch of a receive that found the pool dry.
    Watch,
}

/// The pool as the completion finds it.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Pool {
    Free,
    Dry,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Left {
    Armed,
    Waits,
    Quiet,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Told {
    Bytes(u32),
    Dropped,
    Failed,
    Nothing,
}

/// Every end a receive has, and what an arm that it speaks for is left with.
const ENDS: [(Op, i32, Pool, Left, Told); 17] = [
    (Op::Lent, 5, Pool::Free, Left::Armed, Told::Bytes(5)),
    (Op::Lent, 0, Pool::Free, Left::Quiet, Told::Bytes(0)),
    (Op::Multishot, 0, Pool::Free, Left::Quiet, Told::Bytes(0)),
    (Op::Multishot, 0, Pool::Dry, Left::Waits, Told::Dropped),
    (Op::Multishot, -libc::ENOBUFS, Pool::Dry, Left::Waits, Told::Dropped),
    (Op::Multishot, -libc::ECANCELED, Pool::Free, Left::Armed, Told::Nothing),
    (Op::Multishot, -libc::ECONNRESET, Pool::Free, Left::Quiet, Told::Failed),
    (Op::Oneshot, 5, Pool::Free, Left::Armed, Told::Bytes(5)),
    (Op::Oneshot, 5, Pool::Dry, Left::Armed, Told::Bytes(5)),
    (Op::Oneshot, 0, Pool::Free, Left::Quiet, Told::Bytes(0)),
    (Op::Oneshot, -libc::ECANCELED, Pool::Free, Left::Armed, Told::Nothing),
    (Op::Oneshot, -libc::ECANCELED, Pool::Dry, Left::Armed, Told::Nothing),
    (Op::Oneshot, -libc::ECONNRESET, Pool::Free, Left::Quiet, Told::Failed),
    (Op::Watch, 1, Pool::Free, Left::Armed, Told::Nothing),
    (Op::Watch, 1, Pool::Dry, Left::Waits, Told::Dropped),
    (Op::Watch, -libc::ECANCELED, Pool::Free, Left::Armed, Told::Nothing),
    (Op::Watch, -libc::ECONNRESET, Pool::Free, Left::Quiet, Told::Failed),
];

struct Rig {
    driver: UringDriver,
    pool: BufferPool,
}

impl Rig {
    /// A receive in flight as `op`, whose descriptor's arm is `arm`.
    fn new(op: Op, free: Pool, arm: RecvArm) -> (Rig, u32) {
        let entries = RingEntries::of::<8>();
        let mut driver = UringDriver::new(entries, UringConfig::SHIPPED).expect("io_uring");
        let mut pool = BufferPool::new(3, 64);
        let token = arm.token;
        let mut flags = 0;
        let state = match op {
            Op::Lent => {
                let buf = pool.try_stage().expect("the kernel's buffer");
                let bid = u16::try_from(buf.as_u32()).expect("a pool of three");
                driver.provided.insert(bid, buf);
                // A completion's flags name its buffer above the bit that says it has one.
                flags = 1 | u32::from(bid) << 16;
                OpState::RecvMulti { fd: FD, token }
            }
            Op::Multishot => OpState::RecvMulti { fd: FD, token },
            Op::Oneshot => {
                let buf = pool.try_lease(LeaseKind::Recv).expect("the receive's buffer");
                OpState::RecvOneshot { fd: FD, token, buf }
            }
            Op::Watch => OpState::PollDry { fd: FD, token },
        };
        if free == Pool::Dry {
            while pool.try_lease(LeaseKind::Recv).is_some() {}
        }
        assert_eq!(driver.ops.add(state), OP);
        driver.recvs.insert(FD, arm);
        (Rig { driver, pool }, flags)
    }

    /// The receive's last completion: what the consumer is told.
    fn end(&mut self, result: i32, flags: u32) -> Told {
        self.end_of(OP, result, flags)
    }

    fn end_of(&mut self, op: u64, result: i32, flags: u32) -> Told {
        let mut out: Vec<Completion> = Vec::new();
        self.driver.dispatch_cqe(op, result, flags, &mut self.pool, &mut out);
        assert!(out.len() <= 1, "one completion says one thing: {out:?}");
        match out.first().map(|c| &c.result) {
            None => Told::Nothing,
            Some(CompletionResult::Recv { len, .. }) => Told::Bytes(*len),
            Some(CompletionResult::RecvDropped) => Told::Dropped,
            Some(CompletionResult::Error { .. }) => Told::Failed,
            Some(other) => panic!("no receive ends so: {other:?}"),
        }
    }

    fn left(&self) -> Left {
        #[cfg(debug_assertions)]
        self.driver.recvs.judge(judge_recv);
        self.left_at(FD)
    }

    fn left_at(&self, fd: RawFd) -> Left {
        let arm = self.driver.recvs.get(fd).expect("the arm stands");
        match (arm.op_id.is_some(), self.driver.recvs.waits(fd), arm.disarmed) {
            (true, false, false) => Left::Armed,
            (false, true, false) => Left::Waits,
            (false, false, true) => Left::Quiet,
            other => panic!("neither armed, waiting nor quiet: {other:?}"),
        }
    }
}

fn arm(op_id: u64, disarmed: bool) -> RecvArm {
    RecvArm { token: CompletionToken::new(TokenClass::Recv, 1, 0), op_id: Some(op_id), disarmed }
}

/// The arm that the receive speaks for goes on, waits, or is quiet, and the consumer is told. It is
/// quiet only where the consumer was: a receive that the kernel cancels by itself, as it does where
/// it cannot start a worker for it, is armed again, or its client would wait for ever.
#[test]
fn a_receives_end_leaves_its_arm_armed_waiting_or_quiet() {
    for (op, result, free, left, told) in ENDS {
        assert_eq!(
            left == Left::Quiet,
            matches!(told, Told::Bytes(0) | Told::Failed),
            "a table's row"
        );
        let (mut rig, flags) = Rig::new(op, free, arm(OP, false));
        assert_eq!(rig.end(result, flags), told, "{op:?} {result} {free:?}");
        assert_eq!(rig.left(), left, "{op:?} {result} {free:?}");
    }
}

/// An arm that was disarmed while its receive ran stays quiet however the receive ends: none is
/// started for a consumer that asked for none, and none waits to be.
#[test]
fn a_receives_end_starts_nothing_on_a_disarmed_arm() {
    for (op, result, free, ..) in ENDS {
        let (mut rig, flags) = Rig::new(op, free, arm(OP, true));
        rig.end(result, flags);
        assert_eq!(rig.left(), Left::Quiet, "disarmed-resumed: {op:?} {result} {free:?}");
    }
}

/// A receive whose descriptor has another's arm by now delivers what it brought, under its own
/// token, and moves nothing of that arm. One that brought nothing tells no one.
#[test]
fn a_receives_end_moves_nothing_of_a_successors_arm() {
    for (op, result, free, _, told) in ENDS {
        let (mut rig, flags) = Rig::new(op, free, arm(SUCCESSOR, false));
        let heard = rig.end(result, flags);
        let speaks_for_an_arm = op == Op::Watch || result == -libc::ENOBUFS;
        let expected = if speaks_for_an_arm { Told::Nothing } else { told };
        assert_eq!(heard, expected, "successor-told: {op:?} {result} {free:?}");
        assert_eq!(rig.left(), Left::Armed, "successor-moved: {op:?} {result} {free:?}");
        let op_id = rig.driver.recvs.get(FD).and_then(|arm| arm.op_id);
        assert_eq!(op_id, Some(SUCCESSOR), "successor-moved: {op:?} {result} {free:?}");
    }
}

/// Two watches of one driver end in a row: each end is judged by its own descriptor's arm, and
/// moves that one, whatever the end before it came to.
#[test]
fn each_watchs_end_lands_on_its_own_descriptors_arm() {
    const NEIGHBOUR: RawFd = FD + 1;
    let failed = -libc::ECONNRESET;
    for (disarmed, first, second, left, told) in [
        (true, -libc::ECANCELED, 1, Left::Waits, Told::Dropped),
        (false, failed, failed, Left::Quiet, Told::Failed),
    ] {
        let (mut rig, _) = Rig::new(Op::Watch, Pool::Dry, arm(OP, disarmed));
        let neighbour = arm(NEIGHBOURS_OP, false);
        let watch = OpState::PollDry { fd: NEIGHBOUR, token: neighbour.token };
        assert_eq!(rig.driver.ops.add(watch), NEIGHBOURS_OP);
        rig.driver.recvs.insert(NEIGHBOUR, neighbour);
        rig.end(first, 0);
        assert_eq!(rig.left_at(NEIGHBOUR), Left::Armed, "neighbour-moved: {first} {second}");
        assert_eq!(rig.end_of(NEIGHBOURS_OP, second, 0), told, "{first} {second}");
        assert_eq!(rig.left_at(NEIGHBOUR), left, "neighbour-judged: {first} {second}");
        assert_eq!(rig.left(), Left::Quiet, "neighbour-judged: {first} {second}");
    }
}
