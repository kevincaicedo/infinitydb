//! The simulated network + [`SimDriver`]: per-cell in-memory connections
//! behind the real `BackendDriver` contract. Deterministic by construction:
//! `BTreeMap` iteration order, seeded chunk sizes, no wall clock, no real
//! syscalls.

use core::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::rc::Rc;

use inf_alloc::{BufferPool, LeaseKind};
use inf_foundation::rng::{Entropy, SplitMix64};
use inf_foundation::time::{Clock, Nanos, VirtualClock};
use inf_foundation::{DirFd, FileOffset, TierIoMode};
use inf_log::fs::sim::{BarrierKind, SyncMark};
use inf_runtime::{
    AcceptFailure, BackendDriver, Capabilities, CellMemory, Completion, CompletionResult,
    CompletionToken, HoldsRing, IoClass, IoOp, LoopSeal, OwnerHold, Pinned, RawFd, StableBytes,
    StableBytesMut, StableName, SubmitStats, TokenClass, Wait, WriteBarrier, classify_accept_errno,
};
use inf_server::SimDisk;

use crate::driver::{Clause, Violations};

/// How a cell's net hands a connection's pending bytes to a reap.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum Delivery {
    /// A seeded chunk a reap, every scenario's default: frames span reaps,
    /// so the parser's accumulator is exercised on every run.
    Chunked,
    /// The whole pending bytes, up to one receive buffer, a reap: commands
    /// of one size sent at one step reach the server at one reap.
    Whole,
}

/// Fault plants (armed per scenario, fire on seeded draws).
#[derive(Copy, Clone, PartialEq, Eq, Debug, Default)]
pub enum Plant {
    #[default]
    None,
    /// Drop one recv readiness edge: the connection's pending bytes stop
    /// being delivered until *new* bytes arrive (the classic lost wakeup).
    /// Sequential clients never send again before the reply ⇒ stall.
    LostWakeup,
    /// The M2-S19 durability-oracle canary (ADR-0021 D4): every driver
    /// fsync completes `Synced` **without flushing the disk** — the
    /// watermark advances, `always` acks release, and a power cut then
    /// eats acked bytes. Models any path that acks ahead of durable
    /// coverage; the oracle must catch it within 1,000 seeds.
    FsyncLies,
    /// ADR-0124's teeth: the stop request is a process death instead of
    /// a drain (the pre-fix `SIGTERM`), so the clean-stop rule — every
    /// acked `everysec` op required — must go red.
    StopKill,
    /// One accept-path error (`EMFILE`) on the listener token while
    /// connections are queued: an accept failure is a counter, never
    /// connection housekeeping, and the first client (`ConnKey {0, 0}`)
    /// keeps being served. The arm parks as the real backends park an
    /// exhaustion failure: the queued connections stay in the backlog until
    /// the plane's retry timer re-arms it or a `Close` returns an fd, so here
    /// a close may let them in before the retry does. `AcceptBroken` is the
    /// plant on which only the retry lets them in.
    AcceptError,
    /// The same accept-path error, of the `Broken` class (`EINVAL`): by the
    /// driver contract only an `AcceptArm` resumes a broken-parked arm,
    /// never a `Close`, so the plane's retry timer is the queued clients'
    /// one way in.
    AcceptBroken,
    /// One `EIO` on the next read of every tier file, armed on the sim
    /// disk before the cold re-read sweep (`m4-tiered` phase 7; review
    /// 2026-08-30, F-L04-02 / ADR-0119 D2): a device error under a cold
    /// read must reach the client as the typed `ERR cold read failed`
    /// reply and the `tiering_cold_read_errors` counter — one reply per
    /// fault, never a nil or a stale value (the L06-02 fold). The arm
    /// lives on the disk, not the net; `m4-tiered` also runs it on every
    /// seed ≡ 7 (mod 8) without the flag.
    TierReadEio,
    /// One tier-file write answers `EIO` on each cell (the sim disk's
    /// per-file fault, armed on the first tier file of the tier-budget
    /// shape's first namespace once it exists): the round turns the failed
    /// write unsent again and offers it as a retry group, charged like any
    /// group — the retry arm of the tier class's accounting oracle.
    TierWriteEio,
}

#[derive(Debug, Default)]
struct SimConn {
    to_server: VecDeque<u8>,
    to_client: Vec<u8>,
    client_closed: bool,
    server_closed: bool,
    recv_armed: bool,
    recv_token: Option<CompletionToken>,
    /// Lost-wakeup plant fired here: delivery suppressed until new bytes.
    suppressed: bool,
    /// The client is gone (a reset, [`CellNet::client_reset`]): the net
    /// posts a receive error where a FIN would post the EOF, and answers
    /// every later `Send` `ECONNRESET`.
    client_reset: bool,
    /// The net posted this fd's end of stream: no chunk and no receive arm
    /// may follow it.
    eof_posted: bool,
    /// The plane disarmed this fd's receive at least once.
    disarmed: bool,
    /// Buffers the net still delivers though the receive is disarmed: those
    /// it completed before the disarm landed ([`CellNet::late_buffers`]).
    late: u32,
    /// The reap this fd's next receive completions are held to
    /// ([`CellNet::hold_receives`]).
    held_until: u64,
    /// The plane re-armed this fd's receive after a disarm while the client
    /// had already sent its FIN.
    rearmed_after_fin: bool,
    /// `Send`s the net received for this fd after it posted the fd's EOF.
    sends_after_eof: u64,
    /// Reaps that posted a chunk of this fd and its EOF together.
    shared_reaps: u64,
    /// The stream's end, an EOF or a reset's error, was posted after the
    /// receive disarmed ([`CellNet::set_end_after_disarm`]).
    ended_after_disarm: bool,
    /// The EOF was posted after `rearmed_after_fin`.
    ended_after_rearm: bool,
    /// The net posted a chunk of this fd after its EOF (`net-data-after-eof`).
    data_after_eof: bool,
    /// The bytes its client's socket holds unread, `None` for a client that
    /// reads all it is sent ([`CellNet::set_read_window`]).
    read_window: Option<usize>,
    /// The `Send` in flight that the window has no room for.
    held_send: Option<HeldSend>,
}

/// A `Send` whose bytes wait on its client's read, its buffer leased.
#[derive(Clone, Copy, Debug)]
struct HeldSend {
    buf: inf_alloc::BufferId,
    len: u32,
    token: CompletionToken,
}

impl SimConn {
    /// Whether the client's socket holds `len` more bytes, or is gone and
    /// answers at once.
    fn takes(&self, len: u32) -> bool {
        let held = self.to_client.len() + len as usize;
        self.client_reset || self.read_window.is_none_or(|window| held <= window)
    }
}

/// How a net holds receive and cancel completions ([`CellNet::hold_receives`]).
#[derive(Clone, Copy, Debug)]
struct ReceiveHold {
    /// A receive's completions wait at most this many reaps past the last ones.
    reaps: u64,
    /// Then at most this many are posted in one reap, and at most this many
    /// follow a disarm, whose cancel lands behind them.
    buffers: u32,
}

/// A parked accept arm's class: the two failures the driver contract parks
/// on. A transient failure delivers nothing and never parks, so it has no
/// variant here (ADR-0118 D1).
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum AcceptPark {
    /// Descriptor or memory exhaustion: an `AcceptArm`, or any `Close` that
    /// returns an fd, resumes it.
    Exhausted,
    /// A broken listener: only an `AcceptArm` resumes it.
    Broken,
}

impl AcceptPark {
    /// The park the contract's table gives `errno`; `None` for a transient
    /// failure, which never parks.
    #[must_use]
    pub fn of(errno: i32) -> Option<AcceptPark> {
        match classify_accept_errno(errno) {
            AcceptFailure::Exhausted => Some(AcceptPark::Exhausted),
            AcceptFailure::Broken => Some(AcceptPark::Broken),
            AcceptFailure::Transient => None,
        }
    }

    /// Whether a `Close` that returns an fd resumes this park: an exhaustion
    /// park only, as both real backends do (ADR-0118 D2).
    #[cfg(not(inf_canary_accept_close_resumes_any))]
    fn resumes_on_close(self) -> bool {
        match self {
            AcceptPark::Exhausted => true,
            AcceptPark::Broken => false,
        }
    }

    /// Canary: a `Close` resumes a park of either class, so a broken
    /// listener comes back with no retry.
    #[cfg(inf_canary_accept_close_resumes_any)]
    fn resumes_on_close(self) -> bool {
        true
    }
}

impl Plant {
    /// Whether this plant is the accept-retry oracle's leg: a listener that
    /// only the plane's retry resumes. It alone builds the oracle's watch;
    /// the match names every plant, so a plant added is classified here.
    #[must_use]
    pub fn is_accept_retry_leg(self) -> bool {
        match self {
            Plant::AcceptBroken => true,
            Plant::None
            | Plant::LostWakeup
            | Plant::FsyncLies
            | Plant::StopKill
            | Plant::AcceptError
            | Plant::TierReadEio
            | Plant::TierWriteEio => false,
        }
    }

    /// The errno an accept plant delivers, `None` for every other plant.
    fn accept_errno(self) -> Option<i32> {
        match self {
            Plant::AcceptError => Some(libc::EMFILE),
            Plant::AcceptBroken => Some(libc::EINVAL),
            Plant::None
            | Plant::LostWakeup
            | Plant::FsyncLies
            | Plant::StopKill
            | Plant::TierReadEio
            | Plant::TierWriteEio => None,
        }
    }
}

/// One cell's network endpoint: the listener plus every connection accepted
/// by this cell. The harness holds the same handle to play the client side.
#[derive(Debug)]
pub struct CellNet {
    cell: u16,
    accept_armed: bool,
    accept_token: Option<CompletionToken>,
    /// Parked after the plant fired, with the park's class: no accepts until
    /// an `AcceptArm`, or a `Close` when the class is `Exhausted`.
    accept_parked: Option<AcceptPark>,
    /// Parked arms resumed, by an `AcceptArm` or a `Close`.
    accept_resumes: u64,
    /// Every `AcceptArm` op this driver received, the first arm included:
    /// the driver's side of the plane's accept retry.
    accept_arms: u64,
    backlog: VecDeque<RawFd>,
    conns: BTreeMap<RawFd, SimConn>,
    next_fd: RawFd,
    rng: SplitMix64,
    plant: Plant,
    plant_fired: bool,
    /// What a reap hands each connection's server side
    /// ([`CellNet::deliver_whole`]).
    delivery: Delivery,
    /// The close legs' capability: a closed client's last chunk and its EOF
    /// are posted in one reap ([`CellNet::set_eof_with_data`]).
    eof_with_data: bool,
    /// Buffers a disarmed receive still delivers
    /// ([`CellNet::deliver_after_disarm`]), and those it delivered so far.
    late_buffers: u32,
    late_delivered: u64,
    /// The seeded hold of receive and cancel completions, off by default,
    /// the reaps so far, and those that posted two buffers of one receive.
    hold: Option<ReceiveHold>,
    reaps: u64,
    receive_bursts: u64,
    /// A closed client's end follows its late buffers to a disarmed receive
    /// ([`CellNet::set_end_after_disarm`]).
    end_after_disarm: bool,
    /// `Send`s answered `ECONNRESET` because their client was reset.
    reset_send_errors: u64,
    /// The fds with a `Send` held for its client's read, in the order held.
    held_sends: Vec<RawFd>,
    /// What the clients wrote and read, kept for a pair run alone
    /// (`dispatch_path`).
    history: Option<History>,
    /// The net's own invariants that a reap broke, each with its check and
    /// clause: `net-data-after-eof`, `recv-armed-after-eof` and
    /// `bytes-after-close`.
    violations: Violations,
}

/// The bytes one cell's clients wrote and read, hashed in the order the net
/// took and gave them, with their connection.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct History {
    pub(crate) hash: crate::state::StateHash,
    /// The bytes read alone: what a pair run compares must hold replies.
    pub(crate) bytes_read: u64,
}

/// Which way a client's bytes went.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum Way {
    Wrote,
    Read,
}

impl History {
    fn note(&mut self, way: Way, fd: RawFd, bytes: &[u8]) {
        let fd = u64::try_from(fd).expect("a simulated fd");
        match way {
            Way::Wrote => self.hash.number(b"wrote", fd),
            Way::Read => {
                self.hash.number(b"read", fd);
                self.bytes_read += bytes.len() as u64;
            }
        }
        self.hash.bytes(b"bytes", bytes);
    }
}

/// Synthetic listener fd for a cell (never a real fd).
pub fn listener_fd(cell: u16) -> RawFd {
    1_000_000 + i32::from(cell)
}

impl CellNet {
    /// True once the requested plant has fired (batch 34: a positive
    /// control that never fires is a vacuous run, not a green one).
    #[must_use]
    pub fn plant_fired(&self) -> bool {
        self.plant_fired
    }

    /// How many times a parked accept arm was resumed (F-L11-02: the
    /// plane's retry timer and the driver's close-resume are the only
    /// two paths; the count is bounded by wall time, never a spin).
    #[must_use]
    pub fn accept_resumes(&self) -> u64 {
        self.accept_resumes
    }

    /// The parked arm's class, `None` while the arm is up.
    #[must_use]
    pub fn accept_parked(&self) -> Option<AcceptPark> {
        self.accept_parked
    }

    /// Every `AcceptArm` op the driver received, the first arm included.
    #[must_use]
    pub fn accept_arms(&self) -> u64 {
        self.accept_arms
    }

    pub fn new(cell: u16, seed: u64, plant: Plant) -> Rc<RefCell<CellNet>> {
        Rc::new(RefCell::new(CellNet {
            cell,
            accept_armed: false,
            accept_token: None,
            accept_parked: None,
            accept_resumes: 0,
            accept_arms: 0,
            backlog: VecDeque::new(),
            conns: BTreeMap::new(),
            next_fd: 0,
            rng: SplitMix64::new(seed ^ 0xD15C_0000 ^ u64::from(cell)),
            plant,
            plant_fired: false,
            delivery: Delivery::Chunked,
            eof_with_data: false,
            late_buffers: 0,
            late_delivered: 0,
            hold: None,
            reaps: 0,
            receive_bursts: 0,
            end_after_disarm: false,
            reset_send_errors: 0,
            held_sends: Vec::new(),
            history: crate::dispatch_path::is_forced().then(History::default),
            violations: Violations::new(),
        }))
    }

    /// Deliver every connection's pending bytes whole, one receive buffer
    /// a reap, from now on: commands of one size sent at one step reach
    /// the server at one reap, the burst a stopped-then-resumed process
    /// reads. The seeded chunking stays every other scenario's (no draw is
    /// taken here, so their traces are unchanged). Returns the delivery it
    /// replaced, which a harness phase that sends one burst whole restores
    /// at the burst's end ([`Self::restore_delivery`]).
    pub fn deliver_whole(&mut self) -> Delivery {
        core::mem::replace(&mut self.delivery, Delivery::Whole)
    }

    /// Arms `plant` on a net that runs, for a harness whose boot has to be a
    /// sound one.
    pub fn arm(&mut self, plant: Plant) {
        self.plant = plant;
    }

    /// Deliver up to `buffers` more buffers of a connection after its
    /// receive disarms, one a reap: what a kernel completed before the
    /// cancel landed. A re-arm takes the rest of the count away.
    pub fn deliver_after_disarm(&mut self, buffers: u32) {
        self.late_buffers = buffers;
    }

    /// Hold receive and cancel completions from now on, as a kernel whose
    /// completions a cell reaps late: a connection's wait a seeded count of
    /// reaps, `reaps` at most, then come together, `buffers` at most; a
    /// disarm's cancel lands behind a seeded count of them; and the
    /// connections, and a reap's receives beside its other completions, come
    /// in a seeded order. Each connection's bytes stay in their order, and
    /// one's end behind them.
    pub fn hold_receives(&mut self, reaps: u32, buffers: u32) {
        assert!(reaps > 0 && buffers > 0, "a hold of nothing");
        self.hold = Some(ReceiveHold { reaps: u64::from(reaps), buffers });
    }

    /// Reaps that posted two buffers or more of one connection.
    #[must_use]
    pub fn receive_bursts(&self) -> u64 {
        self.receive_bursts
    }

    /// From now on a closed client's end, its EOF or its reset's error,
    /// follows its last late buffer: what a kernel completed before the
    /// cancel landed holds the end too.
    pub fn set_end_after_disarm(&mut self, on: bool) {
        self.end_after_disarm = on;
    }

    /// Ends posted to a disarmed receive, over every fd.
    #[must_use]
    pub fn ends_after_disarm(&self) -> u64 {
        self.conns.values().filter(|c| c.ended_after_disarm).count() as u64
    }

    /// Buffers delivered to a disarmed receive so far.
    #[must_use]
    pub fn late_delivered(&self) -> u64 {
        self.late_delivered
    }

    /// Deliver as `delivery` from now on: what [`Self::deliver_whole`]
    /// replaced, at the end of the burst it was set for.
    pub fn restore_delivery(&mut self, delivery: Delivery) {
        self.delivery = delivery;
    }

    /// Client side: open a connection to this cell; returns the fd handle.
    pub fn connect(&mut self) -> RawFd {
        self.next_fd += 1;
        let fd = i32::from(self.cell) * 100_000 + self.next_fd;
        self.conns.insert(fd, SimConn::default());
        self.backlog.push_back(fd);
        fd
    }

    /// Client side: send bytes. New arrivals clear a suppressed-delivery
    /// plant (edge-triggered semantics: the lost wakeup heals only on new
    /// data — which a reply-waiting client never produces).
    pub fn client_send(&mut self, fd: RawFd, bytes: &[u8]) {
        if let Some(conn) = self.conns.get_mut(&fd) {
            conn.to_server.extend(bytes);
            conn.suppressed = false;
            self.note(Way::Wrote, fd, bytes);
        }
    }

    fn note(&mut self, way: Way, fd: RawFd, bytes: &[u8]) {
        if let Some(history) = &mut self.history
            && !bytes.is_empty()
        {
            history.note(way, fd, bytes);
        }
    }

    /// The clients' history so far, taken at the end of a life.
    pub(crate) fn take_history(&mut self) -> Option<History> {
        self.history.take()
    }

    /// Client side: drain reply bytes.
    pub fn client_recv(&mut self, fd: RawFd) -> Vec<u8> {
        let read = match self.conns.get_mut(&fd) {
            Some(conn) => core::mem::take(&mut conn.to_client),
            None => Vec::new(),
        };
        self.note(Way::Read, fd, &read);
        read
    }

    /// Client side: from now on its socket holds at most `bytes` it has not
    /// read, and a `Send` past them stays in flight until it reads or the
    /// server closes, as a kernel's does once both socket buffers are full.
    /// `bytes` is at least a send buffer, or no send would ever complete.
    pub fn set_read_window(&mut self, fd: RawFd, bytes: usize) {
        if let Some(conn) = self.conns.get_mut(&fd) {
            conn.read_window = Some(bytes);
        }
    }

    /// Client side: read at most `bytes` of what it was sent.
    pub fn client_recv_some(&mut self, fd: RawFd, bytes: usize) -> Vec<u8> {
        let read = self.conns.get_mut(&fd).map_or_else(Vec::new, |conn| {
            let taken = bytes.min(conn.to_client.len());
            conn.to_client.drain(..taken).collect()
        });
        self.note(Way::Read, fd, &read);
        read
    }

    /// Whether a `Send` on `fd` is in flight, waiting on its client's read.
    pub fn send_held(&self, fd: RawFd) -> bool {
        self.conns.get(&fd).is_some_and(|conn| conn.held_send.is_some())
    }

    /// Client side: half-close (FIN). The server reaps EOF and closes.
    pub fn client_close(&mut self, fd: RawFd) {
        if let Some(conn) = self.conns.get_mut(&fd) {
            conn.client_closed = true;
            conn.suppressed = false;
        }
    }

    /// Client side: give up on a refused connection — nothing queued
    /// toward the server will ever be read (the server closed without
    /// arming a receive), so it leaves the progress accounting.
    pub fn client_abandon(&mut self, fd: RawFd) {
        if let Some(conn) = self.conns.get_mut(&fd) {
            conn.to_server.clear();
            conn.client_closed = true;
        }
    }

    /// True once the server closed its side too (teardown complete).
    pub fn closed(&self, fd: RawFd) -> bool {
        self.conns.get(&fd).is_none_or(|c| c.server_closed)
    }

    /// Total undelivered client→server bytes of the connections the server
    /// has not closed (progress accounting): a closed fd's bytes are never
    /// taken, a refused accept's among them.
    pub fn pending_bytes(&self) -> usize {
        self.conns.values().filter(|c| !c.server_closed).map(|c| c.to_server.len()).sum()
    }

    /// Client→server bytes of the one connection `fd` that the server has
    /// not taken yet, `None` for an fd this net never opened: a client's
    /// own share of [`pending_bytes`](Self::pending_bytes), which counts
    /// every connection of the cell.
    pub fn unread(&self, fd: RawFd) -> Option<usize> {
        self.conns.get(&fd).map(|c| c.to_server.len())
    }

    /// Client side: the client is gone, its socket reset. What it sent stays
    /// queued for the server, it reads nothing more, and once the server has
    /// taken every byte the net posts the receive error a reset raises
    /// (`ECONNRESET`) where a FIN would post the EOF. With no receive armed
    /// (after its EOF) the server learns it from its next `Send`, which
    /// answers `ECONNRESET` too.
    pub fn client_reset(&mut self, fd: RawFd) {
        if let Some(conn) = self.conns.get_mut(&fd) {
            conn.client_closed = true;
            conn.client_reset = true;
            conn.suppressed = false;
            conn.to_client.clear();
        }
    }

    /// From now on, a closed client's last chunk, up to one receive buffer,
    /// and its EOF are posted in one reap, data first: the reap a multishot
    /// receive gives bytes and a FIN that reached the kernel together. Off
    /// in every scenario but the close legs, it takes no draw.
    pub fn set_eof_with_data(&mut self, on: bool) {
        self.eof_with_data = on;
    }

    /// Whether the net posted `fd`'s end of stream.
    #[must_use]
    pub fn eof_posted(&self, fd: RawFd) -> bool {
        self.conns.get(&fd).is_some_and(|c| c.eof_posted)
    }

    /// Whether the plane disarmed `fd`'s receive and has not re-armed it.
    #[must_use]
    pub fn recv_disarmed(&self, fd: RawFd) -> bool {
        self.conns.get(&fd).is_some_and(|c| c.disarmed && !c.recv_armed)
    }

    /// `Send`s the net received for `fd` after it posted the fd's EOF.
    #[must_use]
    pub fn sends_after_eof(&self, fd: RawFd) -> u64 {
        self.conns.get(&fd).map_or(0, |c| c.sends_after_eof)
    }

    /// Reaps that posted a chunk and the EOF of one fd, over every fd.
    #[must_use]
    pub fn eof_shared_reaps(&self) -> u64 {
        self.conns.values().map(|c| c.shared_reaps).sum()
    }

    /// EOFs posted for an fd re-armed after a disarm while its client had
    /// sent its FIN, over every fd.
    #[must_use]
    pub fn eof_after_rearm(&self) -> u64 {
        self.conns.values().filter(|c| c.ended_after_rearm).count() as u64
    }

    /// `Send`s answered `ECONNRESET` because their client was reset.
    #[must_use]
    pub fn reset_send_errors(&self) -> u64 {
        self.reset_send_errors
    }

    /// The net's broken invariants since the last call, each with its check
    /// and clause.
    pub fn take_violations(&mut self) -> Violations {
        for (fd, conn) in &mut self.conns {
            if core::mem::take(&mut conn.data_after_eof) {
                self.violations.push(
                    Clause::here(),
                    format!("net-data-after-eof: fd {fd} was posted a chunk after its EOF"),
                );
            }
        }
        core::mem::take(&mut self.violations)
    }
}

/// Moves every net's broken invariants into `violations`, each with its
/// check and clause. A harness that judges a run drains its nets where it
/// reads its own violations, so a refused re-arm or a chunk posted after an
/// EOF is never dropped with them.
pub(crate) fn drain_violations(nets: &[Rc<RefCell<CellNet>>], violations: &mut Violations) {
    for net in nets {
        violations.extend(net.borrow_mut().take_violations());
    }
}

/// `BackendDriver` over a [`CellNet`]. One per cell. Durable scenarios
/// attach a [`SimDisk`] (M2-S18, ADR-0020 D7): `LogWrite`/`Fdatasync`
/// execute against its volatile/durable layers — a write completes
/// `LogWritten` (page-cache semantics, NOT durable), an fsync flushes
/// and completes `Synced`, and failure semantics mirror the uring
/// contract (a failed write surfaces its linked sync as `ECANCELED`; a
/// dead disk completes ops with `EIO`).
#[derive(Debug)]
pub struct SimDriver {
    /// The pin of a driver with no directory (ADR-0222 D3): a killed life's
    /// writes are the disk's to resolve before the next boot opens a file.
    pinned: Pinned,
    net: Rc<RefCell<CellNet>>,
    disk: Option<SimDisk>,
    /// Injected clock (M2.5-S14): armed together with a stall-modeled
    /// disk so fsync completions land later in virtual time. `None`
    /// keeps the legacy instant-fsync driver byte-identical.
    clock: Option<Rc<VirtualClock>>,
    /// Deferred fsync CQEs, due-time order (the disk's serial timeline
    /// keeps due times monotone, so pushes append in order).
    pending_syncs: Vec<PendingSync>,
    /// Ops the disk holds ([`SimDisk::hold_syncs`], [`SimDisk::hold_barriers`],
    /// [`SimDisk::hold_directory_syncs`], [`SimDisk::hold_creates`]), each whole
    /// with its key read once at its hold, submission order: each is submitted
    /// at the first driver entry after its hold lifts, ahead of that entry's
    /// own ops, and is observed and drawn only then.
    held_ops: Vec<HeldOp>,
    /// Tier reads the disk holds ([`SimDisk::hold_reads`]), submission
    /// order: each is submitted at the first driver entry after its hold
    /// lifts, ahead of that entry's own ops.
    held_reads: Vec<IoOp>,
    /// The closes of an extent's descriptor the last entry carried: each ends
    /// at the next one, since a ring may answer a close a turn after its push
    /// and the unit is out until then (ADR-0261 D5).
    closing: Vec<(RawFd, CompletionToken)>,
    /// The fds of the writes and syncs the last `submit_and_reap` carried
    /// from the loop: the device's reading of a park's own submit. One
    /// list, cleared at each submit, its capacity the largest submit's.
    submitted_io: Vec<RawFd>,
    ops: Vec<IoOp>,
    stats: SubmitStats,
    /// Bytes/ops observed per class (ADR-0088 D8).
    observed: ObservedIo,
    /// How long the disk took over this cell's flushes and writes.
    times: Cell<DeviceTimes>,
    /// The wait the loop handed the last `submit_and_reap`. The driver never
    /// blocks on it, since the scheduler owns virtual time, so this is what
    /// a park asked for: its timeout, read by the oracles.
    wait: Option<Wait>,
    /// Each entry's tier writes by namespace directory, when a leg's clause
    /// reads them ([`SimDriver::tallying_tier_dirs`]).
    tier_dirs: Option<TierDirTally>,
}

/// One deferred op: applied AND completed only once the virtual clock
/// passes `due` — during the service window the bytes stay volatile, so
/// a power cut eats them (the honest-stall invariant). Dir-vs-file
/// routing happens at release time via `driver_fdatasync_sent`, which
/// already branches on dir fds. A write-through barrier (ADR-0086 D8) carries its
/// payload: the bytes reach the disk at `due`, never earlier — a cut
/// inside the service window loses the whole frame, exactly the un-acked
/// shape the oracle must tolerate. A plain write (ADR-0087 D7) lands in
/// the volatile layer at `due`; its linked fsync, if any, is scheduled on
/// the flush timeline only then (`IO_LINK`: the sync starts after the
/// write), so a standalone fdatasync issued *earlier* does not cover the
/// write, whichever of the two ends first — the coverage hole the drain
/// rule exists for.
#[derive(Debug)]
struct PendingSync {
    due: Nanos,
    /// When the device was sent it.
    at: Nanos,
    token: CompletionToken,
    kind: PendingKind,
}

#[derive(Debug)]
enum PendingKind {
    /// A sync at the device: it covers what stood on its fd when it was sent,
    /// and nothing that lands before its due.
    Fsync {
        fd: RawFd,
        sent: SyncMark,
    },
    WriteThrough {
        fd: RawFd,
        offset: FileOffset,
        data: StableBytes,
    },
    Write {
        fd: RawFd,
        offset: FileOffset,
        data: StableBytes,
        linked: Option<CompletionToken>,
    },
    /// A tier read under the bandwidth model (ADR-0088 D8): the buffer is
    /// filled at its due time, never before.
    Read {
        fd: RawFd,
        offset: FileOffset,
        buf: StableBytesMut,
    },
    /// A directory's full sync (ADR-0255 D7): it covers the names made before
    /// it was sent.
    DirSync {
        dir: DirFd,
        sent: SyncMark,
    },
    /// A tier file's open or its create: the name is looked up or made at its
    /// due time, so a sync sent before it covers nothing of it.
    Open(Opening),
}

/// What an open or a create asks of its directory.
#[derive(Copy, Clone, Debug)]
struct Opening {
    dir: DirFd,
    name: StableName,
    mode: TierIoMode,
    makes: Makes,
}

/// Whether an open makes its file.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Makes {
    /// A `TierOpen`.
    Nothing,
    /// A `TierCreate`.
    TheFile,
}

/// How long the disk took over one cell's ops, by that cell's own driver:
/// each is timed to the driver entry that finds it done.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct DeviceTimes {
    /// The longest flush: from the later of its sending and the end of the
    /// cell's flush ahead of it to its own end, so another cell's flush ahead
    /// on the disk's one line is inside it. A write-through write is a flush
    /// that waits in no line, timed from its sending.
    pub flush_ns_max: u64,
    /// The longest a write with no barrier took to land.
    pub write_ns_max: u64,
    /// When the cell's last flush on the disk's line ended.
    line_free: Nanos,
}

impl DeviceTimes {
    /// These, once an op of `kind`, sent `at`, is found done `now`.
    fn with(self, kind: &PendingKind, at: Nanos, now: Nanos) -> DeviceTimes {
        match kind {
            PendingKind::Fsync { .. } | PendingKind::DirSync { .. } => self.with_flush(at, now),
            PendingKind::WriteThrough { .. } => {
                let took = now.saturating_sub(at).0;
                DeviceTimes { flush_ns_max: self.flush_ns_max.max(took), ..self }
            }
            PendingKind::Write { .. } => {
                let took = now.saturating_sub(at).0;
                DeviceTimes { write_ns_max: self.write_ns_max.max(took), ..self }
            }
            // An open and a create carry no byte.
            PendingKind::Read { .. } | PendingKind::Open(_) => self,
        }
    }

    /// These, once a flush on the disk's line is: it took from the later of
    /// its sending and the end of the one ahead.
    fn with_flush(self, at: Nanos, now: Nanos) -> DeviceTimes {
        let took = now.saturating_sub(at.max(self.line_free)).0;
        DeviceTimes { flush_ns_max: self.flush_ns_max.max(took), line_free: now, ..self }
    }
}

/// Device bytes and ops the driver observed per class (ADR-0088 D8 —
/// the accounting oracle's other side of `io_budget_bytes_*`). Reads
/// carry no class in their token: they are counted as `reads`, compared
/// to the two cold-read classes together.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct ObservedIo {
    pub bytes: [u64; IoClass::COUNT],
    pub ops: [u64; IoClass::COUNT],
    pub read_bytes: u64,
    pub read_ops: u64,
    /// Tier reads the driver completed, a value or an error, counted as it
    /// hands each completion to the loop: the device's own completion
    /// marks, which a harness reads between steps against its replies.
    pub read_completions: u64,
    /// The most receives with bytes one driver entry handed to the loop: a
    /// turn's width in requests, which `m0-wide-turn` judges its run by.
    /// Clients that hang up together are no such turn.
    pub turn_receives_max: u64,
    /// The most tier-class bytes and ops one driver entry carried — what
    /// one MAINTAIN pass submitted for the tier flush, read from the ops'
    /// token class alone (the attainable oracle's disk-side clause).
    pub tier_pass_bytes_max: u64,
    pub tier_pass_ops_max: u64,
}

/// One namespace directory's tier writes in one driver entry: the writes
/// whose file has an OS name under `ns-<ns>`, and their bytes.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct TierDirWrites {
    pub ns: u32,
    pub writes: u64,
    pub bytes: u64,
}

/// The tier writes of each driver entry by namespace directory: a turn's
/// shape read from the device's side. A driver op carries an fd and a
/// token, so each write is keyed by the `ns-<id>` component of an OS name
/// of the file its fd is open on, read from the sim disk at the entry;
/// the token's lane, the server's own recycled allocation, is never read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TierDirTally {
    /// Driver entries so far: the entry [`Self::entry`] belongs to.
    pub entries: u64,
    /// The last entry's tier writes, one row a directory, in the order of
    /// each directory's first write.
    pub entry: Vec<TierDirWrites>,
    /// Tier writes over the driver's life whose file has no OS name under
    /// a `ns-<id>` directory: a shape read from no file.
    pub unnamed_writes: u64,
}

impl ObservedIo {
    fn note(&mut self, token: CompletionToken, bytes: u64) {
        if let Some(class) = IoClass::of(token.class()) {
            self.bytes[class.index()] = self.bytes[class.index()].saturating_add(bytes);
            self.ops[class.index()] += 1;
        }
    }
}

impl SimDriver {
    /// The net this driver serves, whose invariants its harness drains.
    pub(crate) fn net(&self) -> &Rc<RefCell<CellNet>> {
        &self.net
    }

    pub fn new(net: Rc<RefCell<CellNet>>) -> SimDriver {
        #[allow(clippy::disallowed_methods, reason = "hold: the simulator has no directory")]
        let hold = OwnerHold::raw(None);
        SimDriver {
            pinned: Pinned::over_no_directory(hold).expect("a hold over no directory"),
            net,
            disk: None,
            clock: None,
            pending_syncs: Vec::new(),
            held_ops: Vec::new(),
            held_reads: Vec::new(),
            closing: Vec::new(),
            submitted_io: Vec::new(),
            ops: Vec::new(),
            stats: SubmitStats::default(),
            observed: ObservedIo::default(),
            times: Cell::default(),
            wait: None,
            tier_dirs: None,
        }
    }

    /// The same driver, keeping each entry's tier writes by namespace
    /// directory ([`TierDirTally`]): one pass over the sim disk's OS names
    /// per tier write, so only a leg whose clause reads the tally asks.
    #[must_use]
    pub fn tallying_tier_dirs(self) -> SimDriver {
        SimDriver { tier_dirs: Some(TierDirTally::default()), ..self }
    }

    /// The tally of each entry's tier writes by namespace directory, on a
    /// driver that keeps it.
    pub fn tier_dirs(&self) -> Option<&TierDirTally> {
        self.tier_dirs.as_ref()
    }

    /// The wait the loop handed the last `submit_and_reap`, `None` before
    /// the first: a park's timeout as the loop asked for it.
    pub fn last_wait(&self) -> Option<Wait> {
        self.wait
    }

    /// A driver whose file ops execute against `disk` (M2-S18).
    pub fn with_disk(net: Rc<RefCell<CellNet>>, disk: SimDisk) -> SimDriver {
        SimDriver { disk: Some(disk), ..SimDriver::new(net) }
    }

    /// M2.5-S14: a durable driver with the injected clock the stall
    /// device needs. With no stall model armed on `disk` this behaves
    /// exactly like [`Self::with_disk`] (fsyncs complete inline).
    pub fn with_disk_stall(
        net: Rc<RefCell<CellNet>>,
        disk: SimDisk,
        clock: Rc<VirtualClock>,
    ) -> SimDriver {
        SimDriver { disk: Some(disk), clock: Some(clock), ..SimDriver::new(net) }
    }

    /// Draws a deferred completion time for one fsync, `None` on the
    /// legacy inline path (no clock or no stall model armed).
    fn schedule_sync(&self, disk: &SimDisk) -> Option<Nanos> {
        let clock = self.clock.as_ref()?;
        disk.schedule_fsync(clock.now().0).map(Nanos)
    }

    /// Draws a deferred completion time for one write-through barrier
    /// (ADR-0086 D8), `None` on the inline path.
    fn schedule_through(&self, disk: &SimDisk, len: u64) -> Option<Nanos> {
        let clock = self.clock.as_ref()?;
        disk.schedule_write_through(clock.now().0, len).map(Nanos)
    }

    /// Draws a deferred completion time for one plain write (ADR-0087
    /// D7), `None` on the inline path.
    fn schedule_write(&self, disk: &SimDisk, len: u64) -> Option<Nanos> {
        let clock = self.clock.as_ref()?;
        disk.schedule_write(clock.now().0, len).map(Nanos)
    }

    /// Draws a deferred completion time for one tier read (ADR-0088 D8),
    /// `None` on the inline path (no read bandwidth modeled).
    fn schedule_read(&self, disk: &SimDisk, len: u64) -> Option<Nanos> {
        let clock = self.clock.as_ref()?;
        disk.schedule_read(clock.now().0, len).map(Nanos)
    }

    /// The per-class device ledger (ADR-0088 D8 oracle input).
    pub fn observed_io(&self) -> ObservedIo {
        self.observed
    }

    /// How long the disk took over this cell's ops since the last
    /// [`restart_times`](Self::restart_times).
    pub fn device_times(&self) -> DeviceTimes {
        self.times.get()
    }

    /// Forgets the longest ops so far: a harness reads a phase's own.
    pub fn restart_times(&self) {
        let line_free = self.times.get().line_free;
        self.times.set(DeviceTimes { line_free, ..DeviceTimes::default() });
    }

    /// The flushes and write-throughs the device has and has not ended.
    pub fn barriers_out(&self) -> usize {
        let waits = |op: &&PendingSync| match op.kind {
            PendingKind::Fsync { .. }
            | PendingKind::WriteThrough { .. }
            | PendingKind::DirSync { .. } => true,
            PendingKind::Write { .. } | PendingKind::Read { .. } | PendingKind::Open(_) => false,
        };
        self.pending_syncs.iter().filter(waits).count()
    }

    /// A planted canary's reader: the tier bytes and ops in the driver's own
    /// queue, which every entry drains, read by the spend's step check in
    /// place of the cell loop's queue.
    #[cfg(inf_canary_tier_spend_driver_queue)]
    pub fn driver_queue_tier_io(&self) -> (u64, u64) {
        tier_io_of(&self.ops)
    }

    /// Barrier ops the disk holds now, every kind together: submitted by
    /// the plane and kept from the device until the hold lifts — the
    /// harness's own reading of a held barrier, no product counter.
    pub fn held_syncs(&self) -> usize {
        let held = self.held_barriers();
        held.standalone + held.frames() + held.directories
    }

    /// The barrier ops the disk holds now, counted by the kind each was held
    /// as: the harness's own reading of which barriers a hold keeps, no
    /// product counter.
    pub fn held_barriers(&self) -> HeldBarriers {
        let mut held = HeldBarriers::default();
        for op in &self.held_ops {
            match op.key {
                HoldKey::File { kind, .. } => match kind {
                    BarrierKind::Standalone => held.standalone += 1,
                    BarrierKind::Linked => held.linked += 1,
                    BarrierKind::WriteThrough => held.write_through += 1,
                },
                HoldKey::Directory(_) => held.directories += 1,
                HoldKey::Create { .. } => {}
            }
        }
        held
    }

    /// Creates of a tier file the disk holds now ([`SimDisk::hold_creates`]).
    pub fn held_creates(&self) -> usize {
        self.held_ops.iter().filter(|held| matches!(held.key, HoldKey::Create { .. })).count()
    }

    /// Tier reads the disk holds now ([`SimDisk::hold_reads`]): issued by
    /// the cell's cold engine and kept from the device until the hold lifts
    /// — the harness's own reading of a queued read, no product counter.
    pub fn held_reads(&self) -> usize {
        self.held_reads.len()
    }

    /// Whether a write or a sync on a file `named` accepts is submitted
    /// and not completed: deferred on the device's timeline, or held by
    /// the disk. Reads do not count. The device's own reading, no product
    /// counter.
    pub fn io_in_flight_named(&self, named: fn(&std::path::Path) -> bool) -> bool {
        let Some(disk) = self.disk.as_ref() else { return false };
        let pending = self.pending_syncs.iter().filter_map(|pending| match pending.kind {
            PendingKind::Fsync { fd, .. }
            | PendingKind::WriteThrough { fd, .. }
            | PendingKind::Write { fd, .. } => Some(fd),
            // A directory names no file.
            PendingKind::Read { .. } | PendingKind::Open(_) | PendingKind::DirSync { .. } => None,
        });
        let held = self.held_ops.iter().filter_map(|held| held.key.file());
        let mut fds = pending.chain(held);
        fds.any(|fd| disk.fd_named(fd, named))
    }

    /// Whether the last `submit_and_reap` carried a write or a sync on a
    /// file `named` accepts, from the loop's own ops; a held barrier it
    /// released (a standalone fdatasync, a write with its linked fdatasync
    /// or a write-through write, [`HeldBarriers`]) was in flight already and
    /// is not counted.
    pub fn submitted_named(&self, named: fn(&std::path::Path) -> bool) -> bool {
        let Some(disk) = self.disk.as_ref() else { return false };
        self.submitted_io.iter().any(|&fd| disk.fd_named(fd, named))
    }
}

/// Barrier ops held whole by the disk, counted by kind
/// ([`SimDriver::held_barriers`]): one driver's, so one cell's.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct HeldBarriers {
    /// Standalone fdatasyncs.
    pub standalone: usize,
    /// Writes with their linked fdatasync.
    pub linked: usize,
    /// Write-through writes.
    pub write_through: usize,
    /// Syncs of a directory.
    pub directories: usize,
}

impl HeldBarriers {
    /// The held writes that carry a frame's barrier: a linked sync or a
    /// write-through write.
    #[must_use]
    pub fn frames(self) -> usize {
        self.linked + self.write_through
    }
}

/// What a hold reads of an op.
#[derive(Copy, Clone, Debug)]
enum HoldKey {
    /// A file's barrier.
    File { fd: RawFd, kind: BarrierKind },
    /// A directory's sync. It carries no file's bytes, so no hold of a file's
    /// barriers keeps it: the disk arms its own.
    Directory(DirFd),
    /// A tier file's create.
    Create { dir: DirFd, name: StableName },
}

impl HoldKey {
    /// `op`'s, `None` for an op no hold of these keeps: the one place an op is
    /// read for them, so a new op that carries a barrier cannot pass unread.
    fn of(op: &IoOp) -> Option<HoldKey> {
        let file = |fd: &RawFd, kind| Some(HoldKey::File { fd: *fd, kind });
        match op {
            IoOp::Fdatasync { fd, .. } => file(fd, BarrierKind::Standalone),
            IoOp::LogWrite { fd, barrier, .. } => match barrier {
                WriteBarrier::LinkedFsync { .. } => file(fd, BarrierKind::Linked),
                WriteBarrier::WriteThrough => file(fd, BarrierKind::WriteThrough),
                WriteBarrier::None => None,
            },
            IoOp::DirSync { fd, .. } => Some(HoldKey::Directory(*fd)),
            IoOp::TierCreate { dir, name, .. } => Some(HoldKey::Create { dir: *dir, name: *name }),
            IoOp::AcceptArm { .. }
            | IoOp::RecvArm { .. }
            | IoOp::RecvDisarm { .. }
            | IoOp::Send { .. }
            | IoOp::Close { .. }
            | IoOp::TierRead { .. }
            | IoOp::TierOpen { .. } => None,
        }
    }

    /// Whether the disk keeps an op of this key now. With no hold armed the
    /// disk reads nothing more.
    fn held_now(&self, disk: &SimDisk) -> bool {
        match self {
            HoldKey::File { fd, kind } => disk.barrier_held(*fd, *kind),
            HoldKey::Directory(dir) => disk.directory_sync_held(*dir),
            HoldKey::Create { dir, name } => disk.create_held(*dir, stable_name(name)),
        }
    }

    /// The file whose bytes the op carries to the device.
    fn file(&self) -> Option<RawFd> {
        match self {
            HoldKey::File { fd, .. } => Some(*fd),
            HoldKey::Directory(_) | HoldKey::Create { .. } => None,
        }
    }
}

/// An op the disk keeps from the device until its hold lifts: what it was held
/// by, and the mark of its submission. A sync is sent when the loop submits it,
/// however long the device then takes: no write that lands and no name made
/// while it is held is under it.
#[derive(Debug)]
struct HeldOp {
    key: HoldKey,
    sent: SyncMark,
    op: IoOp,
}

/// The one hold check of a driver entry, before the op's arm: an op the
/// disk holds goes whole onto the held list with its key, read here once, so
/// nothing of it is observed or drawn until its hold lifts; any other op is
/// handed back to its arm. A directory's sync was sent as the entry began, at
/// `entered`: a name made by a create the same entry ended is not under it. An
/// op with no key reads the disk not at all.
fn hold_or_pass(
    disk: Option<&SimDisk>,
    held_ops: &mut Vec<HeldOp>,
    entered: Option<SyncMark>,
    op: IoOp,
) -> Option<IoOp> {
    let (Some(disk), Some(key)) = (disk, HoldKey::of(&op)) else { return Some(op) };
    if !key.held_now(disk) {
        return Some(op);
    }
    let sent = match key {
        HoldKey::Directory(_) => entered.expect("the disk's mark at this entry"),
        HoldKey::File { .. } | HoldKey::Create { .. } => disk.sync_mark(),
    };
    held_ops.push(HeldOp { key, sent, op });
    None
}

/// Moves every held op whose hold has lifted, or whose descriptor has
/// closed, to the front of `ops`, in submission order, so the driver entry
/// submits it first. Each is read by the key it was held by. Returns each
/// released sync's token with the mark it was sent at. A free function over
/// the fields, so the drain's `net` borrow stays disjoint.
fn release_held(
    disk: Option<&SimDisk>,
    held_ops: &mut Vec<HeldOp>,
    ops: &mut Vec<IoOp>,
) -> Vec<(CompletionToken, SyncMark)> {
    let mut sent = Vec::new();
    let Some(disk) = disk else { return sent };
    if held_ops.iter().all(|held| held.key.held_now(disk)) {
        return sent;
    }
    let mut released = Vec::new();
    let mut kept = Vec::with_capacity(held_ops.len());
    for held in held_ops.drain(..) {
        if held.key.held_now(disk) {
            kept.push(held);
        } else {
            if let IoOp::Fdatasync { token, .. } | IoOp::DirSync { token, .. } = held.op {
                sent.push((token, held.sent));
            }
            released.push(held.op);
        }
    }
    *held_ops = kept;
    ops.splice(0..0, released);
    sent
}

/// The mark the sync of `token` was sent at, one the disk had `released`.
fn mark_of(released: &[(CompletionToken, SyncMark)], token: CompletionToken) -> Option<SyncMark> {
    released.iter().find(|(of, _)| *of == token).map(|&(_, sent)| sent)
}

/// Moves every held tier read whose hold has lifted to the front of `ops`,
/// in submission order, ahead of the released syncs' turn: a read held
/// before the drain's own ops is submitted first, as the held syncs are.
fn release_held_reads(disk: Option<&SimDisk>, held_reads: &mut Vec<IoOp>, ops: &mut Vec<IoOp>) {
    let Some(disk) = disk else { return };
    let held = |op: &IoOp| match op {
        IoOp::TierRead { fd, .. } => disk.read_held(*fd),
        IoOp::LogWrite { .. }
        | IoOp::Fdatasync { .. }
        | IoOp::TierOpen { .. }
        | IoOp::TierCreate { .. }
        | IoOp::DirSync { .. }
        | IoOp::AcceptArm { .. }
        | IoOp::RecvArm { .. }
        | IoOp::RecvDisarm { .. }
        | IoOp::Send { .. }
        | IoOp::Close { .. } => false,
    };
    if held_reads.iter().all(&held) {
        return;
    }
    let mut released = Vec::new();
    let mut kept = Vec::with_capacity(held_reads.len());
    for op in held_reads.drain(..) {
        if held(&op) {
            kept.push(op);
        } else {
            released.push(op);
        }
    }
    *held_reads = kept;
    ops.splice(0..0, released);
}

/// The tier-class bytes and ops among `ops`, by each op's token class.
pub(crate) fn tier_io_of(ops: &[IoOp]) -> (u64, u64) {
    let is_tier = |token: CompletionToken| IoClass::of(token.class()) == Some(IoClass::TierFlush);
    let mut tally = (0u64, 0u64);
    for op in ops {
        match op {
            IoOp::LogWrite { data, token, .. } if is_tier(*token) => {
                tally.0 += u64::from(data.len());
                tally.1 += 1;
            }
            IoOp::Fdatasync { token, .. } | IoOp::DirSync { token, .. } if is_tier(*token) => {
                tally.1 += 1;
            }
            IoOp::LogWrite { .. }
            | IoOp::Fdatasync { .. }
            | IoOp::AcceptArm { .. }
            | IoOp::RecvArm { .. }
            | IoOp::RecvDisarm { .. }
            | IoOp::Send { .. }
            | IoOp::Close { .. }
            | IoOp::TierRead { .. }
            | IoOp::TierOpen { .. }
            | IoOp::TierCreate { .. }
            | IoOp::DirSync { .. } => {}
        }
    }
    tally
}

/// One driver entry's tier writes folded into `tally` by the namespace
/// directory each write's file sits in.
fn tally_tier_dirs(disk: Option<&SimDisk>, ops: &[IoOp], tally: &mut TierDirTally) {
    tally.entries += 1;
    tally.entry.clear();
    for op in ops {
        let IoOp::LogWrite { fd, data, token, .. } = op else { continue };
        if IoClass::of(token.class()) != Some(IoClass::TierFlush) {
            continue;
        }
        let names = disk.map(|disk| disk.file_fd_names(*fd)).unwrap_or_default();
        let Some(ns) = names.iter().find_map(|name| ns_dir_of(name)) else {
            tally.unnamed_writes += 1;
            continue;
        };
        let bytes = u64::from(data.len());
        match tally.entry.iter_mut().find(|row| row.ns == ns) {
            Some(row) => {
                row.writes += 1;
                row.bytes += bytes;
            }
            None => tally.entry.push(TierDirWrites { ns, writes: 1, bytes }),
        }
    }
}

/// The `<id>` of the `ns-<id>` directory right under a `shard-N` directory
/// that `path` sits in: how the data directory lays out a namespace's
/// files. `None` for any other path.
fn ns_dir_of(path: &std::path::Path) -> Option<u32> {
    let mut parts = path.components().map(|part| part.as_os_str().to_str());
    parts.find(|part| part.is_some_and(|part| part.starts_with("shard-")))?;
    parts.next()??.strip_prefix("ns-")?.parse().ok()
}

/// Queue a deferred op in due order. Write-through and plain-write draws
/// do not ride the serial flush timeline, so they may be due before an
/// earlier-queued fsync — insert, never append. A free function over the
/// field so the drain loop's `net` borrow stays disjoint.
fn defer(pending_syncs: &mut Vec<PendingSync>, pending: PendingSync) {
    let at = pending_syncs.partition_point(|p| p.due <= pending.due);
    pending_syncs.insert(at, pending);
}

/// Execute one write-through barrier against the disk (ADR-0086 D8):
/// durable at completion. `Plant::FsyncLies` applies — a `LogWritten`
/// that persisted nothing is the canary the ack-stream oracle must catch.
fn write_through(
    disk: &SimDisk,
    plant: Plant,
    fd: i32,
    offset: FileOffset,
    data: &StableBytes,
) -> CompletionResult {
    let result = if plant == Plant::FsyncLies {
        disk.driver_write_at(fd, offset, stable_slice(data))
    } else {
        disk.driver_write_through(fd, offset, stable_slice(data))
    };
    match result {
        Ok(()) => CompletionResult::LogWritten,
        Err(err) => CompletionResult::Error { errno: write_errno(&err), buf: None },
    }
}

/// Execute one deferred plain write against the disk's volatile layer
/// (ADR-0087 D7): `LogWritten` means reached the file, never durable.
fn plain_write(
    disk: &SimDisk,
    fd: i32,
    offset: FileOffset,
    data: &StableBytes,
) -> CompletionResult {
    match disk.driver_write_at(fd, offset, stable_slice(data)) {
        Ok(()) => CompletionResult::LogWritten,
        Err(err) => CompletionResult::Error { errno: write_errno(&err), buf: None },
    }
}

/// A close's end. A file's descriptor is the disk's; a socket's has no table to
/// be closed in twice.
fn close_file(disk: Option<&SimDisk>, fd: RawFd) -> CompletionResult {
    let disk = disk.filter(|disk| disk.is_file_fd(fd));
    match disk.map(|disk| disk.driver_close(fd)) {
        None | Some(Ok(())) => CompletionResult::Closed,
        Some(Err(err)) => CompletionResult::Error { errno: write_errno(&err), buf: None },
    }
}

/// A `DirSync`'s end against the disk. `Plant::FsyncLies` applies, as to every
/// barrier: a `Synced` that covered nothing.
fn dir_sync(disk: &SimDisk, plant: Plant, dir: DirFd, sent: SyncMark) -> CompletionResult {
    if plant == Plant::FsyncLies {
        return CompletionResult::Synced;
    }
    match disk.driver_sync_directory_sent(dir, sent) {
        Ok(()) => CompletionResult::Synced,
        Err(err) => CompletionResult::Error { errno: write_errno(&err), buf: None },
    }
}

/// The end of a tier file's open, or of its create, against the disk.
fn open_tier(disk: &SimDisk, opening: Opening) -> CompletionResult {
    let (dir, name) = (opening.dir, stable_name(&opening.name));
    let opened = match opening.makes {
        Makes::Nothing => disk.driver_open_tier(dir, name, opening.mode),
        Makes::TheFile => disk.driver_create_tier(dir, name, opening.mode),
    };
    match opened {
        Ok(fd) => CompletionResult::TierOpened { fd },
        Err(err) => CompletionResult::Error { errno: write_errno(&err), buf: None },
    }
}

/// The errno a failed sim write reports, as a kernel would: an OS error
/// the disk raised passes through (`EBADF` on a closed fd — F-L01-02),
/// the disk's `InvalidInput` (a direct write the filesystem refuses —
/// ADR-0088 D3 as amended, the checkpoint's in-band downgrade signal)
/// is `EINVAL`, a disk past its capacity `ENOSPC`; everything else (the
/// dead switch) is `EIO`.
fn write_errno(err: &std::io::Error) -> i32 {
    if let Some(errno) = err.raw_os_error() {
        return errno;
    }
    let kind = err.kind();
    if kind == std::io::ErrorKind::InvalidInput {
        libc::EINVAL
    } else if kind == std::io::ErrorKind::StorageFull {
        libc::ENOSPC
    } else {
        libc::EIO
    }
}

/// Audited unsafe (see `SAFETY.md`): a backend driver executing an op
/// reads its `StableBytes` payload.
fn stable_slice(data: &StableBytes) -> &[u8] {
    // SAFETY: the plane holds the staging `FrameLease` until this op's
    // terminal completion (the `StableBytes::new` contract, ADR-0013);
    // we are inside `submit_and_reap`, strictly before that completion
    // is delivered, so the bytes are live, at this address, unmodified.
    unsafe { std::slice::from_raw_parts(data.as_ptr(), data.len() as usize) }
}

/// Audited unsafe (see `SAFETY.md`): a backend driver executing an open or a
/// create reads its `StableName`, the NUL left out.
fn stable_name(name: &StableName) -> &[u8] {
    // SAFETY: the asker keeps the name's bytes live, at this address and
    // unmodified until the op's terminal completion (the `StableName::new`
    // contract), whoever was cancelled; we are inside `submit_and_reap`,
    // strictly before that completion is delivered, and `len` is the
    // constructor's count of the bytes before the NUL.
    unsafe { std::slice::from_raw_parts(name.as_ptr().cast(), name.len()) }
}

/// Audited unsafe (see `SAFETY.md`): a backend driver executing a
/// `TierRead` fills its `StableBytesMut` target (M4-S04). The mut-from-
/// ref shape is the point: `StableBytesMut` is a `Copy` raw-pointer
/// capability whose exclusivity comes from its constructor's contract,
/// not from the borrow — exactly what the uring tier hands the kernel.
#[allow(clippy::mut_from_ref)]
fn stable_mut_slice(buf: &StableBytesMut) -> &mut [u8] {
    // SAFETY: the issuing command holds the aligned-pool lease and does
    // not touch the buffer until this op's terminal completion (the
    // `StableBytesMut::new` contract); we are inside `submit_and_reap`,
    // strictly before that completion is delivered, so the bytes are
    // live, at this address, and unaliased.
    unsafe { std::slice::from_raw_parts_mut(buf.as_mut_ptr(), buf.len() as usize) }
}

/// Applies a `RecvArm`. The end of stream ends a receive (ADR-0196 A1.3),
/// so the net refuses an arm for an fd whose EOF it posted, its invariant
/// `recv-armed-after-eof`.
fn arm_recv(fd: RawFd, conn: &mut SimConn, token: CompletionToken, violations: &mut Violations) {
    if conn.eof_posted {
        violations
            .push(Clause::here(), format!("recv-armed-after-eof: fd {fd} was armed after its EOF"));
        return;
    }
    if conn.client_closed && conn.disarmed && !conn.recv_armed {
        conn.rearmed_after_fin = true;
    }
    conn.recv_armed = true;
    conn.recv_token = Some(token);
    conn.late = 0;
}

/// Takes a `Send` for a connection the server has not closed: its bytes
/// reach the client, or a reset client answers `ECONNRESET`.
fn take_send(
    conn: &mut SimConn,
    pool: &BufferPool,
    buf: inf_alloc::BufferId,
    len: u32,
    reset_send_errors: &mut u64,
) -> CompletionResult {
    if conn.eof_posted {
        conn.sends_after_eof += 1;
    }
    if conn.client_reset {
        *reset_send_errors += 1;
        return CompletionResult::Error { errno: libc::ECONNRESET, buf: Some(buf) };
    }
    conn.to_client.extend_from_slice(&pool.bytes(buf)[..len as usize]);
    CompletionResult::Sent { buf }
}

impl CellNet {
    /// Completes each held `Send` its client has read room for.
    fn release_held_sends(&mut self, pool: &BufferPool, out: &mut Vec<Completion>) {
        let CellNet { conns, held_sends, reset_send_errors, .. } = self;
        held_sends.retain(|fd| {
            let Some(conn) = conns.get_mut(fd) else { return false };
            let Some(HeldSend { buf, len, token }) = conn.held_send else { return false };
            if !conn.takes(len) {
                return true;
            }
            conn.held_send = None;
            let result = take_send(conn, pool, buf, len, reset_send_errors);
            out.push(Completion { token, result });
            false
        });
    }

    /// Deliver one seeded chunk per armed connection per reap (BTreeMap
    /// order = deterministic). Chunk boundaries are random so spanning
    /// frames exercise the parser's accumulator on every run. Under a hold
    /// ([`CellNet::hold_receives`]) a connection's turn comes a few reaps
    /// apart and posts several, `out` past `before` this reap's completions.
    fn deliver_receives(
        &mut self,
        pool: &mut BufferPool,
        before: usize,
        out: &mut Vec<Completion>,
    ) {
        self.reaps += 1;
        let mut fds: Vec<RawFd> = self.conns.keys().copied().collect();
        let Some(hold) = self.hold else {
            for fd in fds {
                self.deliver_buffer(fd, pool, out);
            }
            return;
        };
        let first = out.len();
        if !fds.is_empty() {
            let turn = (self.rng.next_u64() as usize) % fds.len();
            fds.rotate_left(turn);
        }
        for fd in fds {
            if self.conns.get(&fd).is_none_or(|conn| conn.held_until > self.reaps) {
                continue;
            }
            let most = 1 + self.rng.next_u64() % u64::from(hold.buffers);
            let mut posted = 0;
            while posted < most && self.deliver_buffer(fd, pool, out) {
                posted += 1;
            }
            self.receive_bursts += u64::from(posted > 1);
            if posted > 0
                && let Some(conn) = self.conns.get_mut(&fd)
            {
                conn.held_until = self.reaps + 1 + self.rng.next_u64() % hold.reaps;
            }
        }
        // No order holds between a receive's completion and a send's.
        if self.rng.next_u64().is_multiple_of(2) {
            out[before..].rotate_left(first - before);
        }
    }

    /// One buffer of `fd`'s bytes, or its end once they are taken, posted to
    /// its receive. Whether it was a buffer of bytes, so more may follow it.
    fn deliver_buffer(
        &mut self,
        fd: RawFd,
        pool: &mut BufferPool,
        out: &mut Vec<Completion>,
    ) -> bool {
        let CellNet {
            conns,
            rng,
            plant,
            plant_fired,
            delivery,
            eof_with_data,
            late_delivered,
            end_after_disarm,
            ..
        } = self;
        let Some(conn) = conns.get_mut(&fd) else { return false };
        // A disarm lands as a cancel: the buffers completed before it
        // still arrive, and an end of stream among them if the leg asks.
        let late = !conn.recv_armed && conn.late > 0;
        if !(conn.recv_armed || late) || conn.server_closed || conn.suppressed {
            return false;
        }
        let token = conn.recv_token.expect("an armed receive has a token");
        if conn.to_server.is_empty() {
            if conn.client_closed && (!late || *end_after_disarm) {
                post_end(conn, token, pool, out);
            }
            return false;
        }
        if *eof_with_data && conn.client_closed && !late {
            post_with_end(conn, token, pool, out);
            return false;
        }
        // The lost-wakeup plant: one seeded readiness edge vanishes.
        if *plant == Plant::LostWakeup && !*plant_fired && rng.next_u64() % 256 == 0 {
            conn.suppressed = true;
            *plant_fired = true;
            return false;
        }
        let Some(buf) = pool.try_lease(LeaseKind::Recv) else { return false };
        let max = conn.to_server.len().min(pool.buf_size());
        let chunk = match delivery {
            Delivery::Whole => max,
            Delivery::Chunked => 1 + (rng.next_u64() as usize) % max,
        };
        let bytes = pool.bytes_mut(buf);
        for (i, b) in conn.to_server.drain(..chunk).enumerate() {
            bytes[i] = b;
        }
        conn.data_after_eof |= conn.eof_posted;
        if late {
            conn.late -= 1;
            *late_delivered += 1;
        }
        out.push(Completion { token, result: CompletionResult::Recv { buf, len: chunk as u32 } });
        true
    }
}

/// The end of a stream ends its receive, armed or disarmed.
fn end_receive(conn: &mut SimConn) {
    conn.ended_after_disarm = !conn.recv_armed;
    conn.recv_armed = false;
    conn.late = 0;
}

/// Posts a closed client's end once the server has taken its bytes: the
/// receive error of a reset, or the EOF, a zero-length receive with a leased
/// buffer (the contract), which a dry pool leaves for a later reap.
fn post_end(
    conn: &mut SimConn,
    token: CompletionToken,
    pool: &mut BufferPool,
    out: &mut Vec<Completion>,
) {
    if conn.client_reset {
        end_receive(conn);
        let result = CompletionResult::Error { errno: libc::ECONNRESET, buf: None };
        out.push(Completion { token, result });
        return;
    }
    let Some(buf) = pool.try_lease(LeaseKind::Recv) else { return };
    end_receive(conn);
    conn.eof_posted = true;
    conn.ended_after_rearm = conn.rearmed_after_fin;
    out.push(Completion { token, result: CompletionResult::Recv { buf, len: 0 } });
}

/// The shared reap of a closed client (`eof_with_data`): its remaining bytes,
/// up to one receive buffer, and, when they were the last, its end in the
/// same reap, data first. A reset client's end is its receive error.
fn post_with_end(
    conn: &mut SimConn,
    token: CompletionToken,
    pool: &mut BufferPool,
    out: &mut Vec<Completion>,
) {
    let Some(buf) = pool.try_lease(LeaseKind::Recv) else { return };
    let chunk = conn.to_server.len().min(pool.buf_size());
    let bytes = pool.bytes_mut(buf);
    for (i, b) in conn.to_server.drain(..chunk).enumerate() {
        bytes[i] = b;
    }
    let data = Completion { token, result: CompletionResult::Recv { buf, len: chunk as u32 } };
    if !conn.to_server.is_empty() {
        out.push(data);
        return;
    }
    // Canary: the end is posted before the chunk it follows.
    #[cfg(inf_canary_net_data_after_eof)]
    post_end(conn, token, pool, out);
    conn.data_after_eof |= conn.eof_posted;
    out.push(data);
    let posted = out.len();
    if !conn.eof_posted {
        post_end(conn, token, pool, out);
    }
    if out.len() > posted {
        conn.shared_reaps += 1;
    }
}

impl HoldsRing for SimDriver {
    fn pin(&self, _seal: &LoopSeal) -> Option<&Pinned> {
        Some(&self.pinned)
    }

    /// A driver with no directory has nothing to give back; what it deferred
    /// is touched only by a later call, which a released loop never makes.
    fn release_hold(&mut self, _seal: &LoopSeal) -> CellMemory {
        CellMemory::Free
    }
}

impl BackendDriver for SimDriver {
    fn push(&mut self, op: IoOp) {
        self.ops.push(op);
    }

    fn submit_and_reap(
        &mut self,
        pool: &mut BufferPool,
        wait: Wait,
        out: &mut Vec<Completion>,
    ) -> io::Result<usize> {
        self.wait = Some(wait);
        self.submitted_io.clear();
        for op in &self.ops {
            if let IoOp::LogWrite { fd, .. } | IoOp::Fdatasync { fd, .. } = op {
                self.submitted_io.push(*fd);
            }
        }
        let before = out.len();
        let mut net = self.net.borrow_mut();
        let submitted = self.ops.len() as u64;
        let (tier_bytes, tier_ops) = tier_io_of(&self.ops);
        self.observed.tier_pass_bytes_max = self.observed.tier_pass_bytes_max.max(tier_bytes);
        self.observed.tier_pass_ops_max = self.observed.tier_pass_ops_max.max(tier_ops);
        if let Some(tally) = self.tier_dirs.as_mut() {
            tally_tier_dirs(self.disk.as_ref(), &self.ops, tally);
        }

        // What a directory's sync of this entry covers. The loop pushed it
        // before it could reap a create this entry ends, and a ring runs the
        // two side by side (ADR-0255 D7).
        let entered = self.disk.as_ref().map(SimDisk::sync_mark);
        // M2.5-S14: release fsyncs whose device service time elapsed.
        // The flush is deferred WITH the completion — during the stall
        // window the bytes are page-cache volatile, so a power cut must
        // eat them and the watermark must not have advanced. Deferring
        // only the CQE while flushing early would defeat the oracle.
        if !self.pending_syncs.is_empty() {
            let now = self.clock.as_ref().expect("pending syncs imply a stall clock").now();
            while self.pending_syncs.first().is_some_and(|sync| sync.due <= now) {
                let PendingSync { at, token, kind, .. } = self.pending_syncs.remove(0);
                self.times.set(self.times.get().with(&kind, at, now));
                let disk = self.disk.as_ref().expect("pending syncs imply a disk");
                let result = match kind {
                    PendingKind::WriteThrough { fd, offset, data } => {
                        write_through(disk, net.plant, fd, offset, &data)
                    }
                    PendingKind::Write { fd, offset, data, linked } => {
                        let result = plain_write(disk, fd, offset, &data);
                        let written = matches!(result, CompletionResult::LogWritten);
                        // The write's token ends first, landed or failed: a
                        // linked pair completes in its order (ADR-0013).
                        out.push(Completion { token, result });
                        // The linked sync starts only now (IO_LINK) —
                        // and only if the write succeeded (a failed write
                        // cancels its chain, ADR-0013).
                        if let Some(sync) = linked {
                            if written {
                                let due = disk.schedule_fsync(now.0).map(Nanos).unwrap_or(now);
                                let kind = PendingKind::Fsync { fd, sent: disk.sync_mark() };
                                let pending = PendingSync { due, at: now, token: sync, kind };
                                defer(&mut self.pending_syncs, pending);
                            } else {
                                out.push(Completion {
                                    token: sync,
                                    result: CompletionResult::Error {
                                        errno: libc::ECANCELED,
                                        buf: None,
                                    },
                                });
                            }
                        }
                        continue;
                    }
                    PendingKind::Read { fd, offset, buf } => {
                        let target = stable_mut_slice(&buf);
                        match disk.driver_read_at(fd, offset, target) {
                            Ok(n) if n == target.len() => CompletionResult::TierRead,
                            Ok(_) | Err(_) => {
                                CompletionResult::Error { errno: libc::EIO, buf: None }
                            }
                        }
                    }
                    PendingKind::DirSync { dir, sent } => dir_sync(disk, net.plant, dir, sent),
                    PendingKind::Open(opening) => open_tier(disk, opening),
                    // Plant::FsyncLies (ADR-0021 D4) holds here too: Synced
                    // without the flush — the canary the oracle must catch.
                    PendingKind::Fsync { .. } if net.plant == Plant::FsyncLies => {
                        CompletionResult::Synced
                    }
                    PendingKind::Fsync { fd, sent } => match disk.driver_fdatasync_sent(fd, sent) {
                        Ok(()) => CompletionResult::Synced,
                        Err(_) => CompletionResult::Error { errno: libc::EIO, buf: None },
                    },
                };
                out.push(Completion { token, result });
            }
        }

        for (fd, token) in self.closing.drain(..) {
            out.push(Completion { token, result: close_file(self.disk.as_ref(), fd) });
        }

        if !net.held_sends.is_empty() {
            net.release_held_sends(pool, out);
        }

        let at = self.clock.as_ref().map_or(Nanos::ZERO, |clock| clock.now());
        // Reused backing storage: the drain below may push deferred
        // syncs, which needs `self` free of the `ops` borrow.
        let mut ops = core::mem::take(&mut self.ops);
        let released = release_held(self.disk.as_ref(), &mut self.held_ops, &mut ops);
        release_held_reads(self.disk.as_ref(), &mut self.held_reads, &mut ops);
        for op in ops.drain(..) {
            let held = hold_or_pass(self.disk.as_ref(), &mut self.held_ops, entered, op);
            let Some(op) = held else {
                continue;
            };
            match op {
                IoOp::AcceptArm { token, .. } => {
                    net.accept_arms += 1;
                    if net.accept_parked.take().is_some() {
                        net.accept_resumes += 1;
                    }
                    net.accept_armed = true;
                    net.accept_token = Some(token);
                }
                IoOp::RecvArm { fd, token } => {
                    let CellNet { conns, violations, .. } = &mut *net;
                    if let Some(conn) = conns.get_mut(&fd) {
                        arm_recv(fd, conn, token, violations);
                    }
                }
                IoOp::RecvDisarm { fd } => {
                    let late = match net.hold {
                        None => net.late_buffers,
                        Some(hold) => 1 + (net.rng.next_u64() % u64::from(hold.buffers)) as u32,
                    };
                    if let Some(conn) = net.conns.get_mut(&fd) {
                        conn.recv_armed = false;
                        conn.disarmed = true;
                        conn.late = late;
                    }
                }
                IoOp::Send { fd, buf, len, token } => {
                    let CellNet { conns, reset_send_errors, held_sends, violations, .. } =
                        &mut *net;
                    let result =
                        match conns.get_mut(&fd) {
                            Some(conn) if !conn.server_closed && !conn.takes(len) => {
                                conn.held_send = Some(HeldSend { buf, len, token });
                                held_sends.push(fd);
                                continue;
                            }
                            Some(conn) if !conn.server_closed => {
                                take_send(conn, pool, buf, len, reset_send_errors)
                            }
                            // The server pushed this fd's `Close` before the send:
                            // a closing slot holds no descriptor to send from, so
                            // the plane sent bytes it had no socket for.
                            Some(_) => {
                                violations.push(Clause::here(), format!(
                                "bytes-after-close: fd {fd} was sent {len} B after its Close"
                            ));
                                CompletionResult::Error { errno: libc::EPIPE, buf: Some(buf) }
                            }
                            None => CompletionResult::Error { errno: libc::EPIPE, buf: Some(buf) },
                        };
                    out.push(Completion { token, result });
                }
                // Canary: an extent's close ends in the entry that pushed it.
                IoOp::Close { fd, token }
                    if token.class() == TokenClass::ExtentClose
                        && !cfg!(inf_canary_extent_close_same_entry) =>
                {
                    self.closing.push((fd, token));
                }
                IoOp::Close { fd, token } => {
                    if let Some(conn) = net.conns.get_mut(&fd) {
                        conn.server_closed = true;
                        conn.recv_armed = false;
                        // A close cancels the send in flight on its fd, which
                        // completes before the close does.
                        if let Some(HeldSend { buf, token, .. }) = conn.held_send.take() {
                            let result =
                                CompletionResult::Error { errno: libc::ECANCELED, buf: Some(buf) };
                            out.push(Completion { token, result });
                        }
                    }
                    let result = close_file(self.disk.as_ref(), fd);
                    out.push(Completion { token, result });
                    // An fd returned: an exhaustion-parked arm resumes
                    // (the driver contract's own resume path); a broken
                    // listener waits for the consumer's `AcceptArm`.
                    if net.accept_parked.is_some_and(AcceptPark::resumes_on_close) {
                        net.accept_parked = None;
                        net.accept_resumes += 1;
                    }
                }
                // The simulated disk (M2-S18, ADR-0020 D7). Completion
                // order is submission order — the group-commit ledger
                // already tolerates cross-fd reordering (ADR-0013);
                // *survival* reordering is the disk model's job.
                IoOp::LogWrite { fd, offset, data, token, barrier } => {
                    let disk = self
                        .disk
                        .as_ref()
                        .expect("durable sim scenarios construct SimDriver::with_disk (M2-S18)");
                    let len = u64::from(data.len());
                    self.observed.note(token, len);
                    if let Some(sync) = barrier.fsync_token() {
                        self.observed.note(sync, 0);
                    }
                    if matches!(barrier, WriteBarrier::WriteThrough) {
                        // Write-through (ADR-0086 D8): the write IS the
                        // barrier. Under the stall model it lands AND
                        // completes at its drawn time — nothing reaches
                        // the disk during the service window.
                        if let Some(due) = self.schedule_through(disk, len) {
                            let kind = PendingKind::WriteThrough { fd, offset, data };
                            defer(&mut self.pending_syncs, PendingSync { due, at, token, kind });
                            continue;
                        }
                        let result = write_through(disk, net.plant, fd, offset, &data);
                        out.push(Completion { token, result });
                        continue;
                    }
                    let fsync_token = barrier.fsync_token();
                    // Plain write under the stall model (ADR-0087 D7): it
                    // lands at its own drawn time, independent of every
                    // other op; its linked sync is scheduled at landing.
                    if let Some(due) = self.schedule_write(disk, len) {
                        let kind = PendingKind::Write { fd, offset, data, linked: fsync_token };
                        defer(&mut self.pending_syncs, PendingSync { due, at, token, kind });
                        continue;
                    }
                    match disk.driver_write_at(fd, offset, stable_slice(&data)) {
                        Ok(()) => {
                            out.push(Completion { token, result: CompletionResult::LogWritten });
                            if let Some(sync) = fsync_token {
                                // Stall device (M2.5-S14): the linked
                                // fsync defers to its drawn completion
                                // time — flush AND CQE together, above.
                                if let Some(due) = self.schedule_sync(disk) {
                                    let kind = PendingKind::Fsync { fd, sent: disk.sync_mark() };
                                    let pending = PendingSync { due, at, token: sync, kind };
                                    defer(&mut self.pending_syncs, pending);
                                    continue;
                                }
                                // Plant::FsyncLies (ADR-0021 D4): report
                                // Synced without flushing — the canary the
                                // durability oracle must catch.
                                let result = if net.plant == Plant::FsyncLies {
                                    CompletionResult::Synced
                                } else {
                                    match disk.driver_fdatasync(fd) {
                                        Ok(()) => CompletionResult::Synced,
                                        Err(_) => {
                                            CompletionResult::Error { errno: libc::EIO, buf: None }
                                        }
                                    }
                                };
                                out.push(Completion { token: sync, result });
                            }
                        }
                        Err(err) => {
                            // Uring linked-chain contract: the failed write
                            // cancels its linked sync — `Synced` can never
                            // cover a failed prefix (ADR-0013).
                            out.push(Completion {
                                token,
                                result: CompletionResult::Error {
                                    errno: write_errno(&err),
                                    buf: None,
                                },
                            });
                            if let Some(sync) = fsync_token {
                                out.push(Completion {
                                    token: sync,
                                    result: CompletionResult::Error {
                                        errno: libc::ECANCELED,
                                        buf: None,
                                    },
                                });
                            }
                        }
                    }
                }
                IoOp::TierRead { fd, offset, buf, token } => {
                    let disk = self
                        .disk
                        .as_ref()
                        .expect("tiered sim scenarios construct SimDriver::with_disk (M4-S04)");
                    // A held read reaches the device only once its hold
                    // lifts: it is observed then, not now.
                    if disk.read_held(fd) {
                        self.held_reads.push(IoOp::TierRead { fd, offset, buf, token });
                        continue;
                    }
                    self.observed.read_bytes += u64::from(buf.len());
                    self.observed.read_ops += 1;
                    // Bandwidth model (ADR-0088 D8): the read lands at its
                    // drawn time; with no read rate it completes inline
                    // exactly as before.
                    if let Some(due) = self.schedule_read(disk, u64::from(buf.len())) {
                        let kind = PendingKind::Read { fd, offset, buf };
                        defer(&mut self.pending_syncs, PendingSync { due, at, token, kind });
                        continue;
                    }
                    let target = stable_mut_slice(&buf);
                    // The op contract: `TierRead` means the buffer is
                    // FULL; EOF inside the flushed range is corruption.
                    let result = match disk.driver_read_at(fd, offset, target) {
                        Ok(n) if n == target.len() => CompletionResult::TierRead,
                        Ok(_) | Err(_) => CompletionResult::Error { errno: libc::EIO, buf: None },
                    };
                    out.push(Completion { token, result });
                }
                IoOp::TierOpen { dir, name, mode, token } => {
                    let disk = self.disk.as_ref().expect("a tier file's open wants a disk");
                    let opening = Opening { dir, name, mode, makes: Makes::Nothing };
                    // Its turn behind the reads before it, and no byte.
                    if let Some(due) = self.schedule_read(disk, 0) {
                        let kind = PendingKind::Open(opening);
                        defer(&mut self.pending_syncs, PendingSync { due, at, token, kind });
                        continue;
                    }
                    out.push(Completion { token, result: open_tier(disk, opening) });
                }
                IoOp::TierCreate { dir, name, mode, token } => {
                    let disk = self.disk.as_ref().expect("a tier file's create wants a disk");
                    let opening = Opening { dir, name, mode, makes: Makes::TheFile };
                    // A plain write's service time: a change the device may
                    // still lose.
                    if let Some(due) = self.schedule_write(disk, 0) {
                        let kind = PendingKind::Open(opening);
                        defer(&mut self.pending_syncs, PendingSync { due, at, token, kind });
                        continue;
                    }
                    out.push(Completion { token, result: open_tier(disk, opening) });
                }
                IoOp::DirSync { fd, token } => {
                    let disk = self.disk.as_ref().expect("a directory's sync wants a disk");
                    self.observed.note(token, 0);
                    let sent = mark_of(&released, token).or(entered);
                    let sent = sent.expect("the disk's mark at this entry");
                    if let Some(due) = self.schedule_sync(disk) {
                        let kind = PendingKind::DirSync { dir: fd, sent };
                        defer(&mut self.pending_syncs, PendingSync { due, at, token, kind });
                        continue;
                    }
                    out.push(Completion { token, result: dir_sync(disk, net.plant, fd, sent) });
                }
                IoOp::Fdatasync { fd, token } => {
                    let disk = self
                        .disk
                        .as_ref()
                        .expect("durable sim scenarios construct SimDriver::with_disk (M2-S18)");
                    self.observed.note(token, 0);
                    // One the disk held was sent when it was submitted.
                    let sent = mark_of(&released, token).unwrap_or_else(|| disk.sync_mark());
                    // Stall device (M2.5-S14): standalone fsyncs (barrier
                    // dirs, everysec ticks) defer exactly like linked ones.
                    if let Some(due) = self.schedule_sync(disk) {
                        let kind = PendingKind::Fsync { fd, sent };
                        defer(&mut self.pending_syncs, PendingSync { due, at, token, kind });
                        continue;
                    }
                    let result = if net.plant == Plant::FsyncLies {
                        CompletionResult::Synced // the lying-fsync canary
                    } else {
                        match disk.driver_fdatasync_sent(fd, sent) {
                            Ok(()) => CompletionResult::Synced,
                            Err(_) => CompletionResult::Error { errno: libc::EIO, buf: None },
                        }
                    };
                    out.push(Completion { token, result });
                }
            }
        }
        self.ops = ops;

        // Accept everything queued (multishot semantics) — unless parked.
        if net.accept_armed && net.accept_parked.is_none() {
            let token = net.accept_token.expect("armed implies token");
            // The accept plants: the kernel refused a QUEUED accept. The
            // error rides the listener token, never a connection's, and the
            // arm parks with the backlog intact under the contract's class
            // for the errno: only the plane's re-arm, or for an exhaustion
            // park a `Close`, lets the queued clients in. A transient errno
            // parks nothing, as the contract surfaces none, so a plant of
            // one never fires.
            let planted = net
                .plant
                .accept_errno()
                .and_then(|errno| AcceptPark::of(errno).map(|park| (errno, park)));
            if let Some((errno, park)) = planted
                && !net.plant_fired
                && net.backlog.len() >= 2
            {
                // The failure lands mid-batch: one client is let in first
                // (the live `{0, 0}` the error must not tear down), the rest
                // stay queued.
                let fd = net.backlog.pop_front().expect("two queued");
                out.push(Completion { token, result: CompletionResult::Accepted { fd } });
                net.plant_fired = true;
                net.accept_parked = Some(park);
                out.push(Completion {
                    token,
                    result: CompletionResult::Error { errno, buf: None },
                });
            } else {
                while let Some(fd) = net.backlog.pop_front() {
                    out.push(Completion { token, result: CompletionResult::Accepted { fd } });
                }
            }
        }

        net.deliver_receives(pool, before, out);

        let produced = out.len() - before;
        let reads = out[before..].iter().filter(|c| c.token.class() == TokenClass::TierRead);
        self.observed.read_completions += reads.count() as u64;
        let receives = out[before..]
            .iter()
            .filter(|c| matches!(c.result, CompletionResult::Recv { len, .. } if len > 0));
        self.observed.turn_receives_max =
            self.observed.turn_receives_max.max(receives.count() as u64);
        self.stats =
            SubmitStats { syscalls: 1, sqes: submitted, cqes: produced as u64, harvests: 0 };
        Ok(produced)
    }

    fn register_pool(&mut self, _pool: &mut BufferPool) -> io::Result<()> {
        Ok(())
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            backend: "sim",
            multishot_accept: true,
            multishot_recv: true,
            provided_buffers: false,
            fixed_buffers: false,
            single_issuer: true,
            defer_taskrun: false,
            performance_tier: false, // gate tooling must reject sim numbers
        }
    }

    fn submit_stats(&self) -> SubmitStats {
        self.stats
    }
}

#[cfg(test)]
mod close_capability_tests {
    use super::{CellNet, History, Plant, SimDriver, Way, drain_violations, listener_fd};
    use crate::dispatch_path::{DispatchPath, forced};
    use crate::driver::Violations;
    use inf_alloc::{BufferPool, LeaseKind};
    use inf_runtime::{
        BackendDriver, Completion, CompletionResult, CompletionToken, IoOp, TokenClass, Wait,
    };
    use std::rc::Rc;

    /// The lengths of the receives a reap posted.
    fn received(out: &[Completion]) -> Vec<u32> {
        out.iter()
            .filter_map(|completion| match completion.result {
                CompletionResult::Recv { len, .. } => Some(len),
                _ => None,
            })
            .collect()
    }

    /// A pair run's history holds each byte a client wrote or read, with its connection and in
    /// order, and nothing of a read that found none.
    #[test]
    fn a_history_holds_each_byte_with_its_client_in_order() {
        let kept = |steps: &[(usize, &str)]| {
            let run = || {
                let net = CellNet::new(0, 1, Plant::None);
                let mut net = net.borrow_mut();
                let fds = [net.connect(), net.connect()];
                for fd in fds {
                    net.conns.get_mut(&fd).expect("a client").to_client.extend(b"reply");
                }
                let mut told = History::default();
                for &(client, act) in steps {
                    let fd = fds[client];
                    match act {
                        "write" => {
                            net.client_send(fd, b"ask");
                            told.note(Way::Wrote, fd, b"ask");
                        }
                        "read" => told.note(Way::Read, fd, &net.client_recv(fd)),
                        "some" => told.note(Way::Read, fd, &net.client_recv_some(fd, 2)),
                        _ => assert_eq!(net.client_recv(fd), b"", "{act}"),
                    }
                }
                (net.take_history().expect("a pair run keeps one"), told)
            };
            let ((kept, told), _) = forced(DispatchPath::Long, run);
            assert_eq!(kept, told, "{steps:?}");
            kept
        };
        let runs: [&[(usize, &str)]; 9] = [
            &[],
            &[(0, "write")],
            &[(1, "write")],
            &[(0, "read"), (0, "nothing")],
            &[(1, "read")],
            &[(0, "write"), (1, "write")],
            &[(1, "write"), (0, "write")],
            &[(0, "some"), (1, "some"), (0, "read")],
            &[(1, "some"), (0, "some"), (0, "read")],
        ];
        let histories = runs.map(kept);
        for (at, history) in histories.iter().enumerate() {
            let told_apart = histories[..at].iter().all(|other| other.hash != history.hash);
            assert!(told_apart, "{:?} reads as another run", runs[at]);
        }
        assert_eq!(histories.map(|history| history.bytes_read), [0, 0, 0, 5, 5, 0, 0, 7, 7]);
    }

    /// With `eof_with_data` on, a closed client's last chunk and its end of
    /// stream are posted in one reap, the chunk first, and the net's own
    /// invariant `net-data-after-eof` holds.
    #[test]
    fn a_shared_reap_posts_the_chunk_before_the_end_of_stream() {
        let net = CellNet::new(0, 1, Plant::None);
        let mut driver = SimDriver::new(Rc::clone(&net));
        let mut pool = BufferPool::new(4, 1024);
        let fd = net.borrow_mut().connect();
        let accept = CompletionToken::new(TokenClass::Accept, 0, 0);
        driver.push(IoOp::AcceptArm { listener: listener_fd(0), token: accept });
        let mut out = Vec::new();
        driver.submit_and_reap(&mut pool, Wait::Poll, &mut out).expect("reap");
        assert!(matches!(out[..], [Completion { result: CompletionResult::Accepted { .. }, .. }]));
        driver.push(IoOp::RecvArm { fd, token: CompletionToken::new(TokenClass::Recv, 1, 0) });
        let ping = b"*1\r\n$4\r\nPING\r\n";
        {
            let mut net = net.borrow_mut();
            net.set_eof_with_data(true);
            net.client_send(fd, ping);
            net.client_close(fd);
        }
        out.clear();
        driver.submit_and_reap(&mut pool, Wait::Poll, &mut out).expect("reap");
        let violations = net.borrow_mut().take_violations();
        assert!(violations.is_empty(), "{violations:?}");
        assert_eq!(received(&out), [ping.len() as u32, 0], "the chunk, then the end, in one reap");
        assert_eq!(net.borrow().eof_shared_reaps(), 1);
        assert!(net.borrow().eof_posted(fd));
    }

    /// A turn's width is its receives with bytes: accepts and hang-ups are none, and a narrower
    /// turn after the widest leaves it standing.
    #[test]
    fn the_widest_turn_counts_receives_alone() {
        let net = CellNet::new(0, 1, Plant::None);
        let mut driver = SimDriver::new(Rc::clone(&net));
        let mut pool = BufferPool::new(8, 1024);
        let fds = [0, 1, 2].map(|_| net.borrow_mut().connect());
        let accept = CompletionToken::new(TokenClass::Accept, 0, 0);
        driver.push(IoOp::AcceptArm { listener: listener_fd(0), token: accept });
        let mut turn = |driver: &mut SimDriver| {
            let mut out = Vec::new();
            driver.submit_and_reap(&mut pool, Wait::Poll, &mut out).expect("reap");
            (out.len(), driver.observed_io().turn_receives_max)
        };
        assert_eq!(turn(&mut driver), (3, 0), "three accepts");
        for (slot, fd) in (1..).zip(fds) {
            let token = CompletionToken::new(TokenClass::Recv, slot, 0);
            driver.push(IoOp::RecvArm { fd, token });
        }
        fds[..2].iter().for_each(|&fd| net.borrow_mut().client_send(fd, b"x"));
        assert_eq!(turn(&mut driver), (2, 2), "two of the three have bytes");
        net.borrow_mut().client_send(fds[2], b"x");
        assert_eq!(turn(&mut driver), (1, 2), "one receive is no wider turn");
        fds.iter().for_each(|&fd| net.borrow_mut().client_close(fd));
        assert_eq!(turn(&mut driver), (3, 2), "three ends of stream are none");
    }

    /// A client's read window keeps a `Send` past it in flight, its bytes unread, until the client
    /// reads room for it; a close cancels the one in flight before it completes, its buffer back.
    #[test]
    fn a_send_past_its_clients_window_waits_for_its_read_or_the_close() {
        let net = CellNet::new(0, 1, Plant::None);
        let mut driver = SimDriver::new(Rc::clone(&net));
        let mut pool = BufferPool::new(4, 1024);
        let fd = net.borrow_mut().connect();
        net.borrow_mut().set_read_window(fd, 1_024);
        let token = CompletionToken::new(TokenClass::Send, 1, 0);
        let reap = |driver: &mut SimDriver, pool: &mut BufferPool, sends: usize| {
            for _ in 0..sends {
                let buf = pool.try_lease(LeaseKind::Send).expect("a send buffer");
                driver.push(IoOp::Send { fd, buf, len: 600, token });
            }
            let mut out = Vec::new();
            driver.submit_and_reap(pool, Wait::Poll, &mut out).expect("reap");
            out.into_iter().map(|completion| completion.result).collect::<Vec<_>>()
        };
        let sent = |results: &[CompletionResult]| {
            results.iter().filter(|r| matches!(r, CompletionResult::Sent { .. })).count()
        };
        assert_eq!(sent(&reap(&mut driver, &mut pool, 1)), 1, "the window has room for the first");
        assert!(reap(&mut driver, &mut pool, 1).is_empty(), "the second is in flight");
        assert!(net.borrow().send_held(fd), "it waits on the client's read");
        assert_eq!(net.borrow_mut().client_recv_some(fd, 100).len(), 100);
        assert!(reap(&mut driver, &mut pool, 0).is_empty(), "100 bytes read make no room for 600");
        assert_eq!(net.borrow_mut().client_recv_some(fd, 1_024).len(), 500, "the first's bytes");
        assert_eq!(sent(&reap(&mut driver, &mut pool, 0)), 1, "read, the second completes");
        assert!(!net.borrow().send_held(fd));
        assert!(reap(&mut driver, &mut pool, 1).is_empty(), "the third is in flight");
        driver.push(IoOp::Close { fd, token });
        let closed = reap(&mut driver, &mut pool, 0);
        assert!(
            matches!(
                closed[..],
                [
                    CompletionResult::Error { errno: libc::ECANCELED, buf: Some(_) },
                    CompletionResult::Closed
                ]
            ),
            "the close cancels it, then completes: {closed:?}"
        );
        assert!(!net.borrow().send_held(fd));
    }

    /// A net that holds its receives posts several buffers of one connection in a reap after reaps
    /// that post none, buffers behind a disarm, the connections in either order and receives on
    /// either side of a send; each connection's bytes stay in their order, its end behind them.
    #[test]
    fn held_receives_come_in_bursts_and_keep_each_streams_order() {
        const BYTES: usize = 40_000;
        let net = CellNet::new(0, 7, Plant::None);
        let mut driver = SimDriver::new(Rc::clone(&net));
        let mut pool = BufferPool::new(64, 512);
        let stream: Vec<u8> = (0..BYTES).map(|n| (n % 251) as u8).collect();
        let token = |slot| CompletionToken::new(TokenClass::Recv, slot, 0);
        let fds = [0, 1].map(|_| net.borrow_mut().connect());
        for (fd, slot) in fds.into_iter().zip([1, 2]) {
            net.borrow_mut().client_send(fd, &stream);
            net.borrow_mut().client_close(fd);
            driver.push(IoOp::RecvArm { fd, token: token(slot) });
        }
        net.borrow_mut().hold_receives(4, 8);
        let mut read = [Vec::new(), Vec::new()];
        let (mut ends, mut quiet, mut orders, mut sides) = ([0; 2], 0, [0; 2], [0; 2]);
        for reap in 0..400 {
            // The first connection's receive is disarmed and armed again as it runs.
            match reap % 8 {
                4 if ends[0] == 0 => driver.push(IoOp::RecvDisarm { fd: fds[0] }),
                6 if ends[0] == 0 => driver.push(IoOp::RecvArm { fd: fds[0], token: token(1) }),
                _ => {}
            }
            let sent = pool.try_lease(LeaseKind::Send).expect("a send buffer");
            pool.submit_send(sent);
            let send = CompletionToken::new(TokenClass::Send, 1, 0);
            driver.push(IoOp::Send { fd: fds[0], buf: sent, len: 1, token: send });
            let mut out = Vec::new();
            driver.submit_and_reap(&mut pool, Wait::Poll, &mut out).expect("reap");
            let first = out.iter().position(|c| matches!(c.result, CompletionResult::Recv { .. }));
            quiet += u32::from(first.is_none() && ends != [1, 1]);
            if let Some(at) = first {
                sides[usize::from(at == 0)] += 1;
                orders[usize::from(out[at].token.slot() == 1)] += 1;
            }
            for completion in out {
                match completion.result {
                    CompletionResult::Recv { buf, len } => {
                        let of = usize::from(completion.token.slot() == 2);
                        assert_eq!(ends[of], 0, "nothing follows a stream's end");
                        read[of].extend_from_slice(&pool.bytes(buf)[..len as usize]);
                        ends[of] += u32::from(len == 0);
                        pool.release(buf);
                    }
                    CompletionResult::Sent { buf } => {
                        pool.complete_send(buf);
                        pool.release(buf);
                    }
                    other => panic!("no other completion is due: {other:?}"),
                }
            }
        }
        assert_eq!(ends, [1, 1], "each stream's end");
        assert!(read.iter().all(|bytes| *bytes == stream), "stream-order: bytes out of order");
        let net = net.borrow();
        assert!(net.receive_bursts() > 0 && net.late_delivered() > 0 && quiet > 0, "engagement");
        assert!(orders.iter().chain(&sides).all(|&count| count > 0), "{orders:?} {sides:?}");
    }

    /// A net that breaks two of its clauses prints both. Six sends after a
    /// `Close` break `bytes-after-close`, then an arm after the EOF breaks
    /// `recv-armed-after-eof`, all drained into one run's list: the second
    /// clause is the seventh entry, past the first five, so it prints only
    /// as the first of its own check and clause. Red when the drain records
    /// the net's clauses under one check: its token is never printed.
    #[test]
    fn a_second_net_clause_past_the_first_five_still_prints() {
        let net = CellNet::new(0, 1, Plant::None);
        let mut driver = SimDriver::new(Rc::clone(&net));
        let mut pool = BufferPool::new(4, 1024);
        let closed = net.borrow_mut().connect();
        let ended = net.borrow_mut().connect();
        net.borrow_mut().client_close(ended);
        driver
            .push(IoOp::RecvArm { fd: ended, token: CompletionToken::new(TokenClass::Recv, 1, 0) });
        let mut out = Vec::new();
        driver.submit_and_reap(&mut pool, Wait::Poll, &mut out).expect("reap");
        assert!(net.borrow().eof_posted(ended), "the end of stream is posted");
        driver
            .push(IoOp::Close { fd: closed, token: CompletionToken::new(TokenClass::Close, 2, 0) });
        let buf = pool.try_lease(LeaseKind::Send).expect("a free buffer");
        for seq in 0..6 {
            let token = CompletionToken::new(TokenClass::Send, 2, seq);
            driver.push(IoOp::Send { fd: closed, buf, len: 1, token });
        }
        driver.submit_and_reap(&mut pool, Wait::Poll, &mut out).expect("reap");
        driver
            .push(IoOp::RecvArm { fd: ended, token: CompletionToken::new(TokenClass::Recv, 1, 1) });
        driver.submit_and_reap(&mut pool, Wait::Poll, &mut out).expect("reap");
        let mut violations = Violations::new();
        drain_violations(core::slice::from_ref(&net), &mut violations);
        assert_eq!(violations.len(), 7, "{violations:?}");
        let lines = violations.printed_lines();
        let printed = |token: &str| lines.iter().filter(|line| line.contains(token)).count();
        assert_eq!(printed("bytes-after-close"), 5, "{lines:#?}");
        assert_eq!(printed("recv-armed-after-eof: fd"), 1, "{lines:#?}");
    }
}

#[cfg(test)]
mod tests {
    use super::{DeviceTimes, ns_dir_of};
    use inf_foundation::time::Nanos;
    use std::path::Path;

    /// Two flushes sent together: the second waited for the first, and took
    /// from its end. One sent into an idle line took from its sending.
    #[test]
    fn a_flush_is_timed_from_the_end_of_the_one_ahead() {
        let first = DeviceTimes::default().with_flush(Nanos(100), Nanos(400));
        assert_eq!(first.flush_ns_max, 300);
        let second = first.with_flush(Nanos(100), Nanos(600));
        assert_eq!(second.flush_ns_max, 300, "200 of its own, not 500");
        let third = second.with_flush(Nanos(1_000), Nanos(1_350));
        assert_eq!((third.flush_ns_max, third.write_ns_max), (350, 0));
    }

    /// A tier file is keyed by the `ns-<id>` directory right under its
    /// shard; a log segment, a namespace-like name outside a shard and a
    /// malformed id key nothing.
    #[test]
    fn a_tier_file_is_keyed_by_its_namespace_directory() {
        assert_eq!(ns_dir_of(Path::new("node/shard-1/ns-16/cold/tier-000000.itier")), Some(16));
        assert_eq!(ns_dir_of(Path::new("/data/shard-0/ns-7/cold/tier-000003.itier")), Some(7));
        assert_eq!(ns_dir_of(Path::new("node/shard-0/seg-000000.ilog")), None);
        assert_eq!(ns_dir_of(Path::new("ns-3/shard-0/seg-000000.ilog")), None);
        assert_eq!(ns_dir_of(Path::new("node/shard-0/ns-x/cold/tier-000000.itier")), None);
        assert_eq!(ns_dir_of(Path::new("node/shard-0")), None);
    }
}
