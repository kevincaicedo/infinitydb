//! The driver against a kernel of the test's own. It reads the driver's entries as the real one
//! does, by opcode, descriptor, address and length, and answers them in any order the contract
//! allows: a cancel before or after its operation's end, one that misses, a send cut short, a
//! multishot that ends by itself, part of a submission left for the next turn, and a closed
//! descriptor's number given to the next connection at once. After each turn the driver knows
//! exactly the requests the kernel holds, and no request runs on another connection's socket.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use inf_alloc::{BufferPool, LeaseKind};
use io_uring::{opcode, squeue};

use super::{OpState, RingMode, SendOp, SetupFlags, SubmitPolicy, UringConfig, UringDriver};
use crate::driver::{BackendDriver, Completion, CompletionResult, IoOp, RawFd};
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
    /// The connection whose socket the request holds, from its submission on.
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
        socket: 0,
        marked: false,
    }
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
    posted: VecDeque<(u64, i32, u32)>,
    group: VecDeque<u16>,
    sockets_made: u32,
    /// Cancels that found their request and did not reach it.
    missed: u32,
    /// Requests on a number whose last socket still has one in flight.
    beside_the_last: u32,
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
            assert!(chain.linked.is_none(), "no file here");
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
                    self.posted.push_back((id, 0, 0));
                }
                opcode::ProvideBuffers::CODE => {
                    let Some(OpState::Provide { buf }) = driver.ops.get(id) else { panic!("{id}") };
                    self.group.push_back(u16::try_from(buf.as_u32()).expect("a small pool"));
                    self.posted.push_back((id, 0, 0));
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
            self.posted.push_back((cancel.id, -libc::ENOENT, 0));
            return;
        };
        let held = &self.held[at];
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
                self.posted.push_back((cancel.id, 0, 0));
            }
            3 => {
                self.held.remove(at);
                self.posted.push_back((target, -libc::ECANCELED, 0));
                self.posted.push_back((cancel.id, 0, 0));
            }
            // It had ended by itself, or ends as the cancel misses it.
            4 => {
                self.end(at, by);
                self.posted.push_back((cancel.id, -libc::ENOENT, 0));
            }
            5 => {
                self.missed += 1;
                self.posted.push_back((cancel.id, missed, 0));
                self.end(at, by);
            }
            _ => {
                self.missed += 1;
                self.posted.push_back((cancel.id, missed, 0));
            }
        }
    }

    /// One completion of the request at `at`, which goes on where it is a multishot's.
    fn end(&mut self, at: usize, by: &mut Chance) {
        let Request { id, opcode: code, length_bytes, marked, .. } = self.held[at];
        let multishot = length_bytes == 0;
        let (result, mut flags) = match code {
            _ if marked => (-libc::ECANCELED, 0),
            opcode::Send::CODE => match by.below(6) {
                0..=2 => (length_bytes.cast_signed(), 0),
                3 | 4 => (by.below(u64::from(length_bytes)).max(1) as i32, 0),
                _ => (-libc::EPIPE, 0),
            },
            opcode::Recv::CODE => match (by.below(10), multishot) {
                (0, _) => (0, 0),
                (1, _) => (-libc::ECONNRESET, 0),
                (_, false) => (1 + by.below(u64::from(length_bytes)) as i32, 0),
                (_, true) => match self.group.pop_front() {
                    Some(bid) => (1 + by.below(64) as i32, BUFFER | u32::from(bid) << 16),
                    None => (-libc::ENOBUFS, 0),
                },
            },
            opcode::PollAdd::CODE => (i32::from(libc::POLLIN), 0),
            opcode::Accept::CODE => match by.below(8) {
                0 => (-libc::ECONNABORTED, 0),
                1 => (-libc::EMFILE, 0),
                _ => (self.open(), if by.one_in(4) { 0 } else { MORE }),
            },
            _ => unreachable!("a held request's opcode: {code}"),
        };
        if flags & BUFFER != 0 && !by.one_in(4) {
            flags |= MORE;
        }
        self.posted.push_back((id, result, flags));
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
    /// Each send not come back: whose it is.
    sends: BTreeMap<u32, u32>,
    sends_made: u32,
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
                driver.push(IoOp::RecvArm { fd, token: token(TokenClass::Recv, socket) });
            }
            _ => self.close(driver, socket),
        }
    }

    fn close(&mut self, driver: &mut UringDriver, socket: u32) {
        let fd = self.open.remove(&socket).expect("open");
        self.closing.insert(socket);
        driver.push(IoOp::Close { fd, token: token(TokenClass::Close, socket) });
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
            (TokenClass::Recv, CompletionResult::Recv { buf, .. }) => pool.release(buf),
            (TokenClass::Close, CompletionResult::Closed) => {
                assert!(self.closing.contains(&name), "nobody closed {name}");
                assert!(self.closed.insert(name), "one Closed for {name}");
                assert!(!self.sends.values().any(|of| *of == name), "a send of {name} is out");
            }
            (TokenClass::Recv, CompletionResult::RecvDropped)
            | (TokenClass::Accept | TokenClass::Recv, CompletionResult::Error { buf: None, .. }) => {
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
    for _ in 0..count {
        let Some((id, result, flags)) = kernel.posted.pop_front() else { break };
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

/// One history: 300 turns, then every descriptor closes, and all of it ends. The closes, the
/// cancels that missed, and the requests beside a closed connection's.
fn run(mode: RingMode, seed: u64) -> [u32; 3] {
    const TURNS: u32 = 300;
    let by = &mut Chance(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let config =
        UringConfig { mode, setup: SetupFlags::DeferTaskrun, submit: SubmitPolicy::Batched };
    let mut driver = UringDriver::new(RingEntries::of::<64>(), config).expect("a ring");
    let mut pool = BufferPool::new(12, 64);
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
            (0..by.below(6)).for_each(|_| client.ask(&mut driver, &mut pool, by));
        } else {
            while let Some((&socket, _)) = client.open.first_key_value() {
                client.close(&mut driver, socket);
            }
        }
        driver.apply_ops(&mut pool, &mut out);
        assert!(out.is_empty(), "nothing ends before the kernel says so");
        driver.replenish_and_resume(&mut pool);
        let room = if by.one_in(4) { by.below(6) as usize } else { usize::MAX };
        kernel.submit(&mut driver, &client, room, by);
        judge(&driver, &kernel);
        for _ in 0..by.below(6) {
            if !kernel.held.is_empty() {
                let at = by.below(kernel.held.len() as u64) as usize;
                // At the end no peer acts: a request ends by its cancel, or never.
                if !ending || kernel.held[at].marked {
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
    assert_eq!(driver.ops.len(), 0, "{mode:?}, seed {seed}: an operation is left");
    assert!(driver.closing.is_empty() && driver.recvs.is_empty() && driver.accepts.is_empty());
    assert_eq!(pool.reconcile(), Ok(()), "{mode:?}, seed {seed}: every buffer returned");
    [client.closed.len() as u32, kernel.missed, kernel.beside_the_last]
}

#[test]
fn the_driver_knows_what_the_kernel_holds_in_every_order_of_answers() {
    for mode in [RingMode::Probed, RingMode::Degraded] {
        let ran = (1..=400).map(|seed| run(mode, seed));
        let [closed, missed, beside] =
            ran.fold([0; 3], |sum, ran| [0, 1, 2].map(|i| sum[i] + ran[i]));
        assert!(closed > 1_000, "VACUOUS closes: {mode:?} {closed}");
        assert!(missed > 1_000, "VACUOUS missed-cancels: {mode:?} {missed}");
        assert!(beside > 1_000, "VACUOUS numbers-taken-again: {mode:?} {beside}");
    }
}
