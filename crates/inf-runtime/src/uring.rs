//! io_uring backend (M0-S04) — the performance tier and the direct answer to
//! Vortex's 75%-syscall flamegraph: every queued op rides ONE
//! `io_uring_enter` per loop iteration (L3), one more for each time the
//! iteration's ops fill the submission queue, with multishot accept/recv and
//! kernel-side provided buffers where the kernel offers them. A turn enters
//! again only to reap, within a bound of its own, while a kernel that cuts an
//! enter's deferred work short says that some is left (ADR-0007 A1).
//!
//! ## Modes (boot-time probe → [`Capabilities`], logged at startup)
//! - **Modern** (≥ 6.0): `SINGLE_ISSUER | DEFER_TASKRUN`, multishot recv over
//!   a provided-buffer group; multishot accept from 6.15.
//! - **Degraded** (5.15-class kernels, or [`RingMode::Degraded`]): oneshot
//!   accept/recv re-armed internally with explicit driver-leased buffers.
//!   Identical observable contract — the kernel-matrix CI job asserts the
//!   correctness suite passes in both modes.
//! - [`SetupFlags::NoDeferTaskrun`] (diagnostic): start the setup-flag
//!   fallback chain below `DEFER_TASKRUN`, the tier a pre-6.1 kernel lands
//!   on. Without deferred task work the kernel posts CQEs between enters,
//!   so a send's completion can land after its fd's close was queued —
//!   the regime `tests/close_fd_reuse.rs` pins.
//!
//! ## Selections (ADR-0209 D1, D2)
//! A ring's mode, setup chain and [`SubmitPolicy`] are its constructor's
//! [`UringConfig`], fixed for the ring's life. This crate reads no process
//! environment: [`UringConfig::from_lookup`] is the one decoder of the
//! three variables (`INF_URING_FORCE_DEGRADED`, `INF_URING_NO_DEFER_TASKRUN`,
//! `INF_URING_SUBMIT_PER_OP`; present with any value selects), and its
//! caller decodes before any cell starts. A cell that read them in its loop
//! took std's process-wide environment lock on every iteration.
//!
//! ## Buffer lifecycle (the Vortex proof, carried)
//! Modern mode **stages** recv buffers into the kernel's provided group —
//! driver→kernel custody, accounted via `pool.staged()`, never a consumer
//! lease — bounded to HALF the pool (min 1) so the send/response path can
//! always lease (a recv ring that swallowed the whole pool would starve
//! RESPOND; first live Linux run caught exactly that). A delivered buffer is
//! `promote_staged` → ordinary `Recv` lease. Degraded mode pins one leased
//! buffer under each oneshot recv; while the pool is dry it arms a `PollAdd`
//! readability watch instead, so `RecvDropped` is reported only when data is
//! actually pending (kqueue-equivalent timing). Every CQE — success, error,
//! cancellation — resolves custody deterministically; `pool.reconcile()`
//! (no consumer leaks) must hold after any storm (conformance suite).
//!
//! ## Validation status
//! The conformance suite runs in both modes: the kernel-matrix CI job's
//! degraded leg sets `INF_URING_FORCE_DEGRADED`, each test ring decodes it,
//! and each test checks that its ring engaged the mode it selects.

#[allow(clippy::disallowed_types, reason = "container: D")]
use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::fmt;
use std::io;

use inf_alloc::{AlignedPool, BufferId, BufferPool, LeaseKind};
use inf_foundation::{BuildIntHasher, DirFd, FileOffset, TierIoMode};
use io_uring::types::Fd;
use io_uring::{IoUring, Probe, cqueue, opcode, squeue, types};

use crate::driver::{
    AcceptFailure, BackendDriver, Capabilities, Completion, CompletionResult, IoOp, RawFd,
    StableBytes, StableBytesMut, StableName, SubmitStats, Wait, WriteBarrier,
    classify_accept_errno,
};
use crate::hold::{CellMemory, HoldsRing, OwnerHold, Pinned};
use crate::limits::{HARVEST_BYTES_MAX, HARVEST_COMPLETIONS_MAX, TASK_WORK_CUT};
use crate::reactor::LoopSeal;
use crate::recv_arms::{ArmMap, Entry, RecvArms};
use crate::ring::RingEntries;
use crate::token::CompletionToken;

use self::ops::{OpTable, SendHeld};

/// Provided-buffer group id used by this driver (one cell = one ring = one
/// group; the id only needs to be unique within the ring).
const BGID: u16 = 0;

/// The mode of a file an operation creates, before the process's `umask`: what
/// `std` gives the files the calls make.
const NEW_FILE_MODE: libc::mode_t = 0o666;

/// An exclusive create, opened to write and to read.
const CREATE_NEW: i32 = libc::O_RDWR | libc::O_CREAT | libc::O_EXCL;

/// What `mode` adds to an open's flags.
const fn direct_flag(mode: TierIoMode) -> i32 {
    match mode {
        TierIoMode::Buffered => 0,
        TierIoMode::Direct => libc::O_DIRECT,
    }
}

/// In-kernel op bookkeeping, keyed by an internal `user_data` id — consumer
/// tokens are never used as `user_data`, so token reuse across ops can never
/// misroute a CQE.
enum OpState {
    Accept {
        listener: RawFd,
        token: CompletionToken,
    },
    RecvMulti {
        fd: RawFd,
        token: CompletionToken,
    },
    RecvOneshot {
        fd: RawFd,
        token: CompletionToken,
        buf: BufferId,
    },
    Send(SendOp, SendHeld),
    /// The close's wait lives in `closing` under this op's id.
    Close,
    /// The cancel of the operation `op`, asked again while it misses it.
    Cancel {
        op: u64,
    },
    /// One provided buffer in flight to the kernel group; on failure the
    /// staging unwinds to the pool.
    Provide {
        buf: BufferId,
    },
    /// Degraded-mode readability watch while the pool is dry: `RecvDropped`
    /// is only honest when data is actually pending.
    PollDry {
        fd: RawFd,
        token: CompletionToken,
    },
    /// Readability watch on the cell's wake eventfd (M0-R1 doorbell
    /// wakeups): a peer's `LoopWaker::wake` posts this CQE, ending a park
    /// immediately. Driver-internal — never surfaces as a completion.
    WakeWatch,
    /// Positional log-frame write (M2-S05, ADR-0013). `fsync` carries the
    /// linked fdatasync's (consumer token, op id) so a short write can
    /// supersede it and a failed write's cancellation is attributable.
    /// `write_through` re-arms a short write's remainder under the same
    /// `RWF_DSYNC` flag (ADR-0086 D1) so `LogWritten` never names a
    /// partially durable frame.
    LogWrite {
        fd: RawFd,
        token: CompletionToken,
        data: StableBytes,
        offset: FileOffset,
        written: u32,
        fsync: Option<(CompletionToken, u64)>,
        write_through: bool,
    },
    /// fdatasync — linked behind a `LogWrite` or standalone — or a
    /// directory's full sync, always standalone. `superseded`
    /// marks a sync that raced a short write: its CQE is swallowed; a fresh
    /// sync linked behind the remainder owns the consumer token.
    LogFsync {
        token: CompletionToken,
        superseded: bool,
    },
    /// Positional cold-tier read (M4-S04). Short reads resubmit the
    /// remainder in place — `TierRead` is delivered only when the buffer
    /// is full (the `LogWrite` discipline mirrored on the read side).
    TierRead {
        fd: RawFd,
        token: CompletionToken,
        buf: StableBytesMut,
        offset: FileOffset,
        got: u32,
    },
    /// The open of a tier file (ADR-0242 D7).
    TierOpen {
        token: CompletionToken,
    },
    /// The exclusive create of a tier file (ADR-0255 D7), which the kernel
    /// runs on a worker: a directory's change like any other.
    TierCreate {
        token: CompletionToken,
    },
}

impl OpState {
    /// Whether the kernel may still change the data directory for this
    /// request, a file's bytes or a name, or make a change durable: what keeps
    /// the directory's hold in the ring (ADR-0222 D4).
    const fn is_file_write_or_sync(&self) -> bool {
        match self {
            OpState::LogWrite { .. } | OpState::LogFsync { .. } | OpState::TierCreate { .. } => {
                true
            }
            OpState::Accept { .. }
            | OpState::RecvMulti { .. }
            | OpState::RecvOneshot { .. }
            | OpState::Send { .. }
            | OpState::Close
            | OpState::Cancel { .. }
            | OpState::Provide { .. }
            | OpState::PollDry { .. }
            | OpState::WakeWatch
            | OpState::TierRead { .. }
            | OpState::TierOpen { .. } => false,
        }
    }

    /// Whether the request is over its cell's own memory: a file write reads
    /// it, a file read writes it, an open and a create read the name, a sync
    /// names none.
    const fn is_over_cell_memory(&self) -> bool {
        match self {
            OpState::LogWrite { .. }
            | OpState::TierRead { .. }
            | OpState::TierOpen { .. }
            | OpState::TierCreate { .. } => true,
            OpState::LogFsync { .. }
            | OpState::Accept { .. }
            | OpState::RecvMulti { .. }
            | OpState::RecvOneshot { .. }
            | OpState::Send { .. }
            | OpState::Close
            | OpState::Cancel { .. }
            | OpState::Provide { .. }
            | OpState::PollDry { .. }
            | OpState::WakeWatch => false,
        }
    }
}

#[derive(Clone, Copy)]
struct SendOp {
    fd: RawFd,
    token: CompletionToken,
    buf: BufferId,
    len: u32,
    written: u32,
}

/// The operations in flight, by the number each completion brings back, and how a close reaches
/// its own without reading the others.
///
/// An accept and a receive are named by their descriptor's arm. A send has no arm: while it is in
/// flight it stands on a list of its descriptor's, through its own entry, so a send that ends
/// leaves the list in the call that takes it from the table. A file's operation, and a
/// directory's, is named by nothing: a close neither cancels it nor waits for it, and its consumer
/// closes the descriptor after the last one ended. The table gives nobody an iterator: what a turn
/// wants of it, it asks by number.
mod ops {
    use std::num::NonZeroU64;

    use inf_foundation::BuildIntHasher;

    use super::{OpState, RawFd, SendOp};
    use crate::limits::SEND_LISTS;

    /// A listed send's neighbours. Descriptors [`SEND_LISTS`] apart share a list.
    #[derive(Clone, Copy)]
    struct Links {
        older: Option<NonZeroU64>,
        newer: Option<NonZeroU64>,
    }

    #[derive(Clone, Copy)]
    enum Held {
        Listed(Links),
        Charged(u64),
    }

    /// Who answers for a send in flight, the list or one close and never both. The kernel gives
    /// the descriptor's number away as the close runs, so a send that outlives it resolves against
    /// that close, never against the number's next owner, and a short write must not send its
    /// remainder there.
    pub(super) struct SendHeld(Held);

    impl SendHeld {
        #[cfg(test)]
        pub(super) fn close(&self) -> Option<u64> {
            match self.0 {
                Held::Listed(_) => None,
                Held::Charged(close) => Some(close),
            }
        }
    }

    struct Op {
        state: OpState,
        /// Its cancel is in flight or has reached it, so it ends: a debug build's scan asks no arm
        /// to name it. A cancel that missed takes this back.
        #[cfg(debug_assertions)]
        cancelled: bool,
    }

    #[allow(clippy::disallowed_types, reason = "container: D")]
    pub(super) struct OpTable {
        // Our own sequential numbers: trusted integers, hashed with one folded multiply.
        ops: super::HashMap<u64, Op, BuildIntHasher>,
        /// The last number given; none is given twice.
        last_id: u64,
        newest_sends: Box<[Option<NonZeroU64>; SEND_LISTS]>,
    }

    /// The list of `fd`, by its number read unsigned.
    pub(super) const fn list_of(fd: RawFd) -> usize {
        fd.cast_unsigned() as usize % SEND_LISTS
    }

    impl OpTable {
        #[allow(clippy::disallowed_types, reason = "container: D")]
        pub(super) fn new() -> OpTable {
            OpTable {
                ops: super::HashMap::default(),
                last_id: 0,
                newest_sends: Box::new([None; SEND_LISTS]),
            }
        }

        pub(super) fn last_id(&self) -> u64 {
            self.last_id
        }

        pub(super) fn len(&self) -> usize {
            self.ops.len()
        }

        pub(super) fn add(&mut self, state: OpState) -> u64 {
            self.last_id += 1;
            let op = Op {
                state,
                #[cfg(debug_assertions)]
                cancelled: false,
            };
            self.ops.insert(self.last_id, op);
            self.last_id
        }

        /// Puts a send in flight, the newest of its list.
        #[inline(always)]
        pub(super) fn add_send(&mut self, send: SendOp) -> u64 {
            let id = NonZeroU64::new(self.last_id + 1);
            let older = std::mem::replace(self.newest_send(send.fd), id);
            if let Some(older) = older {
                self.relink(older, |links| Links { newer: id, ..links });
            }
            self.add(OpState::Send(send, SendHeld(Held::Listed(Links { older, newer: None }))))
        }

        /// The cancel of the operation `op`, which stays in flight until its own completion.
        pub(super) fn add_cancel(&mut self, op: u64) -> u64 {
            #[cfg(debug_assertions)]
            if let Some(entry) = self.ops.get_mut(&op) {
                entry.cancelled = true;
            }
            self.add(OpState::Cancel { op })
        }

        /// Whether the operation `op` is in flight still, after a cancel of it was answered an
        /// error: that cancel names it no more, so it needs the next.
        pub(super) fn cancel_missed(&mut self, op: u64) -> bool {
            #[cfg(debug_assertions)]
            if let Some(entry) = self.ops.get_mut(&op) {
                entry.cancelled = false;
            }
            self.ops.contains_key(&op)
        }

        #[cfg(test)]
        pub(super) fn contains(&self, id: u64) -> bool {
            self.ops.contains_key(&id)
        }

        pub(super) fn get(&self, id: u64) -> Option<&OpState> {
            self.ops.get(&id).map(|op| &op.state)
        }

        /// Takes the operation whose last completion came; a send's then goes to
        /// [`OpTable::end_send`].
        pub(super) fn remove(&mut self, id: u64) -> Option<OpState> {
            Some(self.ops.remove(&id)?.state)
        }

        /// Takes a send that ended off its list, and answers with the `Close` operation it is
        /// charged to. A send's completion has no other way to learn that. Here and not in
        /// `remove`, which would ask it of every operation: 30 instructions an echo.
        #[inline(always)]
        pub(super) fn end_send(&mut self, fd: RawFd, held: SendHeld) -> Option<u64> {
            match held.0 {
                Held::Listed(links) => {
                    self.unlist(fd, links);
                    None
                }
                Held::Charged(close) => Some(close),
            }
        }

        /// Marks a linked sync as overtaken by its write's remainder.
        pub(super) fn supersede_sync(&mut self, id: u64) {
            if let Some(OpState::LogFsync { superseded, .. }) =
                self.ops.get_mut(&id).map(|op| &mut op.state)
            {
                *superseded = true;
            }
        }

        /// Charges each listed send of `fd` to `close` and says it to `cancel` with the number of
        /// its cancel; how many. One that an earlier close of the number has is that close's.
        pub(super) fn charge_sends(
            &mut self,
            fd: RawFd,
            close: u64,
            mut cancel: impl FnMut(u64, u64),
        ) -> u32 {
            let mut charged = 0;
            // Canary: the close leaves its descriptor's sends in flight.
            let missed = cfg!(inf_canary_close_misses_sends);
            let mut next = if missed { None } else { *self.newest_send(fd) };
            while let Some(id) = next {
                let (of, held, links) = self.listed(id);
                next = links.older;
                // Canary: a send of another descriptor on the list is taken for this one's.
                if of != fd && !cfg!(inf_canary_close_takes_the_list) {
                    continue;
                }
                *held = SendHeld(Held::Charged(close));
                self.unlist(fd, links);
                let cancel_id = self.add_cancel(id.get());
                cancel(id.get(), cancel_id);
                charged += 1;
            }
            charged
        }

        fn newest_send(&mut self, fd: RawFd) -> &mut Option<NonZeroU64> {
            &mut self.newest_sends[list_of(fd)]
        }

        #[inline(always)]
        fn unlist(&mut self, fd: RawFd, links: Links) {
            match links.newer {
                None => *self.newest_send(fd) = links.older,
                Some(newer) => {
                    self.relink(newer, |its| Links { older: links.older, ..its });
                }
            }
            if let Some(older) = links.older {
                self.relink(older, |its| Links { newer: links.newer, ..its });
            }
        }

        /// Changes a neighbour's links. Rare: a descriptor has a second send in flight, or shares
        /// its list.
        #[cold]
        #[inline(never)]
        fn relink(&mut self, id: NonZeroU64, change: impl FnOnce(Links) -> Links) {
            let (_, held, links) = self.listed(id);
            *held = SendHeld(Held::Listed(change(links)));
        }

        /// The send `id`, which a list named: its descriptor, who holds it, and its links.
        fn listed(&mut self, id: NonZeroU64) -> (RawFd, &mut SendHeld, Links) {
            if let Some(OpState::Send(send, held)) =
                self.ops.get_mut(&id.get()).map(|op| &mut op.state)
                && let Held::Listed(links) = held.0
            {
                return (send.fd, held, links);
            }
            unreachable!("a listed send is in flight")
        }

        /// Asked at the stop, over every operation.
        pub(super) fn file_writes_and_syncs(&self) -> usize {
            self.ops.values().filter(|op| op.state.is_file_write_or_sync()).count()
        }

        /// As [`Self::file_writes_and_syncs`].
        pub(super) fn is_over_cell_memory(&self) -> bool {
            self.ops.values().any(|op| op.state.is_over_cell_memory())
        }

        /// A debug build's scan of every operation: an accept or a receive is named by its arm
        /// (`named`) or a cancel that ends it, and a send is on its list, between its neighbours,
        /// or charged to a close and cancelled. How many are charged.
        #[cfg(debug_assertions)]
        pub(super) fn judge(&self, named: impl Fn(u64, &OpState) -> bool) -> usize {
            let listed = |id: NonZeroU64| match self.ops.get(&id.get()).map(|op| &op.state) {
                Some(OpState::Send(send, SendHeld(Held::Listed(links)))) => Some((send.fd, *links)),
                _ => None,
            };
            let mut charged = 0;
            for (&id, op) in &self.ops {
                match &op.state {
                    OpState::Send(_, SendHeld(Held::Charged(close))) => {
                        debug_assert!(
                            op.cancelled,
                            "unnamed-operation: the send {id} is charged to {close}, which waits \
                             for it, and no cancel is asked of it"
                        );
                        charged += 1;
                    }
                    OpState::Send(send, SendHeld(Held::Listed(links))) => {
                        let id = NonZeroU64::new(id);
                        let before = links.older.map(listed);
                        let sound = before.is_none_or(|older| {
                            older.is_some_and(|(fd, its)| {
                                its.newer == id && list_of(fd) == list_of(send.fd)
                            })
                        });
                        debug_assert!(sound && links.older < id, "send-list-drift: under {id:?}");
                        let after = match links.newer {
                            None => self.newest_sends[list_of(send.fd)] == id,
                            Some(newer) => {
                                links.newer > id
                                    && listed(newer).is_some_and(|(_, its)| its.older == id)
                            }
                        };
                        debug_assert!(after, "send-list-drift: over {id:?}");
                    }
                    state @ (OpState::Accept { .. }
                    | OpState::RecvMulti { .. }
                    | OpState::RecvOneshot { .. }
                    | OpState::PollDry { .. }) => debug_assert!(
                        op.cancelled || named(id, state),
                        "unnamed-operation: {id} is in flight, and a close would not find it"
                    ),
                    OpState::Close
                    | OpState::Cancel { .. }
                    | OpState::Provide { .. }
                    | OpState::WakeWatch
                    // No close reaches a file's operation.
                    | OpState::LogWrite { .. }
                    | OpState::LogFsync { .. }
                    | OpState::TierRead { .. }
                    | OpState::TierOpen { .. }
                    | OpState::TierCreate { .. } => {}
                }
            }
            charged
        }
    }

    #[cfg(all(test, debug_assertions))]
    mod scan_tests {
        use std::panic::{AssertUnwindSafe, catch_unwind};

        use inf_alloc::{BufferPool, LeaseKind};

        use super::*;
        use crate::{CompletionToken, TokenClass};

        /// Sends on three descriptors of two lists.
        fn table() -> (OpTable, [Option<NonZeroU64>; 4]) {
            let mut table = OpTable::new();
            let ids = [7, 8, 7 + SEND_LISTS as RawFd, 7].map(|fd| {
                let buf = BufferPool::new(1, 64).try_lease(LeaseKind::Send).expect("a buffer");
                let token = CompletionToken::new(TokenClass::Send, 0, 0);
                NonZeroU64::new(table.add_send(SendOp { fd, token, buf, len: 1, written: 0 }))
            });
            (table, ids)
        }

        /// The scan goes red at each wrong link, one at a time: a send's older or newer
        /// neighbour or a list's newest, naming nobody or another send.
        #[test]
        fn the_scan_sees_every_wrong_link() {
            let (sound, ids) = table();
            assert_eq!(sound.judge(|_, _| false), 0);
            let mut planted = 0;
            for wrong in ids.into_iter().chain([None]) {
                for link in 0..2 * ids.len() + 2 {
                    let (mut table, ids) = table();
                    let was = if let Some(&id) = ids.get(link / 2) {
                        let (_, held, mut links) = table.listed(id.expect("a number"));
                        let place = if link % 2 == 0 { &mut links.older } else { &mut links.newer };
                        let was = std::mem::replace(place, wrong);
                        *held = SendHeld(Held::Listed(links));
                        was
                    } else {
                        let list = 7 + link - 2 * ids.len();
                        std::mem::replace(&mut table.newest_sends[list], wrong)
                    };
                    if was != wrong {
                        let judged = catch_unwind(AssertUnwindSafe(|| table.judge(|_, _| false)));
                        assert!(judged.is_err(), "link {link} was {was:?} and is {wrong:?}");
                        planted += 1;
                    }
                }
            }
            assert_eq!(planted, 40, "each of ten links, four ways wrong");
        }

        /// A receive that no arm names and a send that a close waits for each have a cancel that
        /// ends them. After one that missed, the scan is red until the next is asked.
        #[test]
        fn the_scan_sees_an_operation_that_no_cancel_ends() {
            let (mut table, ids) = table();
            let close = table.add(OpState::Close);
            assert_eq!(table.charge_sends(8, close, |_, _| {}), 1);
            let token = CompletionToken::new(TokenClass::Recv, 0, 0);
            let receive = table.add(OpState::RecvMulti { fd: 8, token });
            let judge =
                |table: &OpTable| catch_unwind(AssertUnwindSafe(|| table.judge(|_, _| false))).ok();
            assert_eq!(judge(&table), None, "no cancel is asked yet");
            table.add_cancel(receive);
            assert_eq!(judge(&table), Some(1), "each has its cancel");
            for op in [ids[1].expect("a number").get(), receive] {
                assert!(table.cancel_missed(op), "it is in flight still");
                assert_eq!(judge(&table), None, "nothing ends {op}");
                table.add_cancel(op);
                assert_eq!(judge(&table), Some(1), "{op} is asked again");
            }
        }
    }
}

/// A turn's completions, each its `user_data`, result and flags, in the order
/// the kernel posted them (ADR-0179 A1.1).
type Reaped = Vec<(u64, i32, u32)>;

/// What a turn may still take past its own enter (ADR-0007 A1.1): made once a
/// turn, and neither `Copy` nor `Clone`.
#[derive(Debug, PartialEq, Eq)]
struct HarvestAllowance {
    completions: usize,
    bytes: usize,
}

/// What a debug build's turns have done since it last read every operation in
/// flight: that scan reads at most one for every four requests or completions,
/// so it adds a twentieth to 10,000 busy connections. A table of a few is
/// read each turn.
#[cfg(debug_assertions)]
#[derive(Debug, Default)]
struct ScanAllowance {
    handled: u64,
}

#[cfg(debug_assertions)]
impl ScanAllowance {
    /// Operations in flight that every turn's scan reads.
    const EACH_TURN: usize = 64;
    /// Requests and completions that pay for reading one operation.
    const PRICE: u64 = 4;

    /// Whether a scan of `in_flight` operations is due after a turn that
    /// `handled` as many requests and completions; it starts the next count.
    fn is_paid_by(&mut self, handled: u64, in_flight: usize) -> bool {
        self.handled += handled;
        let due = in_flight <= Self::EACH_TURN || self.handled >= in_flight as u64 * Self::PRICE;
        if due {
            self.handled = 0;
        }
        due
    }
}

/// An allowance that has paid for one enter with at least [`TASK_WORK_CUT`]
/// completions. [`UringDriver::harvest_entry`] takes it by value and gives the
/// allowance back, so each such enter is paid for, and the 512 completions of
/// a turn's one allowance pay for 25.
#[derive(Debug, PartialEq, Eq)]
struct PaidHarvest(HarvestAllowance);

impl HarvestAllowance {
    fn of_a_turn() -> HarvestAllowance {
        HarvestAllowance { completions: HARVEST_COMPLETIONS_MAX, bytes: HARVEST_BYTES_MAX }
    }

    /// Takes what an enter posted from the allowance. `None` ends the turn's
    /// enters: the kernel did not cut that one short, the allowance is spent,
    /// or a receive ended for want of a buffer, as each further one would.
    ///
    /// `last_earlier` is the number of the last request made before the turn.
    /// A turn's own sends and buffer give-backs, numbered above it, complete
    /// as they are submitted: the kernel deferred none of them, so they count
    /// for nothing here. The bytes count whoever asked for them.
    fn spend(self, posted: &[(u64, i32, u32)], last_earlier: u64) -> Option<PaidHarvest> {
        // Canary: the turn's own completions count.
        let last_earlier = if cfg!(inf_canary_ring_harvest_own) { u64::MAX } else { last_earlier };
        let earlier = posted.iter().filter(|&&(id, _, _)| id <= last_earlier).count();
        if earlier < TASK_WORK_CUT {
            return None;
        }
        let dry = posted.iter().any(|&(_, result, _)| result == -libc::ENOBUFS);
        // Canary: an empty buffer group does not end the turn's enters.
        if dry && !cfg!(inf_canary_ring_harvest_dry) {
            return None;
        }
        let received_bytes: usize = posted
            .iter()
            .filter(|&&(_, _, flags)| cqueue::buffer_select(flags).is_some())
            .map(|&(_, result, _)| usize::try_from(result).unwrap_or(0))
            .sum();
        let left = HarvestAllowance {
            completions: self.completions.saturating_sub(earlier),
            bytes: self.bytes.saturating_sub(received_bytes),
        };
        // Canary: the bounds are not read, so a turn takes what the kernel has.
        let spent =
            (left.completions == 0 || left.bytes == 0) && !cfg!(inf_canary_ring_harvest_unbounded);
        (!spent).then_some(PaidHarvest(left))
    }
}

/// What an enter made for a chain that found the submission queue full.
enum Room {
    Made,
    /// `EBUSY`: the kernel takes no SQE until its list is emptied.
    Refused,
}

/// One backlog unit: a lone SQE, or an `IOSQE_IO_LINK` pair that must enter
/// the same submission window (a link chain cannot span submit boundaries).
struct SqeChain {
    first: squeue::Entry,
    linked: Option<squeue::Entry>,
}

/// An arm with no op waits for a buffer, told `RecvDropped` once, or is
/// disarmed.
struct RecvArm {
    token: CompletionToken,
    /// Live kernel op id (multishot arm or current oneshot), if any.
    op_id: Option<u64>,
    /// Quiet until a `RecvArm`: the consumer's `RecvDisarm`, or the
    /// receive's end that it was told of (end of stream, an error).
    disarmed: bool,
}

#[allow(clippy::disallowed_types, reason = "container: D")]
#[derive(Default)]
struct RecvsByFd(HashMap<RawFd, Entry<RecvArm>, BuildIntHasher>);

impl ArmMap for RecvsByFd {
    type Arm = RecvArm;

    fn at(&self, fd: RawFd) -> Option<&Entry<RecvArm>> {
        self.0.get(&fd)
    }

    fn at_mut(&mut self, fd: RawFd) -> Option<&mut Entry<RecvArm>> {
        self.0.get_mut(&fd)
    }

    fn put(&mut self, fd: RawFd, entry: Entry<RecvArm>) -> Option<Entry<RecvArm>> {
        self.0.insert(fd, entry)
    }

    fn take(&mut self, fd: RawFd) -> Option<Entry<RecvArm>> {
        self.0.remove(&fd)
    }

    #[cfg(any(debug_assertions, test, target_os = "macos"))]
    fn each(&self) -> impl Iterator<Item = (RawFd, &Entry<RecvArm>)> {
        self.0.iter().map(|(&fd, entry)| (fd, entry))
    }
}

/// A debug build's judge of an arm: one with no op waits or is quiet. One
/// that is neither stopped with nothing to start it again, and its client
/// hangs.
#[cfg(debug_assertions)]
fn judge_recv(fd: RawFd, arm: &RecvArm, waits: bool) {
    debug_assert!(
        waits || arm.disarmed || arm.op_id.is_some(),
        "paused-arm-unlinked: descriptor {fd}'s receive stopped and nothing resumes it"
    );
    debug_assert!(!(waits && arm.disarmed), "paused-arm-disarmed: descriptor {fd}");
    debug_assert!(!(waits && arm.op_id.is_some()), "paused-arm-in-flight: descriptor {fd}");
}

/// What a receive's completion leaves its arm to do once its op has ended.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum AfterRecv {
    /// It brought bytes, and more may follow; or the kernel cancelled it by
    /// itself.
    GoesOn,
    /// No buffer was free for it.
    Waits,
    /// The stream's end or an error, and its consumer is told.
    Over,
}

impl AfterRecv {
    /// After an end with `errno`. An arm that still wants its receive asked
    /// for no cancel: the kernel makes one where it can start no worker for
    /// the op. The receive is armed again, for its consumer is told nothing
    /// and would wait for ever.
    const fn failed(errno: i32) -> AfterRecv {
        if errno == libc::ECANCELED { AfterRecv::GoesOn } else { AfterRecv::Over }
    }
}

/// One listener's accept arm. `op_id` is the in-flight SQE (multishot or
/// oneshot); `None` while parked (F-L11-02: a parked arm is never re-armed
/// by a CQE — only by `AcceptArm` or, when `parked == Exhausted`, by an fd
/// returning through `Close`).
#[derive(Copy, Clone, Debug)]
struct AcceptArm {
    token: CompletionToken,
    op_id: Option<u64>,
    parked: Option<AcceptFailure>,
}

/// A `Close` awaiting its CQE and the sends it cancelled — keyed by the
/// close op's own id, not the fd (F-L11-01: the number is reused by the
/// next accept while these sends are still resolving).
struct CloseWait {
    token: CompletionToken,
    close_seen: bool,
    close_result: i32,
    sends_left: u32,
}

/// How a ring accepts and receives.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum RingMode {
    /// Multishot accept and recv where the kernel's version allows them.
    Probed,
    /// Oneshot accept and recv whatever the kernel offers.
    Degraded,
}

/// Where the setup-flag fallback chain starts.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SetupFlags {
    /// `SINGLE_ISSUER | DEFER_TASKRUN`, stepping down on `EINVAL`.
    DeferTaskrun,
    /// `SINGLE_ISSUER` alone: the tier a pre-6.1 kernel lands on.
    NoDeferTaskrun,
}

/// When the driver enters the kernel to submit.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SubmitPolicy {
    /// One `io_uring_enter` for everything a `submit_and_reap` queued (L3).
    Batched,
    /// An enter before every queued chain: a deliberate regression, the
    /// `sqes_per_submit` tripwire's canary (ADR-0209 D5).
    PerSqe,
}

/// A ring's three selections (ADR-0209 D1). The driver keeps the config
/// its constructor took, with no setter, so a selection is fixed for the
/// ring's life. Outside this crate a config comes only from
/// [`UringConfig::from_lookup`], so a ring's mode is always its lookup's
/// answer: there is no override for the mode.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct UringConfig {
    mode: RingMode,
    setup: SetupFlags,
    submit: SubmitPolicy,
}

impl UringConfig {
    /// The selections with no variable set: today's shipped behaviour.
    pub(crate) const SHIPPED: UringConfig = UringConfig {
        mode: RingMode::Probed,
        setup: SetupFlags::DeferTaskrun,
        submit: SubmitPolicy::Batched,
    };

    /// The one decoder (ADR-0209 D2): asks `lookup` once for each of the
    /// three variables, and a variable present with any value, empty
    /// included, selects. `std::env::var_os` is a lookup; the caller runs
    /// it before any cell starts.
    pub fn from_lookup(lookup: impl Fn(&'static str) -> Option<OsString>) -> UringConfig {
        let mode = match lookup("INF_URING_FORCE_DEGRADED") {
            Some(_) => RingMode::Degraded,
            None => RingMode::Probed,
        };
        let setup = match lookup("INF_URING_NO_DEFER_TASKRUN") {
            Some(_) => SetupFlags::NoDeferTaskrun,
            None => SetupFlags::DeferTaskrun,
        };
        let submit = match lookup("INF_URING_SUBMIT_PER_OP") {
            Some(_) => SubmitPolicy::PerSqe,
            None => SubmitPolicy::Batched,
        };
        UringConfig { mode, setup, submit }
    }

    /// This config with its setup chain starting at `setup`.
    #[must_use]
    pub fn with_setup(self, setup: SetupFlags) -> UringConfig {
        UringConfig { setup, ..self }
    }

    /// This config submitting under `submit`.
    #[must_use]
    pub fn with_submit(self, submit: SubmitPolicy) -> UringConfig {
        UringConfig { submit, ..self }
    }
}

/// The boot line's form: each selection that differs from the shipped
/// one, space-separated, or `shipped` when none does.
impl fmt::Display for UringConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let shipped = UringConfig::SHIPPED;
        let mode = match self.mode {
            RingMode::Probed => "mode=probed",
            RingMode::Degraded => "mode=degraded",
        };
        let setup = match self.setup {
            SetupFlags::DeferTaskrun => "setup=defer-taskrun",
            SetupFlags::NoDeferTaskrun => "setup=no-defer-taskrun",
        };
        let submit = match self.submit {
            SubmitPolicy::Batched => "submit=batched",
            SubmitPolicy::PerSqe => "submit=per-sqe",
        };
        let differing = [
            (self.mode != shipped.mode, mode),
            (self.setup != shipped.setup, setup),
            (self.submit != shipped.submit, submit),
        ];
        let mut none_written = true;
        for (differs, text) in differing {
            if !differs {
                continue;
            }
            if !none_written {
                f.write_str(" ")?;
            }
            f.write_str(text)?;
            none_written = false;
        }
        if none_written {
            f.write_str("shipped")?;
        }
        Ok(())
    }
}

/// io_uring [`BackendDriver`]. See module docs.
#[allow(clippy::disallowed_types, reason = "container: D")]
pub struct UringDriver {
    ring: IoUring,
    caps: Capabilities,
    /// The ring's selections, fixed at construction (ADR-0209 D1).
    config: UringConfig,
    pending_ops: Vec<IoOp>,
    /// SQEs that did not fit the SQ; flushed first next submit.
    backlog: VecDeque<SqeChain>,
    ops: OpTable,
    // Keyed by kernel-issued fds and our own sequential numbers: trusted
    // integers, hashed with one folded multiply (`BuildIntHasher`).
    accepts: HashMap<RawFd, AcceptArm, BuildIntHasher>,
    recvs: RecvArms<RecvsByFd>,
    /// Closes in flight by close op id — `Closed` is delivered only after
    /// the sends the close cancelled resolve (their buffers return first,
    /// per contract).
    closing: HashMap<u64, CloseWait, BuildIntHasher>,
    /// Buffers currently owned by the kernel's provided group, by bid.
    /// CQE `buffer_select` ids resolve through this map — never minted.
    provided: HashMap<u16, BufferId, BuildIntHasher>,
    /// Wake eventfd watched via `PollAdd` (see [`OpState::WakeWatch`]).
    wake_fd: Option<std::os::fd::OwnedFd>,
    /// Registered cold-read pool geometry (M4-S08): set by
    /// `register_tier_pool`, consumed by `arm_tier_read` to upgrade
    /// in-range reads to the fixed-buffer opcode.
    tier_fixed: Option<TierFixed>,
    /// The data directory's hold, in the ring's registered-file table from
    /// before its first request (ADR-0222 D3); none on a memory-only node.
    pinned: Option<Pinned>,
    stats: SubmitStats,
    /// See [`Self::uring_cq_overflowed`].
    cq_overflowed: u64,
    /// See [`Self::uring_cancels_missed`].
    cancels_missed: u64,
    #[cfg(debug_assertions)]
    scan: ScanAllowance,
}

/// Geometry of the registered aligned pool: buffer `i` occupies
/// `[base + i·buf_size, base + (i+1)·buf_size)` and iovec index `i`.
struct TierFixed {
    base: usize,
    buf_size: usize,
    count: usize,
}

impl TierFixed {
    /// The fixed-buffer index serving `[start, start+len)`, when the
    /// range sits inside exactly one registered buffer starting at its
    /// base (the `ColdReads::issue` shape). Anything else reads via the
    /// plain positional opcode — correctness never depends on the
    /// registration.
    fn index_of(&self, start: usize, len: usize) -> Option<u16> {
        let offset = start.checked_sub(self.base)?;
        let index = offset / self.buf_size;
        if index >= self.count || offset % self.buf_size != 0 || len > self.buf_size {
            return None;
        }
        Some(index as u16)
    }
}

impl UringDriver {
    /// Build a ring of the shape `entries` under `config`'s selections,
    /// probing setup flags and features with graceful degradation.
    ///
    /// # Errors
    /// Only if no io_uring at all can be created (kernel too old, seccomp).
    #[allow(clippy::disallowed_types, reason = "container: D")]
    pub fn new(entries: RingEntries, config: UringConfig) -> io::Result<UringDriver> {
        let force_degraded = config.mode == RingMode::Degraded;

        // Setup-flag fallback chain: the builder flags are 6.0/6.1 features,
        // and an old kernel rejects them with EINVAL. Only EINVAL retries
        // with fewer flags — anything else (ENOMEM under dirty-page
        // pressure was the M2.5-S01 mechanism-2 capture) must propagate
        // untouched, never silently strip performance flags from one cell.
        let mut single_issuer = true;
        let mut defer_taskrun = config.setup == SetupFlags::DeferTaskrun;
        let ring = loop {
            let mut builder = IoUring::builder();
            if single_issuer {
                builder.setup_single_issuer();
            }
            if defer_taskrun && single_issuer {
                builder.setup_defer_taskrun();
                // The ring then says when deferred work is left (ADR-0007
                // A1.1). Older than the deferral, the flag adds no rung.
                builder.setup_taskrun_flag();
            }
            match build_ring(&builder, entries) {
                Ok(ring) => break ring,
                Err(e) if e.raw_os_error() == Some(libc::EINVAL) && defer_taskrun => {
                    defer_taskrun = false;
                }
                Err(e) if e.raw_os_error() == Some(libc::EINVAL) && single_issuer => {
                    single_issuer = false;
                }
                Err(e) => return Err(e),
            }
        };

        let mut probe = Probe::new();
        ring.submitter().register_probe(&mut probe)?;
        let provide_supported = probe.is_supported(opcode::ProvideBuffers::CODE);
        let (kmajor, kminor) = kernel_version();
        // Multishot recv (provided buffers): 6.0+. Flags aren't probeable
        // (same opcodes), so the release decides. A kernel that names a later
        // release than its own answers `EINVAL`, which reaches the consumer.
        let multishot_accept = !force_degraded && multishot_accept_from((kmajor, kminor));
        let multishot_recv = !force_degraded && provide_supported && (kmajor, kminor) >= (6, 0);

        Ok(UringDriver {
            ring,
            caps: Capabilities {
                backend: "io_uring",
                multishot_accept,
                multishot_recv,
                provided_buffers: multishot_recv,
                fixed_buffers: false, // set by register_pool
                single_issuer,
                defer_taskrun,
                performance_tier: true,
            },
            config,
            pending_ops: Vec::with_capacity(64),
            backlog: VecDeque::new(),
            ops: OpTable::new(),
            accepts: HashMap::default(),
            recvs: RecvArms::default(),
            closing: HashMap::default(),
            provided: HashMap::default(),
            wake_fd: None,
            tier_fixed: None,
            pinned: None,
            stats: SubmitStats::default(),
            cq_overflowed: 0,
            cancels_missed: 0,
            #[cfg(debug_assertions)]
            scan: ScanAllowance::default(),
        })
    }

    /// As [`Self::new`], over `hold`: the directory's locked descriptor is
    /// the one entry of the ring's file table before any request of the ring
    /// exists, so the lock outlives the process until the last of them has
    /// ended. A refused registration is no driver: nothing recovers over a
    /// ring that does not hold the directory.
    ///
    /// # Errors
    /// As [`Self::new`], or the registration's; `InvalidInput` for a hold
    /// over no directory.
    pub fn pinned(
        entries: RingEntries,
        config: UringConfig,
        hold: OwnerHold,
    ) -> io::Result<UringDriver> {
        let mut driver = Self::new(entries, config)?;
        let directory = hold.descriptor().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "a ring's hold is over no directory")
        })?;
        // Canaries: this ring holds nothing, the node's third ring holds
        // nothing, or the ring holds another open description's lock.
        #[cfg(inf_canary_one_cell_unpinned)]
        let holds = {
            static RINGS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            RINGS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) != 2
        };
        #[cfg(not(inf_canary_one_cell_unpinned))]
        let holds = !cfg!(inf_canary_ring_unpinned);
        #[cfg(inf_canary_pin_other_descriptor)]
        let (_other, directory) = {
            let named = Pinned::over(&hold);
            let path = named.path().unwrap_or(std::path::Path::new(""));
            let other = crate::hold::open_directory(path)?;
            let fd = std::os::fd::AsRawFd::as_raw_fd(&other);
            (other, fd)
        };
        if holds {
            let registered = driver.ring.submitter().register_files(&[directory]);
            // Canary: a ring that does not hold the directory is a driver.
            if !cfg!(inf_canary_registration_ignored) {
                registered?;
            }
        }
        driver.pinned = Some(Pinned::over(&hold));
        Ok(driver)
    }

    /// File writes, creates and syncs in the driver's table: armed, and not yet reaped.
    /// Population: this ring.
    pub fn file_ops_in_flight(&self) -> usize {
        self.ops.file_writes_and_syncs()
    }

    fn holds_file_op(&self) -> bool {
        // Canary: the release does not see a write the kernel still has.
        !cfg!(inf_canary_release_early) && self.file_ops_in_flight() > 0
    }

    /// Takes the hold out of the ring's file table. A refused call leaves it
    /// there: the kernel gives it back when it frees the ring, as after a
    /// kill, and the next boot waits for that. A ring with no hold is refused:
    /// its table has no entry.
    fn give_hold_back(&mut self) {
        assert!(!self.holds_file_op(), "a hold is given back over no file write or sync");
        #[allow(clippy::disallowed_methods, reason = "hold: given back at a clean stop")]
        let given_back = self.ring.submitter().unregister_files(); // denylist-allow: clean stop
        if given_back.is_ok() {
            self.pinned = None;
        }
    }

    /// Enters that left completions on the kernel's list, its completion queue being full
    /// (ADR-0179 A1.1): nothing is lost, and each costs the kernel an allocation. Population:
    /// this ring, from its construction.
    pub fn uring_cq_overflowed(&self) -> u64 {
        self.cq_overflowed
    }

    /// Reads, after an enter, whether the kernel's list is in use.
    fn count_overflow(&mut self) {
        if self.ring.submission().cq_overflow() {
            self.cq_overflowed += 1;
        }
    }

    /// Adopts the watch side of a [`crate::net::wake_pair`] eventfd. A
    /// peer's `LoopWaker::wake` then ends this cell's park immediately
    /// (doorbell wakeups, M0-R1) instead of at the park-timeout ceiling.
    pub fn adopt_wake_fd(&mut self, fd: std::os::fd::OwnedFd) {
        self.wake_fd = Some(fd);
        self.arm_wake_watch();
    }

    fn arm_wake_watch(&mut self) {
        use std::os::fd::AsRawFd as _;
        let Some(fd) = &self.wake_fd else { return };
        let raw = fd.as_raw_fd();
        let id = self.ops.add(OpState::WakeWatch);
        self.backlog_sqe(opcode::PollAdd::new(Fd(raw), libc::POLLIN as u32).build().user_data(id));
    }

    /// Queues the cancel of the operation `op`, by its number: one that has
    /// ended is nobody's, since no number is given twice.
    fn cancel(&mut self, op: u64) {
        let id = self.ops.add_cancel(op);
        self.backlog_sqe(opcode::AsyncCancel::new(op).build().user_data(id));
    }

    /// A cancel's own completion. Answered 0, the kernel has marked `op`, and
    /// it ends at its next deferred work. Answered an error while `op` is in
    /// flight, the kernel looked where requests wait and `op` stood elsewhere:
    /// a one-shot receive, accept or send found ready as it began to wait is
    /// queued to run again, and may wait again. It is asked again, or it would
    /// outlive its descriptor's close and hold the socket.
    fn cancel_answered(&mut self, op: u64, result: i32) {
        if result >= 0 || !self.ops.cancel_missed(op) {
            return;
        }
        self.cancels_missed += 1;
        // Canary: the missed operation is left to itself.
        if !cfg!(inf_canary_missed_cancel_dropped) {
            self.cancel(op);
        }
    }

    /// Cancels that found their operation in flight and did not reach it, each
    /// asked again. Population: this ring, from its construction.
    pub fn uring_cancels_missed(&self) -> u64 {
        self.cancels_missed
    }

    /// Append an SQE to the backlog — the SQ itself is touched only by
    /// `flush_backlog` (batch 61: the name said "push").
    fn backlog_sqe(&mut self, entry: squeue::Entry) {
        // The completion of a number that no table has is answered to nobody.
        debug_assert!(self.ops.get(entry.get_user_data()).is_some(), "unknown-operation: queued");
        self.backlog.push_back(SqeChain { first: entry, linked: None });
    }

    /// Queue an `IOSQE_IO_LINK` pair. `first` must carry the link flag; the
    /// flush keeps both inside one submission window so the kernel actually
    /// chains them.
    fn backlog_chain(&mut self, first: squeue::Entry, linked: squeue::Entry) {
        self.backlog.push_back(SqeChain { first, linked: Some(linked) });
    }

    /// Places the backlog in the submission queue, entering the kernel
    /// where a chain finds no room. What the completion queue holds is moved
    /// to `reaped`, the turn's buffer, before each of those enters and before
    /// the turn's own (ADR-0179 A1.1).
    fn flush_backlog(&mut self, reaped: &mut Reaped) -> io::Result<()> {
        // The deliberate-regression canary: an enter before every chain, so
        // the `sqes_per_submit` tripwire must trip (ADR-0209 D5). A field
        // the ring owns, fixed at construction: no environment read here.
        let submit_per_op = self.config.submit == SubmitPolicy::PerSqe;
        while let Some(chain) = self.backlog.pop_front() {
            let needed = 1 + usize::from(chain.linked.is_some());
            if submit_per_op || self.sq_room() < needed {
                // SQ full (a chain also refuses to split across the submit
                // boundary): hand the kernel what we have and retry once.
                match self.enter_for_room(reaped)? {
                    Room::Made => {}
                    // The turn's own enter reaps, and the next turn places
                    // the chain first.
                    Room::Refused => {
                        self.backlog.push_front(chain);
                        return Ok(());
                    }
                }
                if self.sq_room() < needed {
                    self.backlog.push_front(chain);
                    return Err(io::Error::other("io_uring SQ stuck full after submit"));
                }
            }
            // SAFETY: every entry was built over resources that stay live as
            // long as the kernel uses them. A number is named by no entry
            // behind its close, which takes the arms and the sends that would
            // queue one, and a request the kernel has taken holds the file
            // itself. Pool buffer addresses are stable for the pool's
            // lifetime, each leased until its CQE, and log-frame addresses
            // are stable under the `StableBytes` contract.
            unsafe {
                let mut sq = self.ring.submission();
                sq.push(&chain.first).expect("room checked above");
                if let Some(linked) = chain.linked {
                    sq.push(&linked).expect("room checked above");
                }
            }
            self.stats.sqes += needed as u64;
        }
        self.reap_before_enter(reaped);
        Ok(())
    }

    fn sq_room(&mut self) -> usize {
        let sq = self.ring.submission();
        sq.capacity() - sq.len()
    }

    /// One enter that waits for nothing, for room in the submission queue.
    /// `EBUSY` (the kernel's list must empty first) is not fatal here any more
    /// than at the turn's own enter.
    fn enter_for_room(&mut self, reaped: &mut Reaped) -> io::Result<Room> {
        self.reap_before_enter(reaped);
        let entered = self.ring.submitter().submit();
        self.stats.syscalls += 1;
        self.count_overflow();
        match entered {
            Ok(_) => Ok(Room::Made),
            Err(e) if e.raw_os_error() == Some(libc::EBUSY) => Ok(Room::Refused),
            Err(e) => Err(e),
        }
    }

    /// An enter starts with an empty completion queue, so its SQEs that post
    /// one completion each fit it: at most one submission queue's, half of it.
    /// A multishot arm posts more, and a full queue ends it: its terminal
    /// completion arms it again.
    fn reap_before_enter(&mut self, reaped: &mut Reaped) {
        // Canary: the flush enters over what it never reaped.
        if !cfg!(inf_canary_ring_enters_unreaped) {
            self.reap(reaped);
        }
    }

    /// Reaps the turn's own enter and, while the kernel holds deferred work
    /// that its cut left, enters again for it, within the turn's allowance
    /// (ADR-0007 A1.1). A kernel from 6.13 on runs 20 pieces an enter, and the
    /// rest would wait for as many turns. What stands in `reaped` already, the
    /// flush's, counts with the turn's own enter.
    fn harvest(&mut self, reaped: &mut Reaped, last_earlier: u64) -> io::Result<()> {
        let mut allowance = HarvestAllowance::of_a_turn();
        let mut counted = 0;
        loop {
            self.reap(reaped);
            let Some(paid) = allowance.spend(&reaped[counted..], last_earlier) else {
                return Ok(());
            };
            // Canary: the turn leaves what its enter's cut left.
            if cfg!(inf_canary_ring_harvest_off) || !self.ring.submission().taskrun() {
                return Ok(());
            }
            counted = reaped.len();
            allowance = self.harvest_entry(paid)?;
        }
    }

    /// The one enter past the turn's own that submits nothing. The completion
    /// queue is empty and the ring says that work is left, so its want of one
    /// is met; work that posts nothing costs the zero timeout, once.
    fn harvest_entry(&mut self, paid: PaidHarvest) -> io::Result<HarvestAllowance> {
        let entered = self.enter_for_ready();
        self.stats.harvests += 1;
        self.count_enter(entered)?;
        Ok(paid.0)
    }

    /// An enter that runs deferred work and does not sleep: GETEVENTS only
    /// rides `want > 0` in the io-uring crate, so it wants one completion
    /// under a zero timeout.
    fn enter_for_ready(&self) -> io::Result<usize> {
        let zero = types::Timespec::new();
        self.ring.submitter().submit_with_args(1, &types::SubmitArgs::new().timespec(&zero))
    }

    /// Counts an enter, and keeps its error only if the ring itself failed.
    fn count_enter(&mut self, entered: io::Result<usize>) -> io::Result<()> {
        self.stats.syscalls += 1;
        self.count_overflow();
        match entered {
            Ok(_) => Ok(()),
            Err(e)
                if matches!(
                    e.raw_os_error(),
                    Some(libc::ETIME) | Some(libc::EINTR) | Some(libc::EBUSY)
                ) =>
            {
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    /// Moves everything in the completion queue (bounded by its size) behind
    /// what `reaped` holds: the order the kernel posted.
    fn reap(&mut self, reaped: &mut Reaped) {
        let posted = self.ring.completion();
        reaped.extend(posted.map(|cqe| (cqe.user_data(), cqe.result(), cqe.flags())));
    }

    /// Arm a positional cold-tier read (M4-S04; fixed-buffer upgrade
    /// M4-S08). `got` > 0 is the short-read resubmission path: the
    /// remainder reads into the same stable buffer at its fill point.
    fn arm_tier_read(
        &mut self,
        fd: RawFd,
        offset: FileOffset,
        buf: StableBytesMut,
        token: CompletionToken,
        got: u32,
    ) {
        // Registered-pool reads ride the fixed-buffer opcode (M4-S08 —
        // no per-op page pinning); anything else (tests, one-off
        // buffers) stays on the plain positional read.
        let fixed = self
            .tier_fixed
            .as_ref()
            .and_then(|t| t.index_of(buf.as_mut_ptr() as usize, buf.len() as usize));
        let id = self.ops.add(OpState::TierRead { fd, token, buf, offset, got });
        // SAFETY: `buf` upholds the StableBytesMut contract (live, stable,
        // unaliased until terminal completion); `got` never exceeds
        // `buf.len()`.
        let ptr = unsafe { buf.as_mut_ptr().add(got as usize) };
        let entry = match fixed {
            Some(index) => opcode::ReadFixed::new(Fd(fd), ptr, buf.len() - got, index)
                .offset(offset.bytes_after(got))
                .build()
                .user_data(id),
            None => opcode::Read::new(Fd(fd), ptr, buf.len() - got)
                .offset(offset.bytes_after(got))
                .build()
                .user_data(id),
        };
        self.backlog_sqe(entry);
    }

    /// Arm a positional log-frame write under its barrier (ADR-0013 D1,
    /// ADR-0086 D1): a linked fdatasync, `RWF_DSYNC` write-through, or
    /// neither. `written` > 0 is the short-write resubmission path — a
    /// `LinkedFsync` remainder gets a FRESH linked sync so `Synced` can
    /// never cover a prefix; a `WriteThrough` remainder stays write-through
    /// so `LogWritten` can never name a partially durable frame.
    fn arm_log_write(
        &mut self,
        fd: RawFd,
        offset: FileOffset,
        data: StableBytes,
        token: CompletionToken,
        written: u32,
        barrier: WriteBarrier,
    ) {
        let fsync = barrier.fsync_token().map(|ft| {
            let fid = self.ops.add(OpState::LogFsync { token: ft, superseded: false });
            (ft, fid)
        });
        let write_through = matches!(barrier, WriteBarrier::WriteThrough);
        let wid = self.ops.add(OpState::LogWrite {
            fd,
            token,
            data,
            offset,
            written,
            fsync,
            write_through,
        });
        // SAFETY: `data` upholds the StableBytes contract (live + stable
        // until terminal completion); `written` never exceeds `data.len()`.
        let ptr = unsafe { data.as_ptr().add(written as usize) };
        // `RWF_DSYNC` on an `O_DIRECT` fd is the kernel's write-through
        // path: a FUA-flagged write where the device supports it, write +
        // cache FLUSH where it does not — durable at completion either way
        // (ADR-0086 D2). On a buffered fd it degrades to write + range
        // fdatasync (correct, FLUSH-class cost) — the plane never asks for
        // that shape, the segment mode decides the fd.
        let rw_flags = if write_through { libc::RWF_DSYNC } else { 0 };
        let entry = opcode::Write::new(Fd(fd), ptr, data.len() - written)
            .offset(offset.bytes_after(written))
            .rw_flags(rw_flags)
            .build()
            .user_data(wid);
        match fsync {
            Some((_, fid)) => {
                let fentry = opcode::Fsync::new(Fd(fd))
                    .flags(types::FsyncFlags::DATASYNC)
                    .build()
                    .user_data(fid);
                self.backlog_chain(entry.flags(squeue::Flags::IO_LINK), fentry);
            }
            None => self.backlog_sqe(entry),
        }
    }

    /// Queue a sync of what is open on `fd`: of all of it, or of its data alone.
    fn queue_sync(&mut self, fd: RawFd, flags: types::FsyncFlags, token: CompletionToken) {
        let id = self.ops.add(OpState::LogFsync { token, superseded: false });
        self.backlog_sqe(opcode::Fsync::new(Fd(fd)).flags(flags).build().user_data(id));
    }

    /// Queue a directory's sync. No `DATASYNC`: `fsync(2)` promises a
    /// directory's entry for a full sync alone. The file systems we run on do
    /// the same for both; no page says they must.
    fn queue_dir_sync(&mut self, dir: DirFd, token: CompletionToken) {
        // Canary: the entry asks for a file's data alone.
        let flags = if cfg!(inf_canary_dir_sync_data_only) {
            types::FsyncFlags::DATASYNC
        } else {
            types::FsyncFlags::empty()
        };
        #[allow(clippy::disallowed_methods, reason = "driver: the sync's own entry")]
        self.queue_sync(dir.raw(), flags, token);
    }

    /// Queue an `openat` of `name` in `dir` under `flags` and what `mode` adds,
    /// its completion `state`'s. `O_CLOEXEC` as every descriptor of this process.
    fn queue_openat(
        &mut self,
        dir: DirFd,
        name: StableName,
        flags: i32,
        mode: TierIoMode,
        state: OpState,
    ) {
        let id = self.ops.add(state);
        #[allow(clippy::disallowed_methods, reason = "driver: the open's own entry")]
        let dir = Fd(dir.raw());
        let entry = opcode::OpenAt::new(dir, name.as_ptr())
            .flags(flags | direct_flag(mode) | libc::O_CLOEXEC)
            .mode(NEW_FILE_MODE)
            .build()
            .user_data(id);
        self.backlog_sqe(entry);
    }

    fn arm_accept_sqe(&mut self, listener: RawFd, token: CompletionToken) {
        let id = self.ops.add(OpState::Accept { listener, token });
        let entry = if self.caps.multishot_accept {
            opcode::AcceptMulti::new(Fd(listener)).build().user_data(id)
        } else {
            opcode::Accept::new(Fd(listener), core::ptr::null_mut(), core::ptr::null_mut())
                .build()
                .user_data(id)
        };
        self.backlog_sqe(entry);
        if let Some(arm) = self.accepts.get_mut(&listener) {
            arm.op_id = Some(id);
            arm.parked = None;
        }
    }

    /// Retire `id` from `listener`'s accept arm if that arm names it, as
    /// [`Self::release_recv_arm`] does for a receive.
    fn release_accept_arm(&mut self, listener: RawFd, id: u64) -> bool {
        // Canary: an accept that ends speaks for whatever arm its number has.
        let any = cfg!(inf_canary_accept_end_clears_any_arm);
        match self.accepts.get_mut(&listener) {
            Some(arm) if any || arm.op_id == Some(id) => {
                arm.op_id = None;
                true
            }
            _ => false,
        }
    }

    /// An fd returned to the process: every exhaustion-parked accept arm
    /// may try again (the contract's own resume; the consumer's timed
    /// `AcceptArm` covers fds freed outside this driver).
    fn resume_exhausted_accepts(&mut self) {
        let parked: Vec<(RawFd, CompletionToken)> = self
            .accepts
            .iter()
            .filter(|(_, arm)| arm.parked == Some(AcceptFailure::Exhausted))
            .map(|(fd, arm)| (*fd, arm.token))
            .collect();
        for (listener, token) in parked {
            self.arm_accept_sqe(listener, token);
        }
    }

    fn set_recv_op(&mut self, fd: RawFd, id: u64) {
        if let Some(arm) = self.recvs.get_mut(fd) {
            arm.op_id = Some(id);
        }
    }

    /// Arm (or re-arm) recv on `fd`: multishot over the provided group when
    /// available; otherwise a oneshot recv over a pool lease, degrading to a
    /// `PollDry` readability watch while the pool is dry (so the eventual
    /// `RecvDropped` coincides with actual pending data).
    fn arm_recv_sqe(&mut self, fd: RawFd, token: CompletionToken, pool: &mut BufferPool) {
        if self.caps.multishot_recv {
            let id = self.ops.add(OpState::RecvMulti { fd, token });
            let entry = opcode::RecvMulti::new(Fd(fd), BGID).build().user_data(id);
            self.backlog_sqe(entry);
            self.set_recv_op(fd, id);
            return;
        }
        match pool.try_lease(LeaseKind::Recv) {
            Some(buf) => self.arm_oneshot_recv(fd, token, buf, pool),
            None => {
                let id = self.ops.add(OpState::PollDry { fd, token });
                let entry = opcode::PollAdd::new(Fd(fd), libc::POLLIN as u32).build().user_data(id);
                self.backlog_sqe(entry);
                self.set_recv_op(fd, id);
            }
        }
    }

    fn arm_oneshot_recv(
        &mut self,
        fd: RawFd,
        token: CompletionToken,
        buf: BufferId,
        pool: &mut BufferPool,
    ) {
        let len = u32::try_from(pool.buf_size()).expect("buffer size fits u32");
        let addr = pool.bytes_mut(buf).as_mut_ptr();
        let id = self.ops.add(OpState::RecvOneshot { fd, token, buf });
        let entry = opcode::Recv::new(Fd(fd), addr, len).build().user_data(id);
        self.backlog_sqe(entry);
        self.set_recv_op(fd, id);
    }

    /// Provided-group recv budget: half the pool, min 1. The other half is
    /// the send/response headroom — staging the whole pool would let inbound
    /// traffic starve RESPOND (deadlock by buffer exhaustion).
    fn recv_budget(pool: &BufferPool) -> usize {
        (pool.capacity() / 2).max(1)
    }

    /// Keep the kernel's provided group stocked up to the recv budget, then
    /// auto-resume recvs that paused on buffer exhaustion, oldest first — but
    /// only while a buffer is actually available again (re-arming an empty
    /// group would just re-drop). The provided group serves every arm, so one
    /// buffer in it resumes them all; a degraded arm takes a buffer of its
    /// own, so those past the last keep their place.
    fn replenish_and_resume(&mut self, pool: &mut BufferPool) {
        if self.caps.multishot_recv {
            assert!(pool.capacity() <= usize::from(u16::MAX), "provided bids are u16");
            let len = i32::try_from(pool.buf_size()).expect("buffer size fits i32");
            while self.provided.len() < Self::recv_budget(pool) {
                let Some(buf) = pool.try_stage() else { break };
                let bid = u16::try_from(buf.as_u32()).expect("checked capacity above");
                let addr = pool.bytes_mut(buf).as_mut_ptr();
                let id = self.ops.add(OpState::Provide { buf });
                self.provided.insert(bid, buf);
                // One SQE per buffer: pool buffers are individually boxed
                // (not one contiguous region), so nbufs > 1 cannot describe
                // them.
                let entry =
                    opcode::ProvideBuffers::new(addr, len, 1, BGID, bid).build().user_data(id);
                self.backlog_sqe(entry);
            }
        }
        #[cfg(debug_assertions)]
        self.recvs.judge(judge_recv);
        while self.recv_buffer_free(pool) {
            let Some((fd, arm)) = self.recvs.resume_oldest() else { break };
            let token = arm.token;
            self.arm_recv_sqe(fd, token, pool);
        }
    }

    /// Whether a receive armed now would find a buffer.
    fn recv_buffer_free(&self, pool: &BufferPool) -> bool {
        if self.caps.multishot_recv { !self.provided.is_empty() } else { pool.available() > 0 }
    }

    /// The op that `fd`'s arm named has ended: the receive is armed again,
    /// waits for a buffer, or is over.
    fn settle_recv(
        &mut self,
        fd: RawFd,
        token: CompletionToken,
        after: AfterRecv,
        pool: &mut BufferPool,
    ) {
        let Some(arm) = self.recvs.get_mut(fd) else { return };
        if arm.disarmed {
            return;
        }
        match after {
            // A dry pool degrades to the PollDry watch internally.
            AfterRecv::GoesOn => self.arm_recv_sqe(fd, token, pool),
            AfterRecv::Waits => self.recvs.pause(fd),
            AfterRecv::Over => arm.disarmed = true,
        }
    }

    fn apply_ops(&mut self, pool: &mut BufferPool, out: &mut Vec<Completion>) {
        let ops = core::mem::take(&mut self.pending_ops);
        for op in ops {
            match op {
                IoOp::AcceptArm { listener, token } => {
                    // Idempotent while an SQE is in flight (two multishot
                    // arms would double-deliver); a parked arm resumes.
                    match self.accepts.get_mut(&listener) {
                        Some(arm) if arm.op_id.is_some() => arm.token = token,
                        Some(_) => self.arm_accept_sqe(listener, token),
                        None => {
                            self.accepts
                                .insert(listener, AcceptArm { token, op_id: None, parked: None });
                            self.arm_accept_sqe(listener, token);
                        }
                    }
                }
                IoOp::RecvArm { fd, token } => {
                    // One receive an arm (ADR-0179 D3): a second would be in
                    // flight with nothing to name it, and end the stream twice.
                    let armed = |arm: &RecvArm| arm.op_id.is_some() && !arm.disarmed;
                    // Canary: the arm is made again over its live receive.
                    let again = cfg!(inf_canary_recv_armed_twice);
                    if !again && self.recvs.get(fd).is_some_and(armed) {
                        continue;
                    }
                    // The arm in its place has no receive in flight, or a disarm's cancel ends it.
                    self.recvs.insert(fd, RecvArm { token, op_id: None, disarmed: false });
                    self.arm_recv_sqe(fd, token, pool);
                }
                IoOp::RecvDisarm { fd } => {
                    self.recvs.resume(fd);
                    let Some(arm) = self.recvs.get_mut(fd) else { continue };
                    arm.disarmed = true;
                    if let Some(op_id) = arm.op_id {
                        self.cancel(op_id);
                    }
                }
                IoOp::Send { fd, buf, len, token } => {
                    if len as usize > pool.buf_size() {
                        out.push(Completion {
                            token,
                            result: CompletionResult::Error { errno: libc::EINVAL, buf: Some(buf) },
                        });
                        continue;
                    }
                    let addr = pool.bytes(buf).as_ptr();
                    let id = self.ops.add_send(SendOp { fd, token, buf, len, written: 0 });
                    self.backlog_sqe(opcode::Send::new(Fd(fd), addr, len).build().user_data(id));
                }
                IoOp::Close { fd, token } => self.close_fd(fd, token, out),
                IoOp::LogWrite { fd, offset, data, token, barrier } => {
                    self.arm_log_write(fd, offset, data, token, 0, barrier);
                }
                IoOp::Fdatasync { fd, token } => {
                    self.queue_sync(fd, types::FsyncFlags::DATASYNC, token);
                }
                IoOp::TierRead { fd, offset, buf, token } => {
                    self.arm_tier_read(fd, offset, buf, token, 0);
                }
                IoOp::TierOpen { dir, name, mode, token } => {
                    self.queue_openat(dir, name, libc::O_RDONLY, mode, OpState::TierOpen { token });
                }
                IoOp::TierCreate { dir, name, mode, token } => {
                    self.queue_openat(dir, name, CREATE_NEW, mode, OpState::TierCreate { token });
                }
                IoOp::DirSync { fd, token } => self.queue_dir_sync(fd, token),
            }
        }
    }

    /// Cancels every socket operation in flight on `fd`, for each holds a file
    /// reference that would strand it, then closes it. `Closed` is held until
    /// the sends this close cancelled resolve, so their buffers return first.
    /// Sends are charged to THIS close by its op id: the number is free for
    /// the next accept the moment the close runs, and a send already charged
    /// to an earlier close of the number belongs to that connection.
    fn close_fd(&mut self, fd: RawFd, token: CompletionToken, out: &mut Vec<Completion>) {
        let close_id = self.ops.add(OpState::Close);
        let accept = self.accepts.remove(&fd).and_then(|arm| arm.op_id);
        let recv = self.recvs.remove(fd).and_then(|arm| arm.op_id);
        for op in [accept, recv].into_iter().flatten() {
            self.cancel(op);
        }
        let backlog = &mut self.backlog;
        let sends_left = self.ops.charge_sends(fd, close_id, |send, cancel| {
            let first = opcode::AsyncCancel::new(send).build().user_data(cancel);
            backlog.push_back(SqeChain { first, linked: None });
        });
        let wait = CloseWait { token, close_seen: false, close_result: 0, sends_left };
        self.closing.insert(close_id, wait);
        self.backlog_sqe(opcode::Close::new(Fd(fd)).build().user_data(close_id));
        // Canary: `Closed` is posted as the close is queued, ahead of the
        // completions the next reap brings.
        if cfg!(inf_canary_close_posts_closed_early)
            && let Some(wait) = self.closing.remove(&close_id)
        {
            out.push(Completion { token: wait.token, result: CompletionResult::Closed });
        }
    }

    /// Emit `Closed` once the close CQE arrived and none of the sends it
    /// cancelled remain.
    fn maybe_finish_close(&mut self, close_id: u64, out: &mut Vec<Completion>) {
        let Some(wait) = self.closing.get(&close_id) else { return };
        if !wait.close_seen || wait.sends_left > 0 {
            return;
        }
        let wait = self.closing.remove(&close_id).expect("checked above");
        out.push(Completion {
            token: wait.token,
            result: if wait.close_result >= 0 {
                CompletionResult::Closed
            } else {
                CompletionResult::Error { errno: -wait.close_result, buf: None }
            },
        });
        // close(2) releases the descriptor even when it reports an error.
        self.resume_exhausted_accepts();
    }

    /// Retire `id` from the recv arm on `fd` if that arm names it; false
    /// when the arm belongs to another op (a successor on a recycled fd
    /// number, or no arm at all).
    fn release_recv_arm(&mut self, fd: RawFd, id: u64) -> bool {
        match self.recvs.get_mut(fd) {
            Some(arm) if arm.op_id == Some(id) => {
                arm.op_id = None;
                true
            }
            _ => false,
        }
    }

    /// A debug build's scan: a close would find every operation
    /// in flight on its descriptor, and waits for the sends charged to it.
    #[cfg(debug_assertions)]
    fn judge_operations(&self) {
        let charged = self.ops.judge(|id, state| match state {
            OpState::Accept { listener, .. } => {
                self.accepts.get(listener).is_some_and(|arm| arm.op_id == Some(id))
            }
            OpState::RecvMulti { fd, .. }
            | OpState::RecvOneshot { fd, .. }
            | OpState::PollDry { fd, .. } => {
                self.recvs.get(*fd).is_some_and(|arm| arm.op_id == Some(id))
            }
            OpState::Send(..)
            | OpState::Close
            | OpState::Cancel { .. }
            | OpState::Provide { .. }
            | OpState::WakeWatch
            | OpState::LogWrite { .. }
            | OpState::LogFsync { .. }
            | OpState::TierRead { .. }
            | OpState::TierOpen { .. }
            | OpState::TierCreate { .. } => false,
        });
        let awaited: usize = self.closing.values().map(|wait| wait.sends_left as usize).sum();
        debug_assert!(
            cfg!(inf_canary_close_posts_closed_early) || awaited == charged,
            "charged-send-drift: {charged} sends are charged, and the closes wait for {awaited}"
        );
    }

    /// A send charged to a close resolved: one fewer to wait for.
    fn send_resolved(&mut self, closing: Option<u64>, out: &mut Vec<Completion>) {
        let Some(close_id) = closing else { return };
        if let Some(wait) = self.closing.get_mut(&close_id) {
            wait.sends_left = wait.sends_left.saturating_sub(1);
        }
        self.maybe_finish_close(close_id, out);
    }

    fn dispatch_cqe(
        &mut self,
        id: u64,
        result: i32,
        flags: u32,
        pool: &mut BufferPool,
        out: &mut Vec<Completion>,
    ) {
        if cqueue::more(flags) {
            // Multishot CQE stream: state stays until the final (!more) CQE.
            self.dispatch_multishot_cqe(id, result, flags, pool, out);
            return;
        }
        let Some(state) = self.ops.remove(id) else { return };
        self.dispatch_terminal_cqe(id, state, result, flags, pool, out);
    }

    /// Non-terminal multishot CQE (`F_MORE` set): the op stays armed.
    fn dispatch_multishot_cqe(
        &mut self,
        id: u64,
        result: i32,
        flags: u32,
        pool: &mut BufferPool,
        out: &mut Vec<Completion>,
    ) {
        enum Multi {
            Accept(CompletionToken),
            Recv(CompletionToken),
        }
        // Copy out what the arm needs; the borrow must end before the
        // `&mut self` payload handlers run.
        let multi = match self.ops.get(id) {
            Some(OpState::Accept { token, .. }) => Multi::Accept(*token),
            Some(OpState::RecvMulti { token, .. }) => Multi::Recv(*token),
            _ => return,
        };
        match multi {
            Multi::Accept(token) => {
                if result >= 0 {
                    set_nonblocking(result);
                    out.push(Completion {
                        token,
                        result: CompletionResult::Accepted { fd: result },
                    });
                }
            }
            Multi::Recv(token) => {
                // The op goes on, so its arm stands as it is whatever this one brought.
                self.handle_recv_payload(false, token, result, flags, pool, out);
            }
        }
    }

    /// Terminal CQE: the op id is retired; multishot ops may re-arm. An
    /// arm is touched only by the op it currently names (`id`): a
    /// predecessor's final CQE on a recycled fd number must not clear or
    /// re-arm the successor's arm.
    fn dispatch_terminal_cqe(
        &mut self,
        id: u64,
        state: OpState,
        result: i32,
        flags: u32,
        pool: &mut BufferPool,
        out: &mut Vec<Completion>,
    ) {
        match state {
            OpState::Accept { listener, token } => {
                let owns_arm = self.release_accept_arm(listener, id);
                if result == -libc::ECANCELED {
                    // A close alone cancels an accept, and takes its arm. An
                    // arm that names it still asked for no cancel: the
                    // kernel's own, as in `AfterRecv::failed`.
                    if owns_arm {
                        self.arm_accept_sqe(listener, token);
                    }
                    return;
                }
                if result >= 0 {
                    set_nonblocking(result);
                    out.push(Completion {
                        token,
                        result: CompletionResult::Accepted { fd: result },
                    });
                    // Multishot ended (or oneshot fired): re-arm while armed.
                    if owns_arm {
                        self.arm_accept_sqe(listener, token);
                    }
                    return;
                }
                // The shared table (driver.rs): a transient failure re-arms
                // silently; exhaustion and a broken listener deliver one
                // `Error` and PARK the arm — never a re-arm into the same
                // failure on the next submit (F-L11-02).
                let class = classify_accept_errno(-result);
                match class {
                    AcceptFailure::Transient => {
                        if owns_arm {
                            self.arm_accept_sqe(listener, token);
                        }
                    }
                    AcceptFailure::Exhausted | AcceptFailure::Broken => {
                        if let Some(arm) = self.accepts.get_mut(&listener).filter(|_| owns_arm) {
                            arm.parked = Some(class);
                        }
                        out.push(Completion {
                            token,
                            result: CompletionResult::Error { errno: -result, buf: None },
                        });
                    }
                }
            }
            OpState::RecvMulti { fd, token } => {
                let owns_arm = self.release_recv_arm(fd, id);
                let after = self.handle_recv_payload(owns_arm, token, result, flags, pool, out);
                // Canary: a zero result, the end of stream, re-arms the receive too.
                #[cfg(inf_canary_uring_eof_rearms)]
                let after =
                    if after == AfterRecv::Over && result == 0 { AfterRecv::GoesOn } else { after };
                if owns_arm {
                    self.settle_recv(fd, token, after, pool);
                }
            }
            OpState::RecvOneshot { fd, token, buf } => {
                let owns_arm = self.release_recv_arm(fd, id);
                if result >= 0 {
                    out.push(Completion {
                        token,
                        result: CompletionResult::Recv { buf, len: result as u32 },
                    });
                } else {
                    // Cancelled/errored before data: the lease unwinds
                    // internally; the consumer never owned this buffer.
                    pool.release(buf);
                    if result != -libc::ECANCELED {
                        out.push(Completion {
                            token,
                            result: CompletionResult::Error { errno: -result, buf: None },
                        });
                    }
                }
                let after = match result {
                    1.. => AfterRecv::GoesOn,
                    0 => AfterRecv::Over,
                    _ => AfterRecv::failed(-result),
                };
                if owns_arm {
                    self.settle_recv(fd, token, after, pool);
                }
            }
            OpState::PollDry { fd, token } => {
                if !self.release_recv_arm(fd, id) {
                    return;
                }
                if self.recvs.get(fd).is_none_or(|arm| arm.disarmed) {
                    return;
                }
                if result < 0 {
                    if result != -libc::ECANCELED {
                        out.push(Completion {
                            token,
                            result: CompletionResult::Error { errno: -result, buf: None },
                        });
                    }
                    self.settle_recv(fd, token, AfterRecv::failed(-result), pool);
                    return;
                }
                // Readable while we had no buffer: deliver if one freed up;
                // otherwise THIS is the honest RecvDropped moment — data is
                // pending and the pool is dry. Auto-resume on release.
                match pool.try_lease(LeaseKind::Recv) {
                    Some(buf) => self.arm_oneshot_recv(fd, token, buf, pool),
                    None => {
                        out.push(Completion { token, result: CompletionResult::RecvDropped });
                        self.settle_recv(fd, token, AfterRecv::Waits, pool);
                    }
                }
            }
            OpState::Send(SendOp { fd, token, buf, len, written }, held) => {
                let closing = self.ops.end_send(fd, held);
                if result >= 0 {
                    let written = written + result as u32;
                    if written < len && closing.is_none() {
                        // Short write: resubmit the remainder; the op id is
                        // re-allocated, the buffer stays consumer-owned.
                        let addr = pool.bytes(buf)[written as usize..].as_ptr();
                        let id = self.ops.add_send(SendOp { fd, token, buf, len, written });
                        self.backlog_sqe(
                            opcode::Send::new(Fd(fd), addr, len - written).build().user_data(id),
                        );
                        return;
                    }
                    if written < len {
                        // Short write reaped after its close was queued: the
                        // remainder must never go out on a number that may
                        // already be the next connection's. Cancelled, as
                        // the close contract says.
                        out.push(Completion {
                            token,
                            result: CompletionResult::Error {
                                errno: libc::ECANCELED,
                                buf: Some(buf),
                            },
                        });
                    } else {
                        out.push(Completion { token, result: CompletionResult::Sent { buf } });
                    }
                } else {
                    let errno = if result == -libc::ECANCELED { libc::ECANCELED } else { -result };
                    out.push(Completion {
                        token,
                        result: CompletionResult::Error { errno, buf: Some(buf) },
                    });
                }
                self.send_resolved(closing, out);
            }
            OpState::Close => {
                if let Some(wait) = self.closing.get_mut(&id) {
                    wait.close_seen = true;
                    wait.close_result = result;
                }
                self.maybe_finish_close(id, out);
            }
            OpState::Cancel { op } => self.cancel_answered(op, result),
            OpState::WakeWatch => {
                // Drain the eventfd counter (nonblocking; EAGAIN = already
                // clear) and re-arm. Never surfaces as a consumer
                // completion — its job was ending the kernel park.
                if let Some(fd) = &self.wake_fd {
                    use std::os::fd::AsRawFd as _;
                    let mut counter = [0u8; 8];
                    // SAFETY: read(2) into a stack buffer of the stated
                    // length on an owned eventfd.
                    let _ = unsafe {
                        libc::read(fd.as_raw_fd(), counter.as_mut_ptr().cast(), counter.len())
                    };
                    self.arm_wake_watch();
                }
            }
            OpState::Provide { buf } => {
                if result < 0 {
                    // Group rejected the buffer: unwind the staging.
                    let bid = u16::try_from(buf.as_u32()).expect("provided bids are u16");
                    self.provided.remove(&bid);
                    pool.unstage(buf);
                }
            }
            OpState::LogWrite { fd, token, data, offset, written, fsync, write_through } => {
                if result > 0 || (result == 0 && data.len() == written) {
                    let written = written + result as u32;
                    if written < data.len() {
                        // Short write: the already-linked fdatasync would
                        // cover a prefix only — supersede it; the remainder
                        // re-links a fresh sync (ADR-0013 D1). A write-
                        // through remainder stays write-through.
                        let fsync_token = fsync.map(|(ft, fid)| {
                            self.ops.supersede_sync(fid);
                            ft
                        });
                        let barrier = match fsync_token {
                            Some(fsync_token) => WriteBarrier::LinkedFsync { fsync_token },
                            None if write_through => WriteBarrier::WriteThrough,
                            None => WriteBarrier::None,
                        };
                        self.arm_log_write(fd, offset, data, token, written, barrier);
                        return;
                    }
                    out.push(Completion { token, result: CompletionResult::LogWritten });
                } else {
                    // Zero-progress writes on a non-empty range cannot
                    // happen on a healthy fd; surface them as EIO rather
                    // than resubmitting forever.
                    let errno = match result {
                        0 => libc::EIO,
                        r if r == -libc::ECANCELED => libc::ECANCELED,
                        r => -r,
                    };
                    // The linked fdatasync (if any, not superseded) is
                    // cancelled by the kernel and surfaces ECANCELED on its
                    // own token — no sync-past-failed-write.
                    out.push(Completion {
                        token,
                        result: CompletionResult::Error { errno, buf: None },
                    });
                }
            }
            OpState::LogFsync { token, superseded } => {
                if superseded {
                    // Stale sync from a short-write chain: the consumer
                    // token now belongs to the re-linked sync.
                    return;
                }
                if result >= 0 {
                    out.push(Completion { token, result: CompletionResult::Synced });
                } else {
                    let errno = if result == -libc::ECANCELED { libc::ECANCELED } else { -result };
                    out.push(Completion {
                        token,
                        result: CompletionResult::Error { errno, buf: None },
                    });
                }
            }
            OpState::TierOpen { token } | OpState::TierCreate { token } => {
                let result = if result >= 0 {
                    CompletionResult::TierOpened { fd: result }
                } else {
                    CompletionResult::Error { errno: -result, buf: None }
                };
                out.push(Completion { token, result });
            }
            OpState::TierRead { fd, token, buf, offset, got } => {
                if result > 0 {
                    let got = got + result as u32;
                    if got < buf.len() {
                        // Short read: resubmit the remainder in place.
                        self.arm_tier_read(fd, offset, buf, token, got);
                        return;
                    }
                    out.push(Completion { token, result: CompletionResult::TierRead });
                } else {
                    // result == 0 is EOF inside the flushed range — tier
                    // reads never overrun the file, so a short file is
                    // corruption, not a condition (the op contract).
                    let errno = match result {
                        0 => libc::EIO,
                        r if r == -libc::ECANCELED => libc::ECANCELED,
                        r => -r,
                    };
                    out.push(Completion {
                        token,
                        result: CompletionResult::Error { errno, buf: None },
                    });
                }
            }
        }
    }

    /// Shared recv-payload handling for multishot CQEs (terminal or not), and
    /// what the CQE leaves its arm to do if it was the op's last. `owns_arm`:
    /// the CQE ends the op that its descriptor's arm names. A predecessor's
    /// stream on a recycled number delivers its payload alone, and speaks for
    /// no arm.
    fn handle_recv_payload(
        &mut self,
        owns_arm: bool,
        token: CompletionToken,
        result: i32,
        flags: u32,
        pool: &mut BufferPool,
        out: &mut Vec<Completion>,
    ) -> AfterRecv {
        if result >= 0 {
            let Some(bid) = cqueue::buffer_select(flags) else {
                // EOF without a buffer (result == 0): the contract
                // delivers EOF as a zero-length Recv with a buffer, so
                // lease one; if dry, pause — EOF re-delivers on resume.
                debug_assert_eq!(result, 0, "data CQE without buffer flag");
                let leased = pool.try_lease(LeaseKind::Recv);
                let after = if leased.is_some() { AfterRecv::Over } else { AfterRecv::Waits };
                let result = match leased {
                    Some(buf) => CompletionResult::Recv { buf, len: 0 },
                    None => CompletionResult::RecvDropped,
                };
                out.push(Completion { token, result });
                return after;
            };
            // Buffer leaves the kernel group; custody → consumer.
            let buf = self
                .provided
                .remove(&bid)
                .expect("kernel returned a bid this driver never provided");
            pool.promote_staged(buf);
            out.push(Completion {
                token,
                result: CompletionResult::Recv { buf, len: result as u32 },
            });
            return if result > 0 { AfterRecv::GoesOn } else { AfterRecv::Over };
        }
        if result == -libc::ENOBUFS {
            if owns_arm {
                out.push(Completion { token, result: CompletionResult::RecvDropped });
            }
            return AfterRecv::Waits;
        }
        if result != -libc::ECANCELED {
            out.push(Completion {
                token,
                result: CompletionResult::Error { errno: -result, buf: None },
            });
        }
        AfterRecv::failed(-result)
    }
}

impl HoldsRing for UringDriver {
    fn pin(&self, _seal: &LoopSeal) -> Option<&Pinned> {
        self.pinned.as_ref()
    }

    fn release_hold(&mut self, _seal: &LoopSeal) -> CellMemory {
        // Canary: a clean stop leaves the hold to the ring's teardown.
        let kept = cfg!(inf_canary_release_missing) || self.holds_file_op();
        if !kept {
            self.give_hold_back();
        }
        if self.ops.is_over_cell_memory() { CellMemory::InFlight } else { CellMemory::Free }
    }
}

impl BackendDriver for UringDriver {
    fn push(&mut self, op: IoOp) {
        self.pending_ops.push(op);
    }

    fn submit_and_reap(
        &mut self,
        pool: &mut BufferPool,
        wait: Wait,
        out: &mut Vec<Completion>,
    ) -> io::Result<usize> {
        let before = out.len();
        self.stats = SubmitStats::default();
        let last_earlier = self.ops.last_id();
        self.apply_ops(pool, out);
        self.replenish_and_resume(pool);
        let mut reaped = Reaped::new();
        self.flush_backlog(&mut reaped)?;

        // ONE io_uring_enter for everything queued (+ the wait). DEFER_TASKRUN
        // posts CQEs only on a GETEVENTS enter, so the non-blocking paths use
        // `enter_for_ready` (plain submit() would stall them until a park).
        // A completion the flush reaped waits for its dispatch, so it
        // satisfies the wait as one in `out` does.
        // Canary: the turn parks over what its flush reaped.
        let undispatched = !cfg!(inf_canary_ring_parks_over_reaped) && !reaped.is_empty();
        let already_satisfied = undispatched || out.len() > before;
        let entered = match wait {
            Wait::Park { timeout: Some(d) } if !already_satisfied => {
                let ts = types::Timespec::new().sec(d.as_secs()).nsec(d.subsec_nanos());
                let args = types::SubmitArgs::new().timespec(&ts);
                self.ring.submitter().submit_with_args(1, &args)
            }
            Wait::Park { timeout: None } if !already_satisfied => {
                self.ring.submitter().submit_and_wait(1)
            }
            Wait::Poll | Wait::Park { .. } => self.enter_for_ready(),
        };
        self.count_enter(entered)?;
        self.harvest(&mut reaped, last_earlier)?;
        #[cfg(debug_assertions)]
        let posted = reaped.len() as u64;
        // Canary: the turn's completions are dispatched last first.
        #[cfg(inf_canary_uring_cqe_order_reversed)]
        let reaped = reaped.into_iter().rev();
        for (id, result, flags) in reaped {
            self.dispatch_cqe(id, result, flags, pool, out);
        }
        // Re-arms/replenishes triggered by CQEs ride the next submit (L3).
        #[cfg(debug_assertions)]
        if self.scan.is_paid_by(self.ops.last_id() - last_earlier + posted, self.ops.len()) {
            self.judge_operations();
        }

        let produced = out.len() - before;
        self.stats.cqes = produced as u64;
        Ok(produced)
    }

    fn register_pool(&mut self, pool: &mut BufferPool) -> io::Result<()> {
        // Fixed-buffer registration: enumerate stable addresses by leasing
        // the whole pool once (ids are dense), then releasing.
        let count = pool.capacity();
        let mut ids = Vec::with_capacity(count);
        let mut iovecs = Vec::with_capacity(count);
        for _ in 0..count {
            let id = pool.try_lease(LeaseKind::Recv).expect("pool fully free at registration");
            ids.push(id);
        }
        for &id in &ids {
            let bytes = pool.bytes_mut(id);
            iovecs.push(libc::iovec { iov_base: bytes.as_mut_ptr().cast(), iov_len: bytes.len() });
        }
        // SAFETY: iovecs describe pool-owned boxed slices whose addresses
        // are stable for the pool's lifetime (inf-alloc invariant); the
        // kernel may read/write them only through ops we issue.
        let registered = unsafe { self.ring.submitter().register_buffers(&iovecs) };
        for id in ids {
            pool.release(id);
        }
        // Registration failure (RLIMIT_MEMLOCK, old kernel) degrades the
        // capability rather than failing boot — the data path uses plain
        // Send/Recv at M0 either way (fixed-buffer data path is an A3-tier
        // measured follow-up).
        self.caps.fixed_buffers = registered.is_ok();
        Ok(())
    }

    fn register_tier_pool(&mut self, pool: &mut AlignedPool) -> io::Result<()> {
        // The recv-pool registration above is a capability probe (no op
        // consumes fixed send/recv buffers); io_uring has ONE registered-
        // buffer table, so the cold-read pool takes it over (M4-S08).
        if self.caps.fixed_buffers {
            let _ = self.ring.submitter().unregister_buffers();
        }
        let buf_size = pool.buf_size();
        let count = pool.capacity();
        assert!(count <= usize::from(u16::MAX), "fixed-buffer indices are u16");
        let mut base = 0usize;
        let mut iovecs = Vec::with_capacity(count);
        for (i, bytes) in pool.buffers_mut().enumerate() {
            if i == 0 {
                base = bytes.as_ptr() as usize;
            }
            iovecs.push(libc::iovec { iov_base: bytes.as_mut_ptr().cast(), iov_len: bytes.len() });
        }
        // SAFETY: iovecs describe the pool's single live allocation,
        // address-stable for the pool's lifetime (inf-alloc invariant);
        // the kernel reads/writes them only through TierRead ops whose
        // buffers the in-flight table keeps leased until terminal
        // completion.
        let registered = unsafe { self.ring.submitter().register_buffers(&iovecs) };
        match registered {
            Ok(()) => {
                self.tier_fixed = Some(TierFixed { base, buf_size, count });
                self.caps.fixed_buffers = true;
            }
            Err(_) => {
                // Degrade (RLIMIT_MEMLOCK, old kernel): plain positional
                // reads stay correct; the probe table is gone either way.
                self.tier_fixed = None;
                self.caps.fixed_buffers = false;
            }
        }
        Ok(())
    }

    fn capabilities(&self) -> Capabilities {
        self.caps
    }

    fn submit_stats(&self) -> SubmitStats {
        self.stats
    }
}

impl core::fmt::Debug for UringDriver {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "UringDriver {{ caps: {:?}, in_kernel: {}, provided_held: {} }}",
            self.caps,
            self.ops.len(),
            self.provided.len()
        )
    }
}

fn set_nonblocking(fd: RawFd) {
    // SAFETY: fcntl on an fd the kernel just handed us; failure leaves it
    // blocking, which is harmless under uring (ops are async regardless).
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
    set_nodelay(fd);
}

/// Replies are usually sub-MSS; without NODELAY the Nagle timer + delayed
/// ACK serialize pipelined round-trips at ~40 ms (measured by the echo
/// bench). Accepted sockets are TCP at M0; failure (non-TCP fd) is ignored.
fn set_nodelay(fd: RawFd) {
    let one: libc::c_int = 1;
    // SAFETY: setsockopt with a valid int pointer on a live fd.
    unsafe {
        libc::setsockopt(
            fd,
            libc::IPPROTO_TCP,
            libc::TCP_NODELAY,
            (&raw const one).cast(),
            size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
}

/// One `io_uring_setup` and the maps of its ring.
fn build_ring(builder: &io_uring::Builder, entries: RingEntries) -> io::Result<IoUring> {
    // Canary: the second ring this process asks for is refused, once.
    #[cfg(inf_canary_ring_refused)]
    {
        static ASKED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        if ASKED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 1 {
            return Err(io::Error::from_raw_os_error(libc::ENOMEM));
        }
    }
    builder.build(entries.submissions())
}

/// Whether the driver arms the multishot accept on a kernel: from 6.15 (ADR-0179 A1.1).
/// The kernel has had it since 5.19, but a full completion queue ends such an accept, and
/// two faults then lose the accepted socket. 6.1.54–78, 6.5.3–13, 6.6.0–17 and 6.7.0–5
/// answer another number in its place, a descriptor the process may have open for something
/// else. An accept that finds its connections waiting as it is armed is answered `ECANCELED`
/// up to 6.12.23, 6.13.11 and 6.14.2, with 6.8 to 6.11 whole; the driver reads that as its
/// own cancel, and the listener accepts no more. A release string does not tell a repaired
/// point release from another. Below 6.15 the accept is one-shot, a connection a listener a
/// turn.
fn multishot_accept_from(kernel: (u32, u32)) -> bool {
    // Canary: the multishot accept starts where the kernel first had it.
    let first = if cfg!(inf_canary_multishot_accept_early) { (5, 19) } else { (6, 15) };
    kernel >= first
}

/// `uname -r` major.minor for feature gates the probe can't express.
fn kernel_version() -> (u32, u32) {
    // SAFETY: utsname is plain-old-data; uname fills it or fails.
    let mut uts: libc::utsname = unsafe { core::mem::zeroed() };
    // SAFETY: passing a valid out-pointer.
    if unsafe { libc::uname(&mut uts) } != 0 {
        return (0, 0);
    }
    // `c` is `c_char`: `i8` on x86_64 (so `as u8` reinterprets the byte) but
    // `u8` on aarch64 (so `as u8` is identity, which clippy flags). The chain
    // is correct on both; allow the no-op cast on platforms where it's a no-op.
    #[allow(clippy::unnecessary_cast)]
    let release = uts.release.iter().take_while(|&&c| c != 0).map(|&c| c as u8 as char);
    let text: String = release.collect();
    let mut parts = text.split(['.', '-']);
    let major = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    let minor = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    (major, minor)
}

#[cfg(test)]
#[path = "uring_recv_tests.rs"]
mod uring_recv_tests;

#[cfg(test)]
#[path = "uring_kernel_tests.rs"]
mod uring_kernel_tests;

#[cfg(test)]
mod tests {
    //! The decoder's table (ADR-0209 D2). Each row's expected config is
    //! written from the predicates the driver read the environment with
    //! before the decoder existed: a variable selects when the lookup holds
    //! its exact name, whatever its value. The lookup is a fixed list, never
    //! the process environment. Then what a turn's allowance takes from an
    //! enter (ADR-0007 A1.1), at each of its bounds; a cancel that missed; what the end of an
    //! accept and of a close's parts say; the operations a close leaves alone; and the sends in
    //! flight by descriptor, against a plain list.
    use std::cell::Cell;
    use std::ffi::OsString;
    use std::io::Write;
    use std::os::fd::{AsRawFd, IntoRawFd};
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::net::UnixStream;

    use inf_alloc::{BufferPool, LeaseKind};
    use inf_foundation::{DirFd, FileOffset, TierIoMode};

    use super::{
        AcceptArm, HARVEST_BYTES_MAX, HARVEST_COMPLETIONS_MAX, HarvestAllowance, OpState, OpTable,
        PaidHarvest, RecvArm, RingMode, SendOp, SetupFlags, SubmitPolicy, TASK_WORK_CUT,
        UringConfig, UringDriver, multishot_accept_from, opcode, ops,
    };
    use crate::driver::{
        AcceptFailure, BackendDriver, CompletionResult, IoOp, RawFd, StableBytes, StableBytesMut,
        StableName, Wait, WriteBarrier,
    };
    use crate::limits::SEND_LISTS;
    use crate::ring::RingEntries;
    use crate::token::{CompletionToken, TokenClass};

    const DEGRADED: &str = "INF_URING_FORCE_DEGRADED";
    const NO_DEFER: &str = "INF_URING_NO_DEFER_TASKRUN";
    const PER_OP: &str = "INF_URING_SUBMIT_PER_OP";

    /// A lookup's fixed contents: each variable's name and value bytes.
    type Vars = Vec<(&'static str, Vec<u8>)>;

    fn config(mode: RingMode, setup: SetupFlags, submit: SubmitPolicy) -> UringConfig {
        UringConfig { mode, setup, submit }
    }

    #[test]
    fn the_multishot_accept_starts_at_six_fifteen() {
        for kernel in [(5, 15), (5, 19), (6, 1), (6, 6), (6, 8), (6, 12), (6, 14)] {
            assert!(!multishot_accept_from(kernel), "multishot accept below 6.15: {kernel:?}");
        }
        for kernel in [(6, 15), (6, 18), (7, 0)] {
            assert!(multishot_accept_from(kernel), "one-shot accept on {kernel:?}");
        }
    }

    fn ring(mode: RingMode, setup: SetupFlags) -> UringDriver {
        let config = config(mode, setup, SubmitPolicy::Batched);
        UringDriver::new(RingEntries::of::<64>(), config).expect("a ring")
    }

    /// A cancel that names nobody stands for one that looked while its receive was queued to run
    /// again: the kernel answers `ENOENT`, and the receive goes on. It is asked again, once, and
    /// the receive ends.
    #[test]
    fn a_cancel_that_missed_is_asked_again() {
        use {RingMode::*, SetupFlags::*};
        for (mode, setup) in [
            (Probed, DeferTaskrun),
            (Probed, NoDeferTaskrun),
            (Degraded, DeferTaskrun),
            (Degraded, NoDeferTaskrun),
        ] {
            let mut driver = ring(mode, setup);
            let mut pool = BufferPool::new(8, 64);
            let (ours, _peer) = UnixStream::pair().expect("a pair");
            let fd = ours.as_raw_fd();
            let mut turn = |driver: &mut UringDriver| {
                let mut out = Vec::new();
                driver.submit_and_reap(&mut pool, Wait::Poll, &mut out).expect("a turn");
                assert!(out.is_empty(), "{mode:?}, {setup:?}: nobody sent: {out:?}");
            };
            turn(&mut driver);
            driver.push(IoOp::RecvArm { fd, token: CompletionToken::new(TokenClass::Recv, 1, 0) });
            turn(&mut driver);
            let arm = driver.recvs.get(fd).expect("an arm");
            let receive = arm.op_id.expect("a receive in flight");
            driver.recvs.remove(fd).expect("its arm");
            let missed = driver.ops.add_cancel(receive);
            driver.backlog_sqe(opcode::AsyncCancel::new(u64::MAX).build().user_data(missed));
            turn(&mut driver);
            assert_eq!(
                driver.uring_cancels_missed(),
                1,
                "{mode:?}, {setup:?}: the receive outlived it"
            );
            for _ in 0..2 {
                turn(&mut driver);
            }
            assert!(
                !driver.ops.contains(receive),
                "{mode:?}, {setup:?}: the missed receive holds its descriptor"
            );
            assert_eq!(driver.uring_cancels_missed(), 1, "{mode:?}, {setup:?}: asked again once");
            // The kernel's answer to a cancel that comes after the end is the same, and is no miss.
            let in_flight = driver.ops.len();
            driver.cancel(receive);
            turn(&mut driver);
            assert_eq!(driver.uring_cancels_missed(), 1, "{mode:?}, {setup:?}: it had ended");
            assert_eq!(driver.ops.len(), in_flight, "{mode:?}, {setup:?}: and is not asked again");
        }
    }

    /// An accept that ends arms its listener again, or parks it, where the arm names it: one that
    /// the kernel cancels unasked too, for its consumer is told nothing and retries on an error
    /// alone. Where the number is another listener's by then, it touches nothing of that one's.
    #[test]
    fn an_accept_that_ends_answers_for_its_own_arm_alone() {
        const LISTENER: RawFd = 900;
        let (accepted, _peer) = UnixStream::pair().expect("a pair");
        // How it ended: whether its own arm is armed again, and what parks it.
        for (slot, (result, again, parked)) in (0..).zip([
            (accepted.as_raw_fd(), true, None),
            (-libc::ECONNABORTED, true, None),
            (-libc::EMFILE, false, Some(AcceptFailure::Exhausted)),
            (-libc::EBADF, false, Some(AcceptFailure::Broken)),
            (-libc::ECANCELED, true, None),
        ]) {
            let token = CompletionToken::new(TokenClass::Accept, slot, 0);
            for own in [true, false] {
                let mut driver = ring(RingMode::Probed, SetupFlags::DeferTaskrun);
                let mut pool = BufferPool::new(8, 64);
                // The arm of a listener, and of the next one on its number: replaced whole.
                let mut ended = 0;
                for _ in 0..if own { 1 } else { 2 } {
                    let arm = AcceptArm { token, op_id: None, parked: None };
                    driver.accepts.insert(LISTENER, arm);
                    driver.arm_accept_sqe(LISTENER, token);
                    ended = if ended == 0 { driver.ops.last_id() } else { ended };
                }
                let named = driver.accepts[&LISTENER].op_id;
                let mut out = Vec::new();
                driver.dispatch_cqe(ended, result, 0, &mut pool, &mut out);
                let arm = &driver.accepts[&LISTENER];
                let expected = match (own, again) {
                    (false, _) => named,
                    (true, true) => Some(driver.ops.last_id()),
                    (true, false) => None,
                };
                assert_eq!(arm.op_id, expected, "{result}, own {own}: what the arm names");
                assert_eq!(arm.parked, parked.filter(|_| own), "{result}, own {own}: parked");
                assert_ne!(arm.op_id, Some(ended), "{result}, own {own}: it has ended");
                let in_flight = usize::from(expected.is_some());
                assert_eq!(driver.ops.len(), in_flight, "{result}, own {own}: one accept or none");
                if let Some(id) = expected {
                    let named = driver.ops.get(id);
                    let its =
                        matches!(named, Some(OpState::Accept { token: t, .. }) if *t == token);
                    assert!(its, "{result}, own {own}: it accepts for its listener's token");
                }
            }
        }
    }

    /// A parked arm names no accept, so none that ends starts one there: its consumer arms it. A
    /// closed listener's leaves no arm behind.
    #[test]
    fn an_accept_that_ends_arms_no_parked_and_no_closed_listener() {
        const LISTENER: RawFd = 900;
        let token = CompletionToken::new(TokenClass::Accept, 0, 0);
        for class in [Some(AcceptFailure::Exhausted), Some(AcceptFailure::Broken), None] {
            for result in [-libc::ECANCELED, -libc::ECONNABORTED] {
                let mut driver = ring(RingMode::Probed, SetupFlags::DeferTaskrun);
                if class.is_some() {
                    let parked = AcceptArm { token, op_id: None, parked: class };
                    driver.accepts.insert(LISTENER, parked);
                }
                let ended = driver.ops.add(OpState::Accept { listener: LISTENER, token });
                let mut out = Vec::new();
                driver.dispatch_cqe(ended, result, 0, &mut BufferPool::new(8, 64), &mut out);
                assert!(out.is_empty(), "{class:?}, {result}: {out:?}");
                assert_eq!(driver.ops.len(), 0, "{class:?}, {result}: an accept is started");
                let arm = driver.accepts.get(&LISTENER);
                assert_eq!(arm.and_then(|arm| arm.parked), class, "{result}");
            }
        }
    }

    /// Arming a receive makes one where none is in flight, or the one in flight was disarmed, and
    /// none beside a live one.
    #[test]
    fn a_receive_is_armed_where_no_live_one_stands() {
        const FD: RawFd = 900;
        let token = CompletionToken::new(TokenClass::Recv, 1, 0);
        for (in_flight, disarmed, armed) in
            [(false, false, true), (false, true, true), (true, true, true), (true, false, false)]
        {
            let mut driver = ring(RingMode::Probed, SetupFlags::DeferTaskrun);
            let op_id = in_flight.then(|| driver.ops.add(OpState::RecvMulti { fd: FD, token }));
            driver.recvs.insert(FD, RecvArm { token, op_id, disarmed });
            driver.push(IoOp::RecvArm { fd: FD, token });
            driver.apply_ops(&mut BufferPool::new(8, 64), &mut Vec::new());
            let row = format!("in flight {in_flight}, disarmed {disarmed}");
            assert_eq!(driver.ops.last_id(), u64::from(in_flight) + u64::from(armed), "{row}");
            let arm = driver.recvs.get(FD).expect("an arm");
            assert_eq!(arm.op_id, Some(driver.ops.last_id()), "{row}: the arm names the last");
            assert!(!arm.disarmed, "{row}: it stands armed");
        }
    }

    /// A connection with a receive and three sends in flight closes, and the table of operations is
    /// as before it came: each cancel's own entry is gone as well.
    #[test]
    fn a_closed_connection_leaves_no_operation_behind() {
        use {RingMode::*, SetupFlags::*};
        for (mode, setup) in
            [(Probed, DeferTaskrun), (Probed, NoDeferTaskrun), (Degraded, DeferTaskrun)]
        {
            let mut driver = ring(mode, setup);
            let mut pool = BufferPool::new(8, 64);
            let mut out = Vec::new();
            driver.submit_and_reap(&mut pool, Wait::Poll, &mut out).expect("a turn");
            driver.submit_and_reap(&mut pool, Wait::Poll, &mut out).expect("the pool stands ready");
            let before = driver.ops.len();
            let (mut ours, _peer) = UnixStream::pair().expect("a pair");
            ours.set_nonblocking(true).expect("non-blocking");
            while ours.write(&[0; 4_096]).is_ok() {}
            let fd = ours.into_raw_fd();
            driver.push(IoOp::RecvArm { fd, token: CompletionToken::new(TokenClass::Recv, 1, 0) });
            for slot in 0..3 {
                let buf = pool.try_lease(LeaseKind::Send).expect("a buffer");
                let token = CompletionToken::new(TokenClass::Send, slot, 0);
                driver.push(IoOp::Send { fd, buf, len: 64, token });
            }
            driver.submit_and_reap(&mut pool, Wait::Poll, &mut out).expect("a turn");
            assert!(out.is_empty(), "{mode:?}, {setup:?}: all four wait: {out:?}");
            driver.push(IoOp::Close { fd, token: CompletionToken::new(TokenClass::Close, 1, 0) });
            for _ in 0..4 {
                driver.submit_and_reap(&mut pool, Wait::Poll, &mut out).expect("a turn");
            }
            assert_eq!(out.len(), 4, "{mode:?}, {setup:?}: three sends and one Closed: {out:?}");
            assert_eq!(driver.ops.len(), before, "{mode:?}, {setup:?}: an entry is left");
            assert!(driver.closing.is_empty(), "{mode:?}, {setup:?}");
            assert!(driver.recvs.get(fd).is_none(), "{mode:?}, {setup:?}: its arm is left");
        }
    }

    /// The sync linked behind a log write that came up short covers a prefix, so it is said to
    /// nobody: the rest is written under a sync of its own, which has the token.
    #[test]
    fn a_short_log_writes_sync_is_never_said() {
        static FRAME: [u8; 8] = [7; 8];
        let [write, sync] = [TokenClass::LogWrite, TokenClass::Fsync]
            .map(|class| CompletionToken::new(class, 1, 0));
        let mut driver = ring(RingMode::Probed, SetupFlags::DeferTaskrun);
        let mut pool = BufferPool::new(8, 64);
        let mut out = Vec::new();
        // SAFETY: the bytes are a static's.
        let data = unsafe { StableBytes::new(&FRAME) };
        let barrier = WriteBarrier::LinkedFsync { fsync_token: sync };
        driver.arm_log_write(900, FileOffset::from_u32_bytes(0), data, write, 0, barrier);
        // The sync takes its number before the write.
        let numbers = |driver: &UringDriver| (driver.ops.last_id(), driver.ops.last_id() - 1);
        let (first, its_sync) = numbers(&driver);
        driver.dispatch_cqe(first, 3, 0, &mut pool, &mut out);
        let (rest, rests_sync) = numbers(&driver);
        assert_ne!(rest, first, "the rest is a write of its own");
        driver.dispatch_cqe(its_sync, 0, 0, &mut pool, &mut out);
        assert!(out.is_empty(), "a prefix is said durable: {out:?}");
        driver.dispatch_cqe(rest, 5, 0, &mut pool, &mut out);
        driver.dispatch_cqe(rests_sync, 0, 0, &mut pool, &mut out);
        let said: Vec<CompletionToken> = out.iter().map(|completion| completion.token).collect();
        assert_eq!(said, [write, sync], "the whole write, then its sync");
    }

    /// `Closed` comes with the last of the close's own completion and its sends', in every order:
    /// before that the number may still be the closed socket's, or a buffer the kernel's.
    #[test]
    fn closed_is_said_at_the_last_of_the_close_and_its_sends() {
        for order in [[0, 1, 2], [0, 2, 1], [1, 0, 2], [1, 2, 0], [2, 0, 1], [2, 1, 0]] {
            let mut driver = ring(RingMode::Probed, SetupFlags::DeferTaskrun);
            let mut pool = BufferPool::new(8, 64);
            let mut out = Vec::new();
            let first = driver.ops.add_send(send_on(900));
            driver.ops.add_send(send_on(900));
            driver.close_fd(900, CompletionToken::new(TokenClass::Close, 1, 0), &mut out);
            // The two sends and the close, by the numbers they were given.
            let results = [-libc::ECANCELED, -libc::ECANCELED, 0];
            for (at, which) in order.into_iter().enumerate() {
                let id = first + which as u64;
                driver.dispatch_cqe(id, results[which], 0, &mut pool, &mut out);
                let closed = out.iter().filter(|c| matches!(c.result, CompletionResult::Closed));
                assert_eq!(closed.count(), usize::from(at == 2), "{order:?}, after {}", at + 1);
            }
        }
    }

    /// A close reaches no operation of a file and none of a directory: it queues no cancel for one
    /// and says `Closed` without it, and the operation ends in the table, for its own token.
    #[test]
    fn a_close_reaches_no_operation_of_a_file() {
        const FD: RawFd = 900;
        static FRAME: [u8; 8] = [7; 8];
        let mut target = [0; 8];
        // SAFETY: a literal's bytes, a static's, and an array that outlives each driver.
        let (name, data, buf) = unsafe {
            (
                StableName::new(c"00000001.tier"),
                StableBytes::new(&FRAME),
                StableBytesMut::new(&mut target),
            )
        };
        let (offset, mode) = (FileOffset::from_u32_bytes(0), TierIoMode::Buffered);
        let dir = DirFd::new(FD);
        let token = CompletionToken::new(TokenClass::DirSync, 1, 0);
        let close = CompletionToken::new(TokenClass::Close, 1, 0);
        let opened = |fd| CompletionResult::TierOpened { fd };
        let barrier = WriteBarrier::None;
        for (op, result, said) in [
            (
                IoOp::LogWrite { fd: FD, offset, data, token, barrier },
                8,
                CompletionResult::LogWritten,
            ),
            (IoOp::Fdatasync { fd: FD, token }, 0, CompletionResult::Synced),
            (IoOp::TierRead { fd: FD, offset, buf, token }, 8, CompletionResult::TierRead),
            // The least number there is, where the process has no standard input.
            (IoOp::TierOpen { dir, name, mode, token }, 0, opened(0)),
            (IoOp::TierCreate { dir, name, mode, token }, 901, opened(901)),
            (IoOp::DirSync { fd: dir, token }, 0, CompletionResult::Synced),
        ] {
            let row = format!("{op:?}");
            let mut driver = ring(RingMode::Probed, SetupFlags::DeferTaskrun);
            let (mut pool, mut out) = (BufferPool::new(8, 64), Vec::new());
            driver.push(op);
            driver.push(IoOp::Close { fd: FD, token: close });
            driver.apply_ops(&mut pool, &mut out);
            assert_eq!(driver.backlog.len(), 2, "{row}: its entry and the close's, no cancel");
            let (its, closes) = (driver.ops.last_id() - 1, driver.ops.last_id());
            assert!(driver.ops.contains(its), "{row}: no table knows it");
            #[cfg(debug_assertions)]
            driver.judge_operations();
            for (id, result, by, said) in
                [(closes, 0, close, CompletionResult::Closed), (its, result, token, said)]
            {
                driver.dispatch_cqe(id, result, 0, &mut pool, &mut out);
                let ended: Vec<_> =
                    out.drain(..).map(|c| (c.token, format!("{:?}", c.result))).collect();
                assert_eq!(ended, [(by, format!("{said:?}"))], "{row}");
            }
            assert_eq!(driver.ops.len(), 0, "{row}: an operation is left");
        }
    }

    fn send_on(fd: RawFd) -> SendOp {
        let buf = BufferPool::new(1, 64).try_lease(LeaseKind::Send).expect("a buffer");
        let token = CompletionToken::new(TokenClass::Send, 0, 0);
        SendOp { fd, token, buf, len: 1, written: 0 }
    }

    /// The sends a close of `fd` charges, each with the cancel that was queued for it.
    fn close(table: &mut OpTable, fd: RawFd) -> (u64, Vec<u64>) {
        let close = table.add(OpState::Close);
        let mut charged = Vec::new();
        let count = table.charge_sends(fd, close, |send, _| charged.push(send));
        assert_eq!(count as usize, charged.len());
        for send in &charged {
            let Some(OpState::Send(_, held)) = table.get(*send) else { panic!("{send} is gone") };
            assert_eq!(held.close(), Some(close), "{send} is that close's");
        }
        charged.sort_unstable();
        (close, charged)
    }

    /// Every program of five steps over two descriptors of one list and one of another, against a
    /// plain vector: a send, the end of one in flight, a close.
    #[test]
    fn a_close_charges_its_descriptors_sends_and_no_other() {
        const FDS: [RawFd; 3] = [7, 7 + SEND_LISTS as RawFd, 8];
        const STEPS: u32 = 9;
        const LENGTH: u32 = 5;
        let send = FDS.map(send_on);
        for program in 0..STEPS.pow(LENGTH) {
            let mut table = OpTable::new();
            // Each send in flight: its number, its descriptor, the close it is charged to.
            let mut model: Vec<(u64, RawFd, Option<u64>)> = Vec::new();
            for at in 0..LENGTH {
                match program / STEPS.pow(at) % STEPS {
                    step @ 0..3 => {
                        let id = table.add_send(send[step as usize]);
                        model.push((id, FDS[step as usize], None));
                    }
                    step @ 3..6 => {
                        let fd = FDS[step as usize - 3];
                        let (close, charged) = close(&mut table, fd);
                        let its = model.iter_mut().filter(|(_, of, by)| *of == fd && by.is_none());
                        let its: Vec<u64> = its
                            .map(|(id, _, by)| {
                                *by = Some(close);
                                *id
                            })
                            .collect();
                        assert_eq!(charged, its, "program {program}, step {at}");
                    }
                    // The oldest in flight ends, one from the middle, or the newest.
                    step => {
                        let last = model.len().saturating_sub(1);
                        let which = [0, last / 2, last][step as usize - 6];
                        if model.is_empty() {
                            continue;
                        }
                        let (id, fd, by) = model.remove(which);
                        let Some(OpState::Send(ended, held)) = table.remove(id) else {
                            panic!("program {program}, step {at}: {id} is in flight")
                        };
                        let close = table.end_send(ended.fd, held);
                        assert_eq!((ended.fd, close), (fd, by), "program {program}");
                        assert!(table.remove(id).is_none(), "ended once");
                    }
                }
                #[cfg(debug_assertions)]
                assert_eq!(table.judge(|_, _| false), {
                    model.iter().filter(|(_, _, by)| by.is_some()).count()
                });
            }
        }
    }

    /// A descriptor's list is its unsigned number's, so no number is out of the table, and a close
    /// tells two numbers of one list apart.
    #[test]
    fn every_descriptor_number_has_a_list() {
        const FDS: [(RawFd, usize); 6] =
            [(0, 0), (4_095, 4_095), (4_096, 0), (RawFd::MAX, 4_095), (-1, 4_095), (RawFd::MIN, 0)];
        let mut table = OpTable::new();
        let sends = FDS.map(|(fd, list)| {
            assert_eq!(ops::list_of(fd), list, "the list of {fd}");
            table.add_send(send_on(fd))
        });
        for ((fd, _), send) in FDS.into_iter().zip(sends) {
            assert_eq!(close(&mut table, fd).1, [send], "the one send of {fd}");
        }
    }

    /// The debug scan is paid for by what the turns handled, one operation each; a small table's
    /// is made every turn.
    #[cfg(debug_assertions)]
    #[test]
    fn a_scan_waits_until_the_turns_have_paid_for_it() {
        let mut scan = super::ScanAllowance::default();
        assert!(scan.is_paid_by(0, 64), "a small table, each turn");
        assert!(!scan.is_paid_by(259, 65));
        assert!(scan.is_paid_by(1, 65), "the turns before count");
        assert!(!scan.is_paid_by(39_999, 10_000), "and only once");
        assert!(scan.is_paid_by(1, 10_000));
    }

    /// The last request made before the turn, and the turn's own first.
    const EARLIER: u64 = 7;
    const OWN: u64 = EARLIER + 1;

    /// `count` receives of `length_bytes` in a provided buffer each, for the request `id`.
    fn receives(count: usize, id: u64, length_bytes: i32) -> Vec<(u64, i32, u32)> {
        const IN_A_BUFFER: u32 = 1; // IORING_CQE_F_BUFFER
        vec![(id, length_bytes, IN_A_BUFFER); count]
    }

    /// What a whole allowance has left after `posted`, as completions and bytes.
    fn left(posted: &[(u64, i32, u32)]) -> Option<(usize, usize)> {
        let paid = HarvestAllowance::of_a_turn().spend(posted, EARLIER);
        paid.map(|PaidHarvest(left)| (left.completions, left.bytes))
    }

    #[test]
    fn an_enter_the_kernel_did_not_cut_ends_the_turn() {
        assert_eq!(left(&[]), None);
        assert_eq!(left(&receives(TASK_WORK_CUT - 1, EARLIER, 1)), None);
        let whole = (HARVEST_COMPLETIONS_MAX - TASK_WORK_CUT, HARVEST_BYTES_MAX - TASK_WORK_CUT);
        assert_eq!(left(&receives(TASK_WORK_CUT, EARLIER, 1)), Some(whole));
    }

    #[test]
    fn the_turns_own_requests_count_in_bytes_alone() {
        let mut posted = receives(TASK_WORK_CUT - 1, EARLIER, 0);
        posted.extend(receives(1_000, OWN, 0));
        assert_eq!(left(&posted), None, "nineteen earlier requests and a thousand of its own");
        posted.push((1, 0, 0));
        let whole = HARVEST_COMPLETIONS_MAX - TASK_WORK_CUT;
        assert_eq!(left(&posted), Some((whole, HARVEST_BYTES_MAX)));
        posted.extend(receives(1, OWN, HARVEST_BYTES_MAX as i32 - 1));
        assert_eq!(left(&posted), Some((whole, 1)));
        posted.extend(receives(1, OWN, 1));
        assert_eq!(left(&posted), None, "the bytes it received on its own requests end it");
    }

    #[test]
    fn a_spent_bound_ends_the_turn() {
        let most = HARVEST_COMPLETIONS_MAX;
        assert_eq!(left(&receives(most - 1, EARLIER, 0)), Some((1, HARVEST_BYTES_MAX)));
        assert_eq!(left(&receives(most, EARLIER, 0)), None);
        assert_eq!(left(&receives(most + 1, EARLIER, 0)), None);
    }

    #[test]
    fn a_receive_without_a_buffer_ends_the_turn_and_another_error_does_not() {
        let mut posted = receives(TASK_WORK_CUT, EARLIER, 0);
        posted.push((EARLIER, -libc::ECONNRESET, 0));
        let whole = HARVEST_COMPLETIONS_MAX - TASK_WORK_CUT - 1;
        assert_eq!(left(&posted), Some((whole, HARVEST_BYTES_MAX)));
        // No buffer: the result of a send is no byte received.
        posted.push((OWN, i32::MAX, 0));
        assert_eq!(left(&posted), Some((whole, HARVEST_BYTES_MAX)));
        posted.push((EARLIER, -libc::ENOBUFS, 0));
        assert_eq!(left(&posted), None);
    }

    /// Whatever the ring's flag says: enters of twenty completions each, the fewest that pay.
    #[test]
    fn a_turn_pays_for_twenty_five_enters_at_most() {
        let posted = receives(TASK_WORK_CUT, EARLIER, 0);
        let mut allowance = HarvestAllowance::of_a_turn();
        let mut paid = 0;
        while let Some(PaidHarvest(left)) = allowance.spend(&posted, EARLIER) {
            allowance = left;
            paid += 1;
            assert!(paid <= HARVEST_COMPLETIONS_MAX, "no bound");
        }
        assert_eq!(paid, 25);
    }

    /// The decoder over `vars`, and how many times it asked for each name.
    fn decode(vars: &[(&str, Vec<u8>)]) -> (UringConfig, Vec<(&'static str, u32)>) {
        let asked: Vec<(&'static str, Cell<u32>)> =
            [DEGRADED, NO_DEFER, PER_OP].into_iter().map(|name| (name, Cell::new(0))).collect();
        let decoded = UringConfig::from_lookup(|name| {
            let count = &asked.iter().find(|(n, _)| *n == name).expect("one of the three").1;
            count.set(count.get() + 1);
            vars.iter().find(|(n, _)| *n == name).map(|(_, v)| OsString::from_vec(v.clone()))
        });
        (decoded, asked.into_iter().map(|(name, count)| (name, count.get())).collect())
    }

    #[test]
    fn each_variable_selects_alone_and_absence_keeps_the_shipped_config() {
        use RingMode::{Degraded, Probed};
        use SetupFlags::{DeferTaskrun, NoDeferTaskrun};
        use SubmitPolicy::{Batched, PerSqe};
        let one = |name: &'static str| vec![(name, b"1".to_vec())];
        let all: Vars =
            [DEGRADED, NO_DEFER, PER_OP].into_iter().map(|n| (n, b"1".to_vec())).collect();
        let rows: [(&str, Vars, UringConfig); 5] = [
            ("none", Vec::new(), config(Probed, DeferTaskrun, Batched)),
            ("degraded alone", one(DEGRADED), config(Degraded, DeferTaskrun, Batched)),
            ("no-defer alone", one(NO_DEFER), config(Probed, NoDeferTaskrun, Batched)),
            ("per-op alone", one(PER_OP), config(Probed, DeferTaskrun, PerSqe)),
            ("all three", all, config(Degraded, NoDeferTaskrun, PerSqe)),
        ];
        for (label, vars, expected) in rows {
            let (decoded, asked) = decode(&vars);
            assert_eq!(decoded, expected, "{label}");
            assert_eq!(asked, [(DEGRADED, 1), (NO_DEFER, 1), (PER_OP, 1)], "{label}: once each");
        }
        assert_eq!(decode(&[]).0, UringConfig::SHIPPED, "no variable is the shipped config");
    }

    #[test]
    fn any_value_selects_and_only_the_exact_name_counts() {
        let degraded = config(RingMode::Degraded, SetupFlags::DeferTaskrun, SubmitPolicy::Batched);
        let values: [(&str, Vec<u8>); 5] = [
            ("empty", Vec::new()),
            ("zero", b"0".to_vec()),
            ("false", b"false".to_vec()),
            ("non-UTF-8", vec![0xff, 0xfe, 0x80]),
            ("128 KiB", vec![b'x'; 128 * 1024]),
        ];
        for (label, value) in values {
            assert_eq!(decode(&[(DEGRADED, value)]).0, degraded, "a present value, {label}");
        }
        let near = ["INF_URING_FORCE_DEGRADED_X", "inf_uring_force_degraded", "INF_URING_FORCE"];
        for name in near {
            assert_eq!(decode(&[(name, b"1".to_vec())]).0, UringConfig::SHIPPED, "{name}");
        }
    }

    #[test]
    fn the_overrides_change_their_own_selection_only() {
        let degraded = decode(&[(DEGRADED, b"1".to_vec())]).0;
        let adjusted =
            degraded.with_setup(SetupFlags::NoDeferTaskrun).with_submit(SubmitPolicy::PerSqe);
        let expected = config(RingMode::Degraded, SetupFlags::NoDeferTaskrun, SubmitPolicy::PerSqe);
        assert_eq!(adjusted, expected, "the mode is the lookup's answer still");
        let back = adjusted.with_setup(SetupFlags::DeferTaskrun).with_submit(SubmitPolicy::Batched);
        assert_eq!(back, degraded);
    }

    #[test]
    fn the_boot_line_names_what_differs_from_shipped() {
        let shipped = UringConfig::SHIPPED;
        assert_eq!(shipped.to_string(), "shipped");
        assert_eq!(shipped.with_submit(SubmitPolicy::PerSqe).to_string(), "submit=per-sqe");
        let all = decode(&[(DEGRADED, Vec::new()), (NO_DEFER, Vec::new()), (PER_OP, Vec::new())]).0;
        assert_eq!(all.to_string(), "mode=degraded setup=no-defer-taskrun submit=per-sqe");
        let two = shipped.with_setup(SetupFlags::NoDeferTaskrun).with_submit(SubmitPolicy::PerSqe);
        assert_eq!(two.to_string(), "setup=no-defer-taskrun submit=per-sqe");
    }
}
