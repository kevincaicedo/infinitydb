//! The driver against a kernel of the test's own. It reads the driver's entries as the real one
//! does, by opcode, descriptor, address and length, and answers them in any order the contract
//! allows: a cancel before or after its operation's end, one that misses, a send cut short, a
//! multishot that ends by itself, part of a submission left for the next turn, and a closed
//! descriptor's number given at once to the next connection, or to a file that an open or a create
//! made. After each turn the driver knows exactly the requests the kernel holds, no request runs
//! on another connection's socket, and no cancel names a file's operation.

use std::collections::{BTreeMap, BTreeSet};

use inf_alloc::{BufferPool, LeaseKind};
use inf_foundation::{DirFd, TierIoMode};
use io_uring::{opcode, squeue};

use super::{OpState, RingMode, SendOp, SetupFlags, SubmitPolicy, UringConfig, UringDriver};
use crate::driver::{BackendDriver, Completion, CompletionResult, IoOp, RawFd, StableName};
use crate::limits::SEND_LISTS;
use crate::ring::RingEntries;
use crate::token::{CompletionToken, TokenClass};

const BUFFER: u32 = 1;
const MORE: u32 = 2;
/// The lowest descriptor number this kernel gives: none that the process has.
const LOWEST: RawFd = 1 << 24;

/// The entry's fields as the kernel's ABI places them.
struct Request {
    id: u64,
    opcode: u8,
    fd: RawFd,
    address: u64,
    length_bytes: u32,
    /// What the opcode reads as its own flags.
    flags: u32,
    /// The connection whose socket the request holds, or the directory it is in, from its
    /// submission on.
    socket: u32,
    /// A cancel reached it: it ends before it does anything else.
    marked: bool,
}

fn request(entry: &squeue::Entry) -> Request {
    // SAFETY: an entry is the kernel's 64-byte submission entry, plain integers.
    let bytes: [u8; 64] = unsafe { std::ptr::read(std::ptr::from_ref(entry).cast()) };
    let word = |at: usize| u32::from_ne_bytes(bytes[at..at + 4].try_into().expect("four bytes"));
    let long = |at: usize| u64::from_ne_bytes(bytes[at..at + 8].try_into().expect("eight bytes"));
    Request {
        id: long(32),
        opcode: bytes[0],
        fd: word(4).cast_signed(),
        address: long(16),
        length_bytes: word(24),
        flags: word(28),
        socket: 0,
        marked: false,
    }
}

/// Whether the request is of a directory: an open, a create or its sync.
fn is_file_operation(code: u8) -> bool {
    [opcode::OpenAt::CODE, opcode::Fsync::CODE].contains(&code)
}

struct Chance(u64);

impl Chance {
    fn below(&mut self, count: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 32) % count
    }

    fn one_in(&mut self, count: u64) -> bool {
        self.below(count) == 0
    }
}

#[derive(Default)]
struct Kernel {
    /// Each open descriptor's socket.
    sockets: BTreeMap<RawFd, u32>,
    held: Vec<Request>,
    posted: Vec<(u64, i32, u32)>,
    group: Vec<u16>,
    sockets_made: u32,
    /// Cancels that found their request and did not reach it.
    missed: u32,
    /// Requests on a number whose last socket still has one in flight.
    beside_the_last: u32,
    /// Files opened on such a number.
    files_beside_the_last: u32,
    /// Receives, and accepts, that ended cancelled, and nobody had asked.
    unasked: [u32; 2],
}

impl Kernel {
    fn open(&mut self) -> RawFd {
        // Each second one shares its predecessor's list of sends.
        let mut numbers = (0..).map(|n| LOWEST + n / 2 + n % 2 * SEND_LISTS as RawFd);
        let fd = numbers.find(|fd| !self.sockets.contains_key(fd)).expect("a number");
        self.sockets_made += 1;
        self.sockets.insert(fd, self.sockets_made);
        fd
    }

    /// Takes the entries the driver queued, in their order, as many as there is room for.
    fn submit(&mut self, driver: &mut UringDriver, client: &Client, room: usize, by: &mut Chance) {
        for _ in 0..room {
            let Some(chain) = driver.backlog.pop_front() else { return };
            assert!(chain.linked.is_none(), "no log write here");
            let mut request = request(&chain.first);
            let id = request.id;
            match request.opcode {
                opcode::AsyncCancel::CODE => {
                    let same = |(ask, ..): &&(u64, i32, u32)| match driver.ops.get(*ask) {
                        Some(OpState::Cancel { op }) => *op == request.address,
                        _ => false,
                    };
                    let unanswered = self.posted.iter().filter(same).count();
                    assert!(unanswered < 2, "asked by more than its disarm and its close");
                    self.cancel(&request, client, by);
                }
                opcode::Close::CODE => {
                    let socket = self.sockets.remove(&request.fd);
                    assert!(socket.is_some(), "{} is closed twice", request.fd);
                    self.posted.push((id, 0, 0));
                }
                opcode::ProvideBuffers::CODE => {
                    let Some(OpState::Provide { buf }) = driver.ops.get(id) else { panic!("{id}") };
                    self.group.push(u16::try_from(buf.as_u32()).expect("a small pool"));
                    self.posted.push((id, 0, 0));
                }
                _ => {
                    let socket = self.sockets.get(&request.fd);
                    request.socket = *socket.expect("a request on a number that is nobody's");
                    let token = match driver.ops.get(id) {
                        Some(OpState::Send(SendOp { token, .. }, _)) => {
                            client.sends[&token.generation()]
                        }
                        Some(
                            OpState::Accept { token, .. }
                            | OpState::RecvMulti { token, .. }
                            | OpState::RecvOneshot { token, .. }
                            | OpState::PollDry { token, .. },
                        ) => token.generation(),
                        Some(
                            OpState::TierOpen { token }
                            | OpState::TierCreate { token }
                            | OpState::LogFsync { token, .. },
                        ) => client.file_ops[&token.generation()],
                        _ => panic!("the driver has no such request: {id}"),
                    };
                    assert_eq!(token, request.socket, "a request on another connection's socket");
                    let last = |h: &Request| h.fd == request.fd && h.socket != request.socket;
                    self.beside_the_last += u32::from(self.held.iter().any(last));
                    self.held.push(request);
                }
            }
        }
    }

    fn cancel(&mut self, cancel: &Request, client: &Client, by: &mut Chance) {
        let target = cancel.address;
        let missed = if by.one_in(2) { -libc::ENOENT } else { -libc::EALREADY };
        let Some(at) = self.held.iter().position(|held| held.id == target) else {
            self.posted.push((cancel.id, -libc::ENOENT, 0));
            return;
        };
        let held = &self.held[at];
        assert!(!is_file_operation(held.opcode), "a cancel names a file's operation");
        let sends = held.opcode == opcode::Send::CODE;
        assert!(
            client.closing.contains(&held.socket)
                || !sends && client.disarmed.contains(&held.socket),
            "an operation of the live connection {} is cancelled",
            held.socket
        );
        match by.below(8) {
            // Reached: it ends later, or before its cancel is answered, or right behind.
            0..=2 => {
                self.held[at].marked = true;
                self.posted.push((cancel.id, 0, 0));
            }
            3 => {
                self.held.remove(at);
                self.posted.push((target, -libc::ECANCELED, 0));
                self.posted.push((cancel.id, 0, 0));
            }
            // It had ended by itself, or ends as the cancel misses it.
            4 => {
                self.end(at, by);
                self.posted.push((cancel.id, -libc::ENOENT, 0));
            }
            5 => {
                self.missed += 1;
                self.posted.push((cancel.id, missed, 0));
                self.end(at, by);
            }
            _ => {
                self.missed += 1;
                self.posted.push((cancel.id, missed, 0));
            }
        }
    }

    /// One completion of the request at `at`, which goes on where it is a multishot's.
    fn end(&mut self, at: usize, by: &mut Chance) {
        let Request { id, opcode: code, length_bytes, marked, .. } = self.held[at];
        let multishot = length_bytes == 0 && !is_file_operation(code);
        let kind = [opcode::Recv::CODE, opcode::Accept::CODE].iter().position(|of| *of == code);
        let kind = kind.filter(|_| !marked && by.one_in(10));
        if let Some(kind) = kind {
            self.unasked[kind] += 1;
        }
        let (result, mut flags) = match code {
            _ if marked || kind.is_some() => (-libc::ECANCELED, 0),
            opcode::Send::CODE => match by.below(6) {
                0..=2 => (length_bytes.cast_signed(), 0),
                3 | 4 => (by.below(u64::from(length_bytes)).max(1) as i32, 0),
                _ => (-libc::EPIPE, 0),
            },
            opcode::Recv::CODE => match (by.below(10), multishot) {
                (0, _) => (0, 0),
                (1, _) => (-libc::ECONNRESET, 0),
                (_, false) => (1 + by.below(u64::from(length_bytes)) as i32, 0),
                (_, true) if self.group.is_empty() => (-libc::ENOBUFS, 0),
                (_, true) => {
                    let bid = self.group.remove(0);
                    (1 + by.below(64) as i32, BUFFER | u32::from(bid) << 16)
                }
            },
            opcode::PollAdd::CODE => (i32::from(libc::POLLIN), 0),
            opcode::Accept::CODE => match by.below(8) {
                0 => (-libc::ECONNABORTED, 0),
                1 => (-libc::EMFILE, 0),
                _ => (self.open(), if by.one_in(4) { 0 } else { MORE }),
            },
            opcode::Fsync::CODE => (if by.one_in(8) { -libc::EIO } else { 0 }, 0),
            opcode::OpenAt::CODE if by.one_in(8) => (-libc::ENOENT, 0),
            opcode::OpenAt::CODE => {
                let fd = self.open();
                let last = self.held.iter().any(|held| held.fd == fd);
                self.files_beside_the_last += u32::from(last);
                (fd, 0)
            }
            _ => unreachable!("a held request's opcode: {code}"),
        };
        if flags & BUFFER != 0 && !by.one_in(4) {
            flags |= MORE;
        }
        self.posted.push((id, result, flags));
        if flags & MORE == 0 {
            self.held.remove(at);
        }
    }
}

/// What the test's consumer knows, by socket.
#[derive(Default)]
struct Client {
    open: BTreeMap<u32, RawFd>,
    listeners: BTreeSet<u32>,
    disarmed: BTreeSet<u32>,
    stopped: BTreeSet<u32>,
    closing: BTreeSet<u32>,
    closed: BTreeSet<u32>,
    /// Those told of their stream's end, or its error, since they last armed.
    ended: BTreeSet<u32>,
    /// Those whose receive waited for a buffer until the last turn's resume.
    resumed: BTreeSet<u32>,
    /// Closes of a receive that waited, and of one just resumed.
    waiting_closed: u32,
    resumed_closed: u32,
    /// Each send not come back: whose it is.
    sends: BTreeMap<u32, u32>,
    sends_made: u32,
    /// Those that are no connection: a directory, and the files opened in one.
    directories: BTreeSet<u32>,
    files: BTreeSet<u32>,
    /// Each operation on a directory not come back: whose it is.
    file_ops: BTreeMap<u32, u32>,
    file_ops_made: u32,
}

fn token(class: TokenClass, name: u32) -> CompletionToken {
    CompletionToken::new(class, 1, name)
}

impl Client {
    fn ask(&mut self, driver: &mut UringDriver, pool: &mut BufferPool, by: &mut Chance) {
        let Some((&socket, &fd)) = self.open.iter().nth(by.below(8) as usize) else { return };
        if self.listeners.contains(&socket) {
            match by.below(12) {
                0 => self.close(driver, socket),
                _ => driver.push(IoOp::AcceptArm {
                    listener: fd,
                    token: token(TokenClass::Accept, socket),
                }),
            }
            return;
        }
        if self.files.contains(&socket) {
            return self.close(driver, socket);
        }
        if self.directories.contains(&socket) {
            return self.ask_directory(driver, socket, fd, by);
        }
        match by.below(10) {
            0..=4 => {
                let Some(buf) = pool.try_lease(LeaseKind::Send) else { return };
                self.sends_made += 1;
                self.sends.insert(self.sends_made, socket);
                let len = 1 + by.below(64) as u32;
                let token = token(TokenClass::Send, self.sends_made);
                driver.push(IoOp::Send { fd, buf, len, token });
            }
            // As a connection stops its reader: once, until it reads again.
            5 if self.stopped.insert(socket) => {
                self.disarmed.insert(socket);
                driver.push(IoOp::RecvDisarm { fd });
            }
            5..=7 => {
                self.stopped.remove(&socket);
                self.ended.remove(&socket);
                driver.push(IoOp::RecvArm { fd, token: token(TokenClass::Recv, socket) });
            }
            _ => self.close(driver, socket),
        }
    }

    /// An open, a create or a sync, or the close once none of them is out: a file's consumer, and
    /// a directory's, waits for its own.
    fn ask_directory(
        &mut self,
        driver: &mut UringDriver,
        socket: u32,
        dir: RawFd,
        by: &mut Chance,
    ) {
        if by.one_in(8) {
            return self.close_directory(driver, socket);
        }
        self.file_ops_made += 1;
        self.file_ops.insert(self.file_ops_made, socket);
        let token = |class| token(class, self.file_ops_made);
        // SAFETY: a literal's bytes live as long as the program.
        let (name, mode) = (unsafe { StableName::new(c"00000001.tier") }, TierIoMode::Buffered);
        let dir = DirFd::new(dir);
        driver.push(match by.below(3) {
            0 => IoOp::TierOpen { dir, name, mode, token: token(TokenClass::TierOpen) },
            1 => IoOp::TierCreate { dir, name, mode, token: token(TokenClass::TierCreate) },
            _ => IoOp::DirSync { fd: dir, token: token(TokenClass::DirSync) },
        });
    }

    fn close_directory(&mut self, driver: &mut UringDriver, socket: u32) {
        if !self.file_ops.values().any(|of| *of == socket) {
            self.close(driver, socket);
        }
    }

    fn close(&mut self, driver: &mut UringDriver, socket: u32) {
        let fd = self.open.remove(&socket).expect("open");
        self.closing.insert(socket);
        self.waiting_closed += u32::from(driver.recvs.waits(fd));
        self.resumed_closed += u32::from(self.resumed.contains(&socket));
        driver.push(IoOp::Close { fd, token: token(TokenClass::Close, socket) });
    }

    /// The turn's resume, and what every open connection has after it: a receive in flight or one
    /// that waits for a buffer, unless it asked for none or was told of its last one's end.
    fn resume(&mut self, driver: &mut UringDriver, pool: &mut BufferPool) {
        let mut waited = self.open.clone();
        waited.retain(|_, fd| driver.recvs.waits(*fd));
        driver.replenish_and_resume(pool);
        waited.retain(|_, fd| !driver.recvs.waits(*fd));
        self.resumed = waited.into_keys().collect();
        for (socket, &fd) in &self.open {
            if self.listeners.contains(socket) {
                let arm = driver.accepts.get(&fd).expect("a listener's arm");
                let accepts = arm.op_id.is_some() || arm.parked.is_some();
                assert!(accepts, "{socket} accepts no more, and is not told");
            }
            let quiet =
                [&self.listeners, &self.stopped, &self.ended, &self.directories, &self.files];
            if quiet.iter().any(|sockets| sockets.contains(socket)) {
                continue;
            }
            let receives = driver.recvs.get(fd).is_some_and(|arm| arm.op_id.is_some());
            assert!(receives || driver.recvs.waits(fd), "{socket} reads no more, and is not told");
        }
    }

    fn hear(&mut self, said: Completion, kernel: &Kernel, pool: &mut BufferPool) -> Option<IoOp> {
        let name = said.token.generation();
        match (said.token.class(), said.result) {
            (TokenClass::Accept, CompletionResult::Accepted { fd }) => {
                let socket = kernel.sockets[&fd];
                assert!(self.open.insert(socket, fd).is_none(), "accepted twice");
                return Some(IoOp::RecvArm { fd, token: token(TokenClass::Recv, socket) });
            }
            (
                TokenClass::Send,
                CompletionResult::Sent { buf } | CompletionResult::Error { buf: Some(buf), .. },
            ) => {
                let socket = self.sends.remove(&name).expect("a send comes back once");
                assert!(!self.closed.contains(&socket), "a send comes back after its Closed");
                pool.release(buf);
            }
            (TokenClass::Recv, CompletionResult::Recv { buf, len }) => {
                pool.release(buf);
                if len == 0 {
                    self.ended.insert(name);
                }
            }
            (TokenClass::Close, CompletionResult::Closed) => {
                assert!(self.closing.contains(&name), "nobody closed {name}");
                assert!(self.closed.insert(name), "one Closed for {name}");
                assert!(!self.sends.values().any(|of| *of == name), "a send of {name} is out");
            }
            (
                TokenClass::TierOpen | TokenClass::TierCreate,
                CompletionResult::TierOpened { fd },
            ) => {
                self.file_ops.remove(&name).expect("an open comes back once");
                let socket = kernel.sockets[&fd];
                assert!(self.open.insert(socket, fd).is_none(), "opened twice");
                self.files.insert(socket);
            }
            (TokenClass::DirSync, CompletionResult::Synced)
            | (
                TokenClass::TierOpen | TokenClass::TierCreate | TokenClass::DirSync,
                CompletionResult::Error { buf: None, .. },
            ) => {
                self.file_ops.remove(&name).expect("a file's operation comes back once");
            }
            (TokenClass::Recv, CompletionResult::RecvDropped) => {}
            (TokenClass::Accept, CompletionResult::Error { buf: None, .. }) => {}
            (TokenClass::Recv, CompletionResult::Error { buf: None, .. }) => {
                self.ended.insert(name);
            }
            (class, result) => panic!("{class:?} said {result:?}"),
        }
        None
    }
}

/// Hands the driver `count` of the kernel's completions, each for an operation it knows.
fn reap(
    driver: &mut UringDriver,
    kernel: &mut Kernel,
    client: &mut Client,
    pool: &mut BufferPool,
    count: usize,
) {
    let mut out = Vec::new();
    let count = count.min(kernel.posted.len());
    for (id, result, flags) in kernel.posted.drain(..count) {
        assert!(driver.ops.contains(id), "the driver forgot {id}, and the kernel ends it");
        driver.dispatch_cqe(id, result, flags, pool, &mut out);
    }
    for said in out {
        if let Some(op) = client.hear(said, kernel, pool) {
            driver.pending_ops.push(op);
        }
    }
}

/// The driver's operations are the requests the kernel holds, has ended or has yet to take.
fn judge(driver: &UringDriver, kernel: &Kernel) {
    let ended = kernel.posted.iter().filter(|(_, _, flags)| flags & MORE == 0).count();
    assert_eq!(driver.ops.len(), kernel.held.len() + ended + driver.backlog.len(), "one to one");
    for held in &kernel.held {
        assert!(driver.ops.contains(held.id), "the kernel holds {}, forgotten", held.id);
    }
    #[cfg(debug_assertions)]
    driver.judge_operations();
}

fn ring(mode: RingMode) -> UringDriver {
    let config =
        UringConfig { mode, setup: SetupFlags::DeferTaskrun, submit: SubmitPolicy::Batched };
    UringDriver::new(RingEntries::of::<64>(), config).expect("a ring")
}

/// One history: 300 turns, then every descriptor closes, and all of it ends. The closes, the
/// cancels that missed, the requests beside a closed connection's, the closes of a receive that
/// waited and of one just resumed, the receives and accepts cancelled unasked, and the files opened
/// beside a closed connection's requests.
fn run(mode: RingMode, seed: u64) -> [u32; 8] {
    const TURNS: u32 = 300;
    let by = &mut Chance(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let mut driver = ring(mode);
    // Every second history's receives often find no buffer, and wait.
    let mut pool = BufferPool::new(if seed.is_multiple_of(2) { 12 } else { 4 }, 64);
    let (mut kernel, mut client) = (Kernel::default(), Client::default());
    let mut out = Vec::new();
    for turn in 0.. {
        let ending = turn >= TURNS;
        assert!(turn < 10 * TURNS, "{mode:?}, seed {seed}: never at rest: {driver:?}");
        if !ending {
            if client.listeners.is_subset(&client.closing) {
                let fd = kernel.open();
                let socket = kernel.sockets[&fd];
                client.listeners.insert(socket);
                client.open.insert(socket, fd);
                let token = token(TokenClass::Accept, socket);
                driver.pending_ops.push(IoOp::AcceptArm { listener: fd, token });
            }
            if client.directories.is_subset(&client.closing) {
                let fd = kernel.open();
                let socket = kernel.sockets[&fd];
                client.directories.insert(socket);
                client.open.insert(socket, fd);
            }
            (0..by.below(6)).for_each(|_| client.ask(&mut driver, &mut pool, by));
        } else {
            for socket in client.open.keys().copied().collect::<Vec<_>>() {
                if client.directories.contains(&socket) {
                    client.close_directory(&mut driver, socket);
                } else {
                    client.close(&mut driver, socket);
                }
            }
        }
        driver.apply_ops(&mut pool, &mut out);
        assert!(out.is_empty(), "nothing ends before the kernel says so");
        client.resume(&mut driver, &mut pool);
        let room = if by.one_in(4) { by.below(6) as usize } else { usize::MAX };
        kernel.submit(&mut driver, &client, room, by);
        judge(&driver, &kernel);
        for _ in 0..by.below(6) {
            if !kernel.held.is_empty() {
                let at = by.below(kernel.held.len() as u64) as usize;
                // At the end no peer acts: a request ends by its cancel, or never, and a file's by
                // the disk.
                let held = &kernel.held[at];
                if !ending || held.marked || is_file_operation(held.opcode) {
                    kernel.end(at, by);
                }
            }
        }
        let count = if by.one_in(3) { by.below(4) as usize } else { usize::MAX };
        reap(&mut driver, &mut kernel, &mut client, &mut pool, count);
        judge(&driver, &kernel);
        // What stays is the kernel's: buffers it may fill, and nothing of any connection.
        if ending
            && client.open.is_empty()
            && kernel.held.is_empty()
            && kernel.posted.is_empty()
            && driver.pending_ops.is_empty()
            && driver.backlog.is_empty()
        {
            break;
        }
    }
    assert_eq!(client.closed, client.closing, "{mode:?}, seed {seed}: each close said Closed");
    assert!(client.sends.is_empty() && kernel.sockets.is_empty(), "{mode:?}, seed {seed}");
    assert!(client.file_ops.is_empty(), "{mode:?}, seed {seed}");
    assert_eq!(driver.ops.len(), 0, "{mode:?}, seed {seed}: an operation is left");
    assert!(driver.closing.is_empty() && driver.accepts.is_empty());
    assert_eq!(driver.recvs.len(), 0, "{mode:?}, seed {seed}: an arm is left");
    assert_eq!(pool.reconcile(), Ok(()), "{mode:?}, seed {seed}: every buffer returned");
    let Client { waiting_closed, resumed_closed, .. } = client;
    let Kernel { missed, beside_the_last, unasked: [receives, accepts], .. } = kernel;
    let (closed, files) = (client.closed.len() as u32, kernel.files_beside_the_last);
    [closed, missed, beside_the_last, waiting_closed, resumed_closed, receives, accepts, files]
}

#[test]
fn the_driver_knows_what_the_kernel_holds_in_every_order_of_answers() {
    for mode in [RingMode::Probed, RingMode::Degraded] {
        let ran = (1..=400).map(|seed| run(mode, seed));
        let [closed, missed, beside, waiting, resumed, receives, accepts, files] =
            ran.fold([0; 8], |sum, ran| [0, 1, 2, 3, 4, 5, 6, 7].map(|i| sum[i] + ran[i]));
        assert!(closed > 1_000, "VACUOUS closes: {mode:?} {closed}");
        assert!(missed > 1_000, "VACUOUS missed-cancels: {mode:?} {missed}");
        assert!(beside > 1_000, "VACUOUS numbers-taken-again: {mode:?} {beside}");
        assert!(waiting > 500, "VACUOUS waiting-closes: {mode:?} {waiting}");
        assert!(resumed > 500, "VACUOUS resumed-closes: {mode:?} {resumed}");
        assert!(receives > 1_000, "VACUOUS unasked-cancels: {mode:?} {receives}");
        assert!(accepts > 500, "VACUOUS unasked-accept-cancels: {mode:?} {accepts}");
        assert!(files > 500, "VACUOUS files-beside: {mode:?} {files}");
    }
}

/// A directory's sync asks for all of it and a file's for its data alone. The entry is the oracle:
/// the kernels in use keep a directory's names by either, so no file system shows the difference.
#[test]
fn a_directorys_sync_is_a_full_one() {
    const DATA_ALONE: u32 = 1;
    let mut driver = ring(RingMode::Probed);
    driver.push(IoOp::Fdatasync { fd: 7, token: token(TokenClass::Fsync, 1) });
    driver.push(IoOp::DirSync { fd: DirFd::new(8), token: token(TokenClass::DirSync, 2) });
    driver.apply_ops(&mut BufferPool::new(1, 64), &mut Vec::new());
    let asked = driver.backlog.iter().map(|chain| request(&chain.first));
    let asked: Vec<_> = asked.map(|sync| (sync.opcode, sync.fd, sync.flags)).collect();
    let want = [(opcode::Fsync::CODE, 7, DATA_ALONE), (opcode::Fsync::CODE, 8, 0)];
    assert_eq!(asked, want, "a directory's sync asks for its names");
}
