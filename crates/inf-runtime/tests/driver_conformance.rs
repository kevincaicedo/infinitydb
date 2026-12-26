#![allow(
    clippy::disallowed_methods,
    reason = "test target: harness deadlines and timings, not cell code"
)]
//! `BackendDriver` conformance over real loopback TCP. Generic over the
//! driver so the same suite runs on kqueue (macOS dev tier) and io_uring
//! (Linux CI, `--features uring`) — M0-S04/S05 AC.
//!
//! Includes the buffer-lifecycle storm: random accept/recv/send/close cycles
//! must end with the pool fully reconciled (every lease provably returned).
//! Cycle count scales via `INF_LIFECYCLE_CYCLES` (the 1M-cycle AC run);
//! default is CI-sized.

// No backend ⇒ no suite: Linux runs need `--features uring` (kqueue is the
// macOS dev tier). An empty test crate here is correct — the CI matrix has a
// dedicated uring leg, and a panicking `make_driver` stub would not compile
// (`!` does not implement `BackendDriver`).
#![cfg(any(target_os = "macos", all(target_os = "linux", feature = "uring")))]

#[path = "../../../bins/infinityd/tests/support/hang.rs"]
mod hang;

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::fd::IntoRawFd;
use std::time::{Duration, Instant};

use inf_alloc::{BufferId, BufferPool, LeaseKind};
use inf_runtime::{
    BackendDriver, Completion, CompletionResult, CompletionToken, IoOp, TokenClass, Wait,
};

#[cfg(target_os = "macos")]
fn make_driver() -> impl BackendDriver {
    inf_runtime::KqueueDriver::new().expect("kqueue")
}

#[cfg(all(target_os = "linux", feature = "uring"))]
#[path = "support/uring_env.rs"]
mod uring_env;

#[cfg(all(target_os = "linux", feature = "uring"))]
fn make_driver() -> impl BackendDriver {
    make_ring(SMALL_RING, uring_env::config())
}

/// The ring of the tests no shape decides.
#[cfg(all(target_os = "linux", feature = "uring"))]
const SMALL_RING: inf_runtime::RingEntries = inf_runtime::RingEntries::of::<256>();

/// The file's one ring constructor: `config`'s selections, checked engaged.
#[cfg(all(target_os = "linux", feature = "uring"))]
fn make_ring(
    entries: inf_runtime::RingEntries,
    config: inf_runtime::UringConfig,
) -> inf_runtime::UringDriver {
    let driver = inf_runtime::UringDriver::new(entries, config).expect("io_uring");
    uring_env::assert_engaged(&driver.capabilities());
    driver
}

struct Rig {
    driver: Box<dyn DriverObj>,
    pool: BufferPool,
    out: Vec<Completion>,
    #[allow(dead_code)] // kept alive: the driver owns this fd for the rig's lifetime
    listener_fd: i32,
    port: u16,
}

/// Object-safe shim so the test rig can hold any driver (tests are not hot
/// paths; `dyn` is fine here).
trait DriverObj {
    fn push(&mut self, op: IoOp);
    fn submit_and_reap(
        &mut self,
        pool: &mut BufferPool,
        wait: Wait,
        out: &mut Vec<Completion>,
    ) -> std::io::Result<usize>;
    #[cfg(all(target_os = "linux", feature = "uring"))]
    fn caps(&self) -> inf_runtime::Capabilities;
}

impl<D: BackendDriver> DriverObj for D {
    fn push(&mut self, op: IoOp) {
        BackendDriver::push(self, op);
    }
    fn submit_and_reap(
        &mut self,
        pool: &mut BufferPool,
        wait: Wait,
        out: &mut Vec<Completion>,
    ) -> std::io::Result<usize> {
        BackendDriver::submit_and_reap(self, pool, wait, out)
    }
    #[cfg(all(target_os = "linux", feature = "uring"))]
    fn caps(&self) -> inf_runtime::Capabilities {
        BackendDriver::capabilities(self)
    }
}

const ACCEPT_TOKEN: u32 = 1;

impl Rig {
    fn new(pool_buffers: usize) -> Rig {
        Rig::over(Box::new(make_driver()), pool_buffers)
    }

    /// A rig over a ring built from `config` by the file's `make_ring`.
    #[cfg(all(target_os = "linux", feature = "uring"))]
    fn with_ring(pool_buffers: usize, config: inf_runtime::UringConfig) -> Rig {
        Rig::over(Box::new(make_ring(SMALL_RING, config)), pool_buffers)
    }

    fn over(driver: Box<dyn DriverObj>, pool_buffers: usize) -> Rig {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let listener_fd = listener.into_raw_fd(); // driver owns it now
        let mut rig = Rig {
            driver,
            pool: BufferPool::new(pool_buffers, 4096),
            out: Vec::new(),
            listener_fd,
            port,
        };
        rig.driver.push(IoOp::AcceptArm {
            listener: listener_fd,
            token: CompletionToken::new(TokenClass::Accept, ACCEPT_TOKEN, 0),
        });
        rig
    }

    fn connect(&self) -> TcpStream {
        let stream = TcpStream::connect(("127.0.0.1", self.port)).expect("connect");
        stream.set_read_timeout(Some(hang::HANG)).expect("timeout");
        stream
    }

    /// Pump the driver until `pred` matches a completion or time runs out;
    /// returns all completions harvested in the meantime.
    fn pump_until(&mut self, pred: impl Fn(&Completion) -> bool) -> Vec<Completion> {
        let deadline = hang::Deadline::hang("a completion");
        let mut seen = Vec::new();
        loop {
            self.out.clear();
            self.driver
                .submit_and_reap(
                    &mut self.pool,
                    Wait::Park { timeout: Some(Duration::from_millis(20)) },
                    &mut self.out,
                )
                .expect("submit_and_reap");
            let hit = self.out.iter().any(&pred);
            seen.append(&mut self.out);
            if hit {
                return seen;
            }
            deadline.check(|| format!("timed out; saw: {seen:?}"));
        }
    }

    /// One enter: what a single `submit_and_reap` posted, in its order.
    fn reap_once(&mut self) -> Vec<Completion> {
        self.reap(Wait::Park { timeout: Some(Duration::from_millis(20)) })
    }

    fn reap(&mut self, wait: Wait) -> Vec<Completion> {
        self.out.clear();
        self.driver.submit_and_reap(&mut self.pool, wait, &mut self.out).expect("submit_and_reap");
        std::mem::take(&mut self.out)
    }

    /// The next receive with bytes: its token's slot and its buffer, held.
    fn next_recv(&mut self) -> (u32, BufferId) {
        let seen = self.pump_until(|c| matches!(c.result, CompletionResult::Recv { .. }));
        let failed = seen.iter().find(|c| matches!(c.result, CompletionResult::Error { .. }));
        assert!(failed.is_none(), "resumed-in-error: a receive on a closed socket: {failed:?}");
        let mut received = seen.iter().filter_map(|c| match c.result {
            CompletionResult::Recv { buf, .. } => Some((c.token.slot(), buf)),
            _ => None,
        });
        let first = received.next().expect("pumped until a receive");
        assert_eq!(received.next(), None, "one buffer serves one receive");
        first
    }

    /// Receives that stopped for want of a buffer, the caller holding all the
    /// pool has: one for each of `slots`, stopped in that order, each with a
    /// byte that waits in its socket, and each told of its drop once.
    fn paused_receives(&mut self, slots: &[u32]) -> (Vec<BufferId>, Vec<(TcpStream, i32)>) {
        let mut holder = self.connect();
        let fd = self.accept_one(&holder);
        self.driver.push(IoOp::RecvArm { fd, token: recv_token(99) });
        let mut held = Vec::new();
        for _ in 0..self.pool.capacity() {
            holder.write_all(b"h").expect("the holder's byte");
            held.push(self.next_recv().1);
        }
        // Accepted against the order they stop in, so neither the numbers nor
        // the accepts give that order.
        let mut conns: Vec<(TcpStream, i32)> = slots
            .iter()
            .map(|_| {
                let client = self.connect();
                let fd = self.accept_one(&client);
                (client, fd)
            })
            .collect();
        conns.reverse();
        conns.push((holder, fd));
        for ((client, fd), &slot) in conns.iter_mut().zip(slots) {
            self.driver.push(IoOp::RecvArm { fd: *fd, token: recv_token(slot) });
            client.write_all(b"w").expect("a byte that waits");
            self.pump_until(|c| is_drop_of(c, slot));
        }
        for _ in 0..4 {
            let seen = self.reap_once();
            assert!(seen.is_empty(), "resumed-dry: no buffer came back: {seen:?}");
        }
        (held, conns)
    }

    fn accept_one(&mut self, client: &TcpStream) -> i32 {
        let _ = client;
        let seen = self.pump_until(|c| matches!(c.result, CompletionResult::Accepted { .. }));
        seen.iter()
            .find_map(|c| match c.result {
                CompletionResult::Accepted { fd } => Some(fd),
                _ => None,
            })
            .expect("accepted")
    }
}

fn recv_token(slot: u32) -> CompletionToken {
    CompletionToken::new(TokenClass::Recv, slot, 0)
}

/// Whether `c` tells the consumer that `slot`'s receive found no buffer.
fn is_drop_of(c: &Completion, slot: u32) -> bool {
    matches!(c.result, CompletionResult::RecvDropped) && c.token.slot() == slot
}

fn send_token(slot: u32) -> CompletionToken {
    CompletionToken::new(TokenClass::Send, slot, 0)
}

#[test]
fn accept_recv_echo_send_close_roundtrip() {
    let mut rig = Rig::new(8);
    let mut client = rig.connect();
    let conn = rig.accept_one(&client);

    rig.driver.push(IoOp::RecvArm { fd: conn, token: recv_token(7) });
    client.write_all(b"hello vortex lessons").expect("client write");

    let seen = rig.pump_until(|c| matches!(c.result, CompletionResult::Recv { .. }));
    let (buf, len) = seen
        .iter()
        .find_map(|c| match c.result {
            CompletionResult::Recv { buf, len } => {
                assert_eq!(c.token.slot(), 7, "recv completion carries the arm token");
                Some((buf, len))
            }
            _ => None,
        })
        .expect("recv");
    assert_eq!(&rig.pool.bytes(buf)[..len as usize], b"hello vortex lessons");

    // Echo it back on a send-leased buffer.
    let reply = rig.pool.try_lease(LeaseKind::Send).expect("send lease");
    rig.pool.bytes_mut(reply)[..len as usize].copy_from_slice(b"hello vortex lessons");
    rig.pool.release(buf); // recv buffer back to the pool
    rig.driver.push(IoOp::Send { fd: conn, buf: reply, len, token: send_token(7) });

    let seen = rig.pump_until(|c| matches!(c.result, CompletionResult::Sent { .. }));
    let sent_buf = seen
        .iter()
        .find_map(|c| match c.result {
            CompletionResult::Sent { buf } => Some(buf),
            _ => None,
        })
        .expect("sent");
    rig.pool.release(sent_buf);

    let mut echoed = vec![0u8; len as usize];
    client.read_exact(&mut echoed).expect("client read");
    assert_eq!(&echoed, b"hello vortex lessons");

    rig.driver.push(IoOp::Close { fd: conn, token: CompletionToken::new(TokenClass::Close, 7, 0) });
    rig.pump_until(|c| matches!(c.result, CompletionResult::Closed));
    assert_eq!(rig.pool.reconcile(), Ok(()), "all buffers returned");
}

#[test]
fn peer_close_delivers_eof_recv() {
    let mut rig = Rig::new(4);
    let client = rig.connect();
    let conn = rig.accept_one(&client);
    rig.driver.push(IoOp::RecvArm { fd: conn, token: recv_token(1) });
    drop(client); // peer closes

    let seen = rig.pump_until(|c| matches!(c.result, CompletionResult::Recv { len: 0, .. }));
    let buf = seen
        .iter()
        .find_map(|c| match c.result {
            CompletionResult::Recv { buf, len: 0 } => Some(buf),
            _ => None,
        })
        .expect("EOF recv");
    rig.pool.release(buf);
    assert_eq!(rig.pool.reconcile(), Ok(()));
}

#[test]
fn pool_exhaustion_pauses_and_resumes_recv() {
    // One buffer: the first recv leases it; while the consumer holds it,
    // more data arrives ⇒ RecvDropped (pause). Releasing the buffer must
    // auto-resume delivery — the backpressure seam (M0-S09 consumes this).
    let mut rig = Rig::new(1);
    let mut client = rig.connect();
    let conn = rig.accept_one(&client);
    rig.driver.push(IoOp::RecvArm { fd: conn, token: recv_token(2) });

    client.write_all(b"first").expect("write 1");
    let seen = rig.pump_until(|c| matches!(c.result, CompletionResult::Recv { .. }));
    let held = seen
        .iter()
        .find_map(|c| match c.result {
            CompletionResult::Recv { buf, .. } => Some(buf),
            _ => None,
        })
        .expect("first recv");

    client.write_all(b"second").expect("write 2");
    rig.pump_until(|c| matches!(c.result, CompletionResult::RecvDropped));

    // Pool still dry: no data can flow. Release ⇒ resume.
    rig.pool.release(held);
    let seen = rig.pump_until(|c| matches!(c.result, CompletionResult::Recv { .. }));
    let (buf, len) = seen
        .iter()
        .find_map(|c| match c.result {
            CompletionResult::Recv { buf, len } => Some((buf, len)),
            _ => None,
        })
        .expect("resumed recv");
    assert_eq!(&rig.pool.bytes(buf)[..len as usize], b"second");
    rig.pool.release(buf);
    assert_eq!(rig.pool.reconcile(), Ok(()));
}

/// Receives that stopped for want of a buffer go on in the order they stopped, each served,
/// however many buffers return at a time: here one, so one is served a turn and the rest stop
/// again behind those that waited.
#[test]
fn paused_receives_resume_in_the_order_they_paused() {
    let mut rig = Rig::new(1);
    let order = [12, 10, 13, 11];
    let (mut held, _conns) = rig.paused_receives(&order);
    let mut served = Vec::new();
    for _ in order {
        rig.pool.release(held.pop().expect("one buffer goes round"));
        let (slot, buf) = rig.next_recv();
        served.push(slot);
        held.push(buf);
    }
    held.into_iter().for_each(|buf| rig.pool.release(buf));
    // The kernel's queue, not the driver, orders what kqueue reads.
    if cfg!(target_os = "macos") {
        served.sort_by_key(|slot| order.iter().position(|o| o == slot));
    }
    assert_eq!(served, order, "resumed-out-of-turn: a receive that waited longer is behind");
    assert_eq!(rig.pool.reconcile(), Ok(()));
}

/// The submit that finds a buffer for each receive that waits resumes them all: none waits a turn
/// for the one before it.
#[test]
fn one_submit_resumes_every_receive_it_has_a_buffer_for() {
    // Twice what waits: io_uring lends the kernel half of the pool at most.
    let mut rig = Rig::new(6);
    let (held, _conns) = rig.paused_receives(&[10, 11, 12]);
    held.into_iter().for_each(|buf| rig.pool.release(buf));
    let mut served = Vec::new();
    for c in rig.reap_once() {
        let CompletionResult::Recv { buf, .. } = c.result else { continue };
        served.push(c.token.slot());
        rig.pool.release(buf);
    }
    served.sort_unstable();
    assert_eq!(served, [10, 11, 12], "resumed-late: a receive waits with a buffer free");
}

/// A receive disarmed while it waits, or closed, is not resumed, and the one behind both is. The
/// disarmed one reads its byte once it is armed again.
#[test]
fn a_paused_receive_that_is_disarmed_or_closed_is_not_resumed() {
    let mut rig = Rig::new(1);
    let (held, conns) = rig.paused_receives(&[10, 11, 12]);
    let (disarmed, closed) = (conns[0].1, conns[1].1);
    rig.driver.push(IoOp::RecvDisarm { fd: disarmed });
    let token = CompletionToken::new(TokenClass::Close, 11, 0);
    rig.driver.push(IoOp::Close { fd: closed, token });
    rig.pump_until(|c| matches!(c.result, CompletionResult::Closed));
    held.into_iter().for_each(|buf| rig.pool.release(buf));
    let (slot, buf) = rig.next_recv();
    assert_eq!(slot, 12, "resumed-in-error: one that waits no more went first");
    rig.pool.release(buf);
    for _ in 0..8 {
        let seen = rig.reap_once();
        let spoke = seen.iter().any(|c| [10, 11].contains(&c.token.slot()));
        assert!(!spoke, "resumed-in-error: a receive that waits no more: {seen:?}");
    }
    rig.driver.push(IoOp::RecvArm { fd: disarmed, token: recv_token(10) });
    let (slot, buf) = rig.next_recv();
    assert_eq!(slot, 10, "the byte waited for its receive to be armed again");
    rig.pool.release(buf);
    assert_eq!(rig.pool.reconcile(), Ok(()));
}

/// Receives that stop in one turn all wait, each under its own token.
#[test]
fn receives_that_stop_in_one_turn_are_each_resumed() {
    let mut rig = Rig::new(1);
    let (mut held, conns) = rig.paused_receives(&[10, 11, 12]);
    let slots = [20, 21, 22];
    for ((_, fd), slot) in conns.iter().zip(slots) {
        rig.driver.push(IoOp::RecvArm { fd: *fd, token: recv_token(slot) });
    }
    let seen = rig.pump_until(|c| is_drop_of(c, 22));
    let mut told: Vec<u32> = seen.iter().map(|c| c.token.slot()).collect();
    told.sort_unstable();
    assert_eq!(told, slots, "engagement: one submit armed them, one turn stopped them");
    let mut served = Vec::new();
    for _ in slots {
        rig.pool.release(held.pop().expect("one buffer goes round"));
        let (slot, buf) = rig.next_recv();
        served.push(slot);
        held.push(buf);
    }
    served.sort_unstable();
    assert_eq!(served, slots, "resumed-in-error: one is resumed for another");
}

/// Receives that wait and are disarmed, or closed, by one submit all leave the list: only the one
/// behind them is resumed.
#[test]
fn paused_receives_that_leave_in_one_submit_all_leave() {
    let mut rig = Rig::new(1);
    let (held, conns) = rig.paused_receives(&[10, 11, 12, 13, 14]);
    for (_, fd) in &conns[..2] {
        rig.driver.push(IoOp::RecvDisarm { fd: *fd });
    }
    for ((_, fd), slot) in conns[2..4].iter().zip([12, 13]) {
        let token = CompletionToken::new(TokenClass::Close, slot, 0);
        rig.driver.push(IoOp::Close { fd: *fd, token });
    }
    let mut closed = 0;
    while closed < 2 {
        let seen = rig.pump_until(|c| matches!(c.result, CompletionResult::Closed));
        closed += seen.iter().filter(|c| matches!(c.result, CompletionResult::Closed)).count();
    }
    held.into_iter().for_each(|buf| rig.pool.release(buf));
    let (slot, buf) = rig.next_recv();
    assert_eq!(slot, 14, "resumed-in-error: one that left went first");
    rig.pool.release(buf);
    for _ in 0..8 {
        let seen = rig.reap_once();
        assert!(seen.is_empty(), "resumed-in-error: a receive that left the list: {seen:?}");
    }
}

/// A receive armed again while it waits is one receive, its new token's, behind those that
/// stopped before its second stop.
#[test]
fn a_paused_receive_armed_again_waits_once_under_its_new_token() {
    let mut rig = Rig::new(1);
    let (held, conns) = rig.paused_receives(&[10, 11]);
    rig.driver.push(IoOp::RecvArm { fd: conns[0].1, token: recv_token(20) });
    rig.pump_until(|c| is_drop_of(c, 20));
    held.into_iter().for_each(|buf| rig.pool.release(buf));
    let mut served = Vec::new();
    for _ in 0..2 {
        let (slot, buf) = rig.next_recv();
        served.push(slot);
        rig.pool.release(buf);
    }
    if cfg!(target_os = "macos") {
        served.sort_unstable();
    }
    assert_eq!(served, [11, 20], "armed-twice: the first arm's place or token stood");
    assert_eq!(rig.pool.reconcile(), Ok(()));
}

/// A connection of the storm below. A token names one for good: a number the kernel gives again is
/// another connection's.
struct StormConn {
    client: TcpStream,
    fd: i32,
    token: CompletionToken,
    armed: bool,
    /// The client sends no more, and whether its receive has been told so.
    half_closed: bool,
    ended: bool,
    sent: u32,
    read: u32,
}

/// The storm's connections and the buffers its consumer has not given back, oldest first.
struct Storm {
    rig: Rig,
    conns: Vec<StormConn>,
    held: Vec<BufferId>,
    opened: u32,
    dropped: u32,
    /// Numbers a later connection was given.
    reused: u32,
    closed_fds: Vec<i32>,
}

impl Storm {
    fn open(&mut self) {
        let client = self.rig.connect();
        let fd = loop {
            let seen = self.rig.reap_once();
            if let Some(fd) = self.hear(seen) {
                break fd;
            }
        };
        self.opened += 1;
        self.reused += u32::from(self.closed_fds.contains(&fd));
        let token = recv_token(self.opened);
        self.rig.driver.push(IoOp::RecvArm { fd, token });
        self.conns.push(StormConn {
            client,
            fd,
            token,
            armed: true,
            half_closed: false,
            ended: false,
            sent: 0,
            read: 0,
        });
    }

    fn close(&mut self, at: usize) {
        let conn = self.conns.swap_remove(at);
        let token = CompletionToken::new(TokenClass::Close, conn.token.slot(), 0);
        self.rig.driver.push(IoOp::Close { fd: conn.fd, token });
        self.closed_fds.push(conn.fd);
        // What the kernel had already read for it may still come, ahead of its `Closed`.
        let deadline = hang::Deadline::hang("a close");
        loop {
            let mut seen = self.rig.reap_once();
            let end = seen.iter().position(|c| c.token == token);
            let after = end.map(|end| seen.split_off(end));
            seen.retain(|c| match c.result {
                CompletionResult::Recv { buf, .. } if c.token == conn.token => {
                    self.held.push(buf);
                    false
                }
                _ => c.token != conn.token,
            });
            assert_eq!(self.hear(seen), None, "no client connects during a close");
            if let Some(after) = after {
                assert!(matches!(after[0].result, CompletionResult::Closed), "{after:?}");
                self.hear(after.into_iter().skip(1).collect());
                return;
            }
            deadline.check(String::new);
        }
    }

    /// Every receive is an open connection's, in its bytes' order. Returns an accepted descriptor.
    fn hear(&mut self, seen: Vec<Completion>) -> Option<i32> {
        let mut accepted = None;
        for c in seen {
            if let CompletionResult::Accepted { fd } = c.result {
                accepted = Some(fd);
                continue;
            }
            let conn = self.conns.iter_mut().find(|conn| conn.token == c.token);
            let conn = conn.unwrap_or_else(|| panic!("resumed-in-error: {c:?} of a closed one"));
            match c.result {
                CompletionResult::Recv { buf, len } => {
                    assert!(!conn.ended, "resumed-in-error: a receive past its stream's end");
                    for &byte in &self.rig.pool.bytes(buf)[..len as usize] {
                        assert_eq!(byte, conn.read as u8, "resumed-in-error: read out of order");
                        conn.read += 1;
                    }
                    conn.ended = len == 0;
                    self.held.push(buf);
                }
                CompletionResult::RecvDropped => self.dropped += 1,
                ref other => panic!("no receive of the storm ends so: {other:?}"),
            }
        }
        accepted
    }

    fn turn(&mut self, wait: Wait) {
        let seen = self.rig.reap(wait);
        assert_eq!(self.hear(seen), None, "every client was accepted as it connected");
    }

    fn send(&mut self, at: usize, bytes: u32) {
        let conn = &mut self.conns[at];
        for _ in 0..bytes {
            conn.client.write_all(&[conn.sent as u8]).expect("a client's byte");
            conn.sent += 1;
        }
    }
}

/// Receives that stop for want of a buffer, are disarmed, armed again, closed and followed by a
/// connection of their number, in any order and several to a submit: each open one reads its
/// client's bytes whole and in order, and its end, once buffers are free, and none goes on past
/// its disarm. One lost from the list would never read again.
#[test]
fn a_storm_of_pauses_loses_no_receive_and_resumes_none_twice() {
    const CONNS: usize = 6;
    const STEPS: u32 = 300;
    const PARK: Wait = Wait::Park { timeout: Some(Duration::from_millis(5)) };
    let mut engaged = (0, 0);
    for seed in 1..=8u64 {
        let mut rng = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let mut next = move |below: usize| {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            (rng % below as u64) as usize
        };
        let mut storm = Storm {
            rig: Rig::new(4),
            conns: Vec::new(),
            held: Vec::new(),
            opened: 0,
            dropped: 0,
            reused: 0,
            closed_fds: Vec::new(),
        };
        (0..CONNS).for_each(|_| storm.open());
        for _ in 0..STEPS {
            for _ in 0..next(4) {
                let at = next(CONNS);
                match next(10) {
                    0..=3 if !storm.conns[at].half_closed => storm.send(at, 1 + next(3) as u32),
                    4 | 5 if !storm.conns[at].ended => {
                        let conn = &mut storm.conns[at];
                        conn.armed = !conn.armed;
                        let op = if conn.armed {
                            IoOp::RecvArm { fd: conn.fd, token: conn.token }
                        } else {
                            IoOp::RecvDisarm { fd: conn.fd }
                        };
                        storm.rig.driver.push(op);
                    }
                    // Once a client: macOS refuses a second with `ENOTCONN`, Linux does nothing.
                    6 if next(3) == 0 && !storm.conns[at].half_closed => {
                        let conn = &mut storm.conns[at];
                        conn.client.shutdown(Shutdown::Write).expect("a client's end");
                        conn.half_closed = true;
                    }
                    7 if next(2) == 0 => {
                        storm.close(at);
                        storm.open();
                    }
                    8 | 9 if !storm.held.is_empty() => {
                        let buf = storm.held.remove(0);
                        storm.rig.pool.release(buf);
                    }
                    _ => {}
                }
            }
            storm.turn(Wait::Poll);
        }
        for conn in storm.conns.iter_mut().filter(|conn| !conn.armed && !conn.ended) {
            conn.armed = true;
            storm.rig.driver.push(IoOp::RecvArm { fd: conn.fd, token: conn.token });
        }
        let deadline = hang::Deadline::hang("the storm's bytes");
        while storm.conns.iter().any(|c| c.read < c.sent || c.half_closed && !c.ended) {
            std::mem::take(&mut storm.held).into_iter().for_each(|b| storm.rig.pool.release(b));
            storm.turn(PARK);
            deadline.check(|| "receive-lost: a client's bytes wait with every buffer free".into());
        }
        // One operation a receive: with it cancelled, the next bytes stay in their socket.
        let read: Vec<u32> = storm.conns.iter().map(|conn| conn.read).collect();
        for conn in &storm.conns {
            storm.rig.driver.push(IoOp::RecvDisarm { fd: conn.fd });
        }
        (0..3).for_each(|_| storm.turn(PARK));
        for at in (0..CONNS).filter(|&at| !storm.conns[at].half_closed).collect::<Vec<_>>() {
            storm.send(at, 1);
        }
        (0..3).for_each(|_| storm.turn(PARK));
        let after: Vec<u32> = storm.conns.iter().map(|conn| conn.read).collect();
        assert_eq!(after, read, "armed-twice: a receive outlived its disarm, seed {seed}");
        (0..CONNS).for_each(|_| storm.close(0));
        storm.held.into_iter().for_each(|buf| storm.rig.pool.release(buf));
        assert_eq!(storm.rig.pool.reconcile(), Ok(()), "seed {seed}");
        engaged = (engaged.0 + storm.dropped, engaged.1 + storm.reused);
    }
    assert!(engaged.0 > 50 && engaged.1 > 50, "engagement: dropped, reused {engaged:?}");
}

#[test]
fn close_cancels_blocked_sends_and_returns_buffers() {
    let mut rig = Rig::new(8);
    let client = rig.connect();
    let conn = rig.accept_one(&client);

    // Shrink the kernel send buffer, then flood it without the client
    // reading until a send actually blocks (EAGAIN ⇒ queued in the driver).
    set_small_sndbuf(conn);
    let mut queued_any = false;
    for i in 0..64u32 {
        let buf = rig.pool.try_lease(LeaseKind::Send).expect("lease");
        let payload = rig.pool.buf_size() as u32;
        rig.pool.bytes_mut(buf).fill(0xAB);
        rig.driver.push(IoOp::Send { fd: conn, buf, len: payload, token: send_token(i) });
        rig.out.clear();
        rig.driver.submit_and_reap(&mut rig.pool, Wait::Poll, &mut rig.out).expect("submit");
        let mut done = false;
        for c in rig.out.drain(..) {
            match c.result {
                CompletionResult::Sent { buf } => {
                    rig.pool.release(buf);
                    done = true;
                }
                CompletionResult::Error { buf: Some(buf), .. } => {
                    rig.pool.release(buf);
                    done = true;
                }
                _ => {}
            }
        }
        if !done {
            queued_any = true; // this send is now blocked in the driver
            break;
        }
    }
    assert!(queued_any, "could not block a send; cancel path unexercised");

    rig.driver.push(IoOp::Close { fd: conn, token: CompletionToken::new(TokenClass::Close, 9, 0) });
    let seen = rig.pump_until(|c| matches!(c.result, CompletionResult::Closed));
    for c in &seen {
        match c.result {
            CompletionResult::Error { errno, buf: Some(buf) } => {
                assert_eq!(errno, libc::ECANCELED, "blocked sends cancel on close");
                rig.pool.release(buf);
            }
            // A send that raced ahead of the cancel still terminates the
            // lease — either terminal returns the buffer, that is the proof.
            CompletionResult::Sent { buf } => rig.pool.release(buf),
            _ => {}
        }
    }
    assert_eq!(rig.pool.reconcile(), Ok(()), "cancelled sends returned every buffer");
    drop(client);
}

#[test]
fn buffer_lifecycle_storm_reconciles_to_zero() {
    // M0-S04 AC shape: N random accept/recv/send/close cycles; the pool's
    // lease accounting must reconcile exactly. 1M cycles via
    // INF_LIFECYCLE_CYCLES=1000000 (release build) for the gate artifact.
    let cycles: u32 =
        std::env::var("INF_LIFECYCLE_CYCLES").ok().and_then(|v| v.parse().ok()).unwrap_or(500);

    let mut rig = Rig::new(16);
    let mut rng: u64 = 0x9E3779B97F4A7C15;
    let mut next_rand = move || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };

    for cycle in 0..cycles {
        let mut client = rig.connect();
        let conn = rig.accept_one(&client);
        rig.driver.push(IoOp::RecvArm { fd: conn, token: recv_token(cycle & 0xFF_FFFF) });

        let payload_len = (next_rand() % 1024 + 1) as usize;
        let payload: Vec<u8> = (0..payload_len).map(|i| (i as u8) ^ (cycle as u8)).collect();
        client.write_all(&payload).expect("storm write");

        // Collect until the full payload arrived (may split across recvs).
        let mut got = Vec::new();
        while got.len() < payload_len {
            let seen = rig.pump_until(|c| matches!(c.result, CompletionResult::Recv { .. }));
            for c in seen {
                if let CompletionResult::Recv { buf, len } = c.result {
                    got.extend_from_slice(&rig.pool.bytes(buf)[..len as usize]);
                    rig.pool.release(buf);
                }
            }
        }
        assert_eq!(got, payload, "cycle {cycle}: payload corrupted");

        // Echo roughly half the time to mix send lifecycles in.
        if next_rand().is_multiple_of(2) {
            let buf = rig.pool.try_lease(LeaseKind::Send).expect("storm lease");
            let n = payload_len.min(rig.pool.buf_size()) as u32;
            rig.pool.bytes_mut(buf)[..n as usize].copy_from_slice(&payload[..n as usize]);
            rig.driver.push(IoOp::Send {
                fd: conn,
                buf,
                len: n,
                token: send_token(cycle & 0xFF_FFFF),
            });
            let seen = rig.pump_until(|c| matches!(c.result, CompletionResult::Sent { .. }));
            for c in seen {
                if let CompletionResult::Sent { buf } = c.result {
                    rig.pool.release(buf);
                }
            }
            let mut echoed = vec![0u8; n as usize];
            client.read_exact(&mut echoed).expect("storm echo read");
        }

        rig.driver.push(IoOp::Close {
            fd: conn,
            token: CompletionToken::new(TokenClass::Close, cycle & 0xFF_FFFF, 0),
        });
        rig.pump_until(|c| matches!(c.result, CompletionResult::Closed));

        assert_eq!(
            rig.pool.leased(),
            0,
            "cycle {cycle}: leases outstanding after terminal completions"
        );
    }

    assert_eq!(rig.pool.reconcile(), Ok(()), "storm must reconcile to zero");
    let (recv_leases, send_leases) = rig.pool.lease_counts();
    assert!(recv_leases >= u64::from(cycles), "every cycle leased at least one recv buffer");
    assert!(send_leases > 0, "storm exercised the send lifecycle");
}

/// F-L11-08: a send blocked on `EAGAIN` arms the write filter; when a
/// *later* `Send` on the same fd drains the whole queue on the submit
/// path, the filter must go with it. A level-triggered filter left armed
/// fires on every wait — the reactor can never park again on that fd.
#[test]
fn write_filter_disarms_after_a_late_send_drains_the_queue() {
    let mut rig = Rig::new(8);
    let mut client = rig.connect();
    let conn = rig.accept_one(&client);

    // Block a send: small send buffer, the client not reading.
    set_small_sndbuf(conn);
    let mut blocked = None;
    for i in 0..64u32 {
        let buf = rig.pool.try_lease(LeaseKind::Send).expect("lease");
        let payload = rig.pool.buf_size() as u32;
        rig.pool.bytes_mut(buf).fill(0xAB);
        rig.driver.push(IoOp::Send { fd: conn, buf, len: payload, token: send_token(i) });
        rig.out.clear();
        rig.driver.submit_and_reap(&mut rig.pool, Wait::Poll, &mut rig.out).expect("submit");
        let mut done = false;
        for c in rig.out.drain(..) {
            if let CompletionResult::Sent { buf } | CompletionResult::Error { buf: Some(buf), .. } =
                c.result
            {
                rig.pool.release(buf);
                done = true;
            }
        }
        if !done {
            blocked = Some(i);
            break;
        }
    }
    let blocked = blocked.expect("could not block a send; the write filter was never armed");

    // The regime: room appears before the driver's next wait — the peer
    // drains, the kernel buffer grows — and the *next* `Send` on the fd
    // is what empties the queue, on the submit path.
    set_sndbuf(conn, 1 << 20);
    drain_client(&mut client);
    let late = rig.pool.try_lease(LeaseKind::Send).expect("lease");
    rig.pool.bytes_mut(late)[..4].copy_from_slice(b"late");
    rig.driver.push(IoOp::Send { fd: conn, buf: late, len: 4, token: send_token(1000) });
    rig.out.clear();
    rig.driver.submit_and_reap(&mut rig.pool, Wait::Poll, &mut rig.out).expect("submit");
    let mut sent: Vec<u32> = Vec::new();
    for c in rig.out.drain(..) {
        if let CompletionResult::Sent { buf } = c.result {
            rig.pool.release(buf);
            sent.push(c.token.slot());
        }
    }
    sent.sort_unstable();
    assert_eq!(sent, vec![blocked, 1000], "regime: the late send drained the queue synchronously");
    drain_client(&mut client);

    // Nothing is pending on the driver: a park must last its timeout and
    // produce nothing. Three in a row — an orphaned filter returns at once
    // every time.
    let started = Instant::now();
    for round in 0..3 {
        rig.out.clear();
        let produced = rig
            .driver
            .submit_and_reap(
                &mut rig.pool,
                Wait::Park { timeout: Some(Duration::from_millis(100)) },
                &mut rig.out,
            )
            .expect("park");
        assert_eq!(produced, 0, "round {round}: a spurious completion {:?}", rig.out);
    }
    let waited = started.elapsed();
    assert!(
        // nextest-clock: a lower bound on an elapsed time: load only lengthens it
        waited >= Duration::from_millis(200),
        "three 100 ms parks returned after {waited:?}: the write filter is still armed"
    );
    assert_eq!(rig.pool.reconcile(), Ok(()));
    drop(client);
}

/// Lane L11 N19 (batch 70, macOS): a `Close` on a socket whose kernel
/// receive queue still holds bytes the consumer never read. The stop
/// path drops post-mark input by design (ADR-0124 D2) and the peer is
/// owed a FIN, not a reset; XNU sends RST for unread input at close, so
/// the driver discards it first (`shutdown(SHUT_RD)`). The regime is
/// input already delivered: bytes a peer keeps sending after the FIN
/// are reset by TCP itself on every kernel, so the pipeline fits the
/// receive window (64 KiB) and settles before the close. io_uring's tier
/// is not measured here: its multishot recv drains the socket into the
/// pool ahead of any close, and Linux ignores `SHUT_RD` for this.
#[cfg(target_os = "macos")]
#[test]
fn close_with_unread_input_is_a_fin_not_a_reset() {
    let mut rig = Rig::new(4);
    let mut client = rig.connect();
    let conn = rig.accept_one(&client);
    client.set_read_timeout(Some(hang::HANG)).expect("timeout");
    client.write_all(&vec![0x2A; 64 << 10]).expect("pipeline");
    rig.driver.push(IoOp::RecvArm { fd: conn, token: recv_token(0) });
    let got = rig.pump_until(|c| matches!(c.result, CompletionResult::Recv { .. }));
    std::thread::sleep(Duration::from_millis(50)); // the pipeline has landed
    for c in got {
        if let CompletionResult::Recv { buf, .. } = c.result {
            rig.pool.release(buf);
        }
    }
    rig.driver.push(IoOp::Close { fd: conn, token: CompletionToken::new(TokenClass::Close, 0, 0) });
    let closed = rig.pump_until(|c| matches!(c.result, CompletionResult::Closed));
    assert!(closed.iter().any(|c| matches!(c.result, CompletionResult::Closed)));
    let mut rest = Vec::new();
    let read = client.read_to_end(&mut rest);
    assert!(read.is_ok(), "the close was a reset, not a FIN: {read:?}");
    assert_eq!(rig.pool.reconcile(), Ok(()));
}

/// What one reap posted for the connection under test, in the reap's order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Event {
    Data(u32),
    End,
    Dropped,
    Closed,
}

/// `reaped`'s completions for the receive `recv` and the close `close` as
/// events, each `Recv`'s buffer returned to the pool; another token's
/// completion is skipped. A receive or close that fails is no event of
/// these tests' contracts, so it fails the test.
fn events_of(
    pool: &mut BufferPool,
    reaped: Vec<Completion>,
    recv: CompletionToken,
    close: CompletionToken,
) -> Vec<Event> {
    let mut events = Vec::new();
    for c in reaped {
        if c.token != recv && c.token != close {
            continue;
        }
        match c.result {
            CompletionResult::Recv { buf, len } => {
                pool.release(buf);
                events.push(if len == 0 { Event::End } else { Event::Data(len) });
            }
            CompletionResult::RecvDropped => events.push(Event::Dropped),
            CompletionResult::Closed => events.push(Event::Closed),
            other => panic!("an unexpected completion for {:?}: {other:?}", c.token),
        }
    }
    events
}

/// Whether a test of the multishot receive reads it on this ring. A ring
/// the environment degrades (the kernel matrix's degraded leg, whose mode
/// `make_ring` checked engaged) takes the oneshot receive, and the test
/// reads the same order there; a probed ring the kernel gave no multishot
/// receive cannot be judged, and a skip that exits 0 is no instrument.
#[cfg(all(target_os = "linux", feature = "uring"))]
fn multishot_receive(caps: inf_runtime::Capabilities) -> bool {
    if caps.multishot_recv {
        return true;
    }
    assert!(
        uring_env::degraded_selected(),
        "VACUOUS multishot-unsupported: a probed ring without multishot receive: {caps:?}"
    );
    false
}

/// The peer's bytes come before its end of stream (ADR-0196 D1): the
/// client writes 64 B and shuts its write side before the driver's next
/// enter, so a multishot receive posts the data and the zero-length `Recv`
/// in one reap, and the driver's order inside one reap is the subject. A
/// zero-length `Recv` ahead of the bytes is `eof-before-data`. A kernel
/// that split them across reaps reached no shared reap: the order is still
/// read, then the run is `VACUOUS`, never green. The oneshot receive posts
/// one completion an arm and re-arms on the next submit, so it has no
/// shared reap to reach: its order alone is read.
#[cfg(all(target_os = "linux", feature = "uring"))]
#[test]
fn multishot_recv_posts_data_before_eof() {
    const ENTERS_MAX: usize = 8;
    let mut rig = Rig::new(8);
    let mut client = rig.connect();
    let conn = rig.accept_one(&client);
    let multishot = multishot_receive(rig.driver.caps());
    let recv = recv_token(3);
    let close = CompletionToken::new(TokenClass::Close, 3, 0);
    rig.driver.push(IoOp::RecvArm { fd: conn, token: recv });
    client.write_all(&[0x5A; 64]).expect("client write");
    client.shutdown(Shutdown::Write).expect("client FIN");

    let mut seen: Vec<(usize, Event)> = Vec::new();
    for enter in 0..ENTERS_MAX {
        let reaped = rig.reap_once();
        let events = events_of(&mut rig.pool, reaped, recv, close);
        seen.extend(events.into_iter().map(|event| (enter, event)));
        if seen.iter().any(|&(_, event)| event == Event::End) {
            break;
        }
    }
    let end = seen
        .iter()
        .position(|&(_, event)| event == Event::End)
        .unwrap_or_else(|| panic!("no end of stream in {ENTERS_MAX} enters: {seen:?}"));
    let before: u32 = seen[..end]
        .iter()
        .map(|&(_, event)| if let Event::Data(len) = event { len } else { 0 })
        .sum();
    assert_eq!(
        before, 64,
        "eof-before-data: {before} of the 64 bytes written before the FIN came first: {seen:?}"
    );
    assert!(
        seen[..end].iter().all(|&(_, event)| matches!(event, Event::Data(_))),
        "only the bytes precede the end of stream: {seen:?}"
    );
    if multishot {
        let (data_enter, end_enter) = (seen[end - 1].0, seen[end].0);
        assert_eq!(
            data_enter, end_enter,
            "VACUOUS single-reap-unreached: the kernel posted the bytes in enter {data_enter} and \
             the end of stream in enter {end_enter}"
        );
    }

    rig.driver.push(IoOp::Close { fd: conn, token: close });
    rig.pump_until(|c| matches!(c.result, CompletionResult::Closed));
    assert_eq!(rig.pool.reconcile(), Ok(()), "every buffer returned");
}

/// The events of `recv` and `close` from the next enter until `Closed`,
/// then two enters more, each tagged with its enter: a `Recv` the driver
/// posts after `Closed` is read wherever it lands.
#[cfg(all(target_os = "linux", feature = "uring"))]
fn events_through_closed(
    rig: &mut Rig,
    recv: CompletionToken,
    close: CompletionToken,
) -> Vec<(usize, Event)> {
    const ENTERS_AFTER_CLOSED: usize = 2;
    let deadline = hang::Deadline::hang("a Closed completion");
    let mut seen: Vec<(usize, Event)> = Vec::new();
    let mut enter = 0;
    while !seen.iter().any(|&(_, event)| event == Event::Closed) {
        deadline.check(|| format!("no Closed: {seen:?}"));
        let reaped = rig.reap_once();
        let events = events_of(&mut rig.pool, reaped, recv, close);
        seen.extend(events.into_iter().map(|event| (enter, event)));
        enter += 1;
    }
    for _ in 0..ENTERS_AFTER_CLOSED {
        let reaped = rig.reap_once();
        let events = events_of(&mut rig.pool, reaped, recv, close);
        seen.extend(events.into_iter().map(|event| (enter, event)));
        enter += 1;
    }
    seen
}

/// The close-order oracle (ADR-0196 D1): the driver queues the fd's
/// cancels before the close and posts `Closed` after them, so no `Recv`
/// with bytes follows `Closed` (`recv-after-closed`). Engagement: the
/// client's 64 bytes posted before `Closed`, else
/// `recv-before-close-unreached`, `VACUOUS`, never green.
#[cfg(all(target_os = "linux", feature = "uring"))]
fn judge_close_order(seen: &[(usize, Event)]) {
    let closed = seen.iter().position(|&(_, event)| event == Event::Closed).expect("Closed");
    let after: Vec<&(usize, Event)> =
        seen[closed..].iter().filter(|(_, event)| matches!(event, Event::Data(_))).collect();
    assert!(after.is_empty(), "recv-after-closed: bytes posted after Closed: {seen:?}");
    assert!(
        seen[..closed].iter().any(|&(_, event)| event == Event::Data(64)),
        "VACUOUS recv-before-close-unreached: no 64-byte Recv before Closed: {seen:?}"
    );
}

/// A close ends the receive, where the kernel posts completions between
/// enters: a ring set up without deferred task work
/// (`SetupFlags::NoDeferTaskrun`, a boot selection). The receive is armed
/// and submitted before the client writes, so the bytes' `Recv` is in the
/// ring as the write returns, and the `Close` rides the next enter. This
/// order is this regime's alone: under deferred task work, with the
/// receive submitted before the bytes arrive, the kernel posts them at the
/// next enter's task work, after the cancel the `Close` queues there ended
/// the receive, and that enter reaps `Closed` alone. The ring's mode is
/// still the environment's, so the degraded leg reads the oneshot receive.
#[cfg(all(target_os = "linux", feature = "uring"))]
#[test]
fn close_posts_no_recv_after_closed() {
    use inf_runtime::SetupFlags;
    let config = uring_env::config().with_setup(SetupFlags::NoDeferTaskrun);
    let mut rig = Rig::with_ring(8, config);
    assert!(!rig.driver.caps().defer_taskrun, "the no-DEFER_TASKRUN tier");
    let mut client = rig.connect();
    let conn = rig.accept_one(&client);
    multishot_receive(rig.driver.caps());
    let recv = recv_token(4);
    let close = CompletionToken::new(TokenClass::Close, 4, 0);
    rig.driver.push(IoOp::RecvArm { fd: conn, token: recv });
    let armed = rig.reap_once();
    let early = events_of(&mut rig.pool, armed, recv, close);
    assert!(early.is_empty(), "nothing is posted before the client writes: {early:?}");

    client.write_all(&[0x5A; 64]).expect("client write");
    rig.driver.push(IoOp::Close { fd: conn, token: close });
    let seen = events_through_closed(&mut rig, recv, close);
    judge_close_order(&seen);
    assert_eq!(rig.pool.reconcile(), Ok(()), "every buffer returned");
    drop(client);
}

/// A close ends the receive on the shipped ring, deferred task work
/// included: the client's 64 bytes wait in the socket before the receive
/// is armed, and the receive and the `Close` ride one enter after the
/// write, so the receive's first attempt finds the bytes and posts them,
/// then the close's cancel ends it, and the driver dispatches the reap in
/// the ring's order. The ring is the environment's, so the degraded leg
/// reads the oneshot receive.
#[cfg(all(target_os = "linux", feature = "uring"))]
#[test]
fn close_with_receive_posts_no_recv_after_closed() {
    let mut rig = Rig::new(8);
    let mut client = rig.connect();
    let conn = rig.accept_one(&client);
    multishot_receive(rig.driver.caps());
    let recv = recv_token(5);
    let close = CompletionToken::new(TokenClass::Close, 5, 0);
    client.write_all(&[0x5A; 64]).expect("client write");
    wait_readable(conn);
    rig.driver.push(IoOp::RecvArm { fd: conn, token: recv });
    rig.driver.push(IoOp::Close { fd: conn, token: close });
    let seen = events_through_closed(&mut rig, recv, close);
    judge_close_order(&seen);
    assert_eq!(rig.pool.reconcile(), Ok(()), "every buffer returned");
    drop(client);
}

/// Waits, at most the hang bound, until `fd` has bytes to read: the client's write
/// is in the server's socket before the test arms a receive.
#[cfg(all(target_os = "linux", feature = "uring"))]
fn wait_readable(fd: i32) {
    let mut poll = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    let hang_ms = i32::try_from(hang::HANG.as_millis()).expect("the hang bound in ms");
    // SAFETY: `poll` is one valid, initialized pollfd that outlives the call.
    let ready = unsafe { libc::poll(&mut poll, 1, hang_ms) };
    assert_eq!(ready, 1, "the client's bytes reached the server's socket");
    assert_ne!(poll.revents & libc::POLLIN, 0, "readable: {:#x}", poll.revents);
}

/// The end of stream ends the receive, on every backend (ADR-0196 A1.3): no
/// `Recv` follows the zero-length one for the token while the fd stays
/// open (`recv-after-eof`), and the half-closed peer still reads what the
/// server sends it, then its end of stream at the `Close`.
#[test]
fn eof_ends_the_receive() {
    const ENTERS_OPEN: usize = 8;
    let mut rig = Rig::new(8);
    let mut client = rig.connect();
    let conn = rig.accept_one(&client);
    let recv = recv_token(6);
    let close = CompletionToken::new(TokenClass::Close, 6, 0);
    rig.driver.push(IoOp::RecvArm { fd: conn, token: recv });
    client.write_all(&[0x5A; 64]).expect("client write");
    client.shutdown(Shutdown::Write).expect("client FIN");

    let reaped = rig.pump_until(|c| {
        c.token == recv && matches!(c.result, CompletionResult::Recv { len: 0, .. })
    });
    let mut seen = events_of(&mut rig.pool, reaped, recv, close);
    let end = seen.iter().position(|&event| event == Event::End).expect("the end of stream");
    let bytes: u32 =
        seen[..end].iter().map(|&event| if let Event::Data(len) = event { len } else { 0 }).sum();
    assert_eq!(bytes, 64, "the bytes before the end of stream: {seen:?}");
    for _ in 0..ENTERS_OPEN {
        let reaped = rig.reap_once();
        seen.extend(events_of(&mut rig.pool, reaped, recv, close));
    }
    assert_eq!(
        seen.len(),
        end + 1,
        "recv-after-eof: a receive event after the zero-length Recv, the fd open: {seen:?}"
    );

    let reply = rig.pool.try_lease(LeaseKind::Send).expect("send lease");
    rig.pool.bytes_mut(reply)[..64].fill(0xA5);
    rig.driver.push(IoOp::Send { fd: conn, buf: reply, len: 64, token: send_token(6) });
    let reaped = rig.pump_until(|c| matches!(c.result, CompletionResult::Sent { .. }));
    for c in reaped {
        match c.result {
            CompletionResult::Sent { buf } => rig.pool.release(buf),
            _ => seen.extend(events_of(&mut rig.pool, vec![c], recv, close)),
        }
    }
    let mut echoed = [0u8; 64];
    client.read_exact(&mut echoed).expect("the half-closed client reads the reply");
    assert_eq!(echoed, [0xA5; 64]);

    rig.driver.push(IoOp::Close { fd: conn, token: close });
    let reaped = rig.pump_until(|c| matches!(c.result, CompletionResult::Closed));
    seen.extend(events_of(&mut rig.pool, reaped, recv, close));
    assert_eq!(seen.len(), end + 2, "recv-after-eof: the events to Closed: {seen:?}");
    let mut rest = Vec::new();
    let read = client.read_to_end(&mut rest).expect("the client reads its end of stream");
    assert_eq!(read, 0, "nothing after the reply, then the end of stream: {rest:?}");
    assert_eq!(rig.pool.reconcile(), Ok(()), "every buffer returned");
}

/// Reads whatever the peer has already delivered and stops at the first
/// empty poll (the driver is not running, so nothing more can arrive).
fn drain_client(client: &mut TcpStream) {
    client.set_nonblocking(true).expect("nonblocking");
    let mut scratch = [0u8; 1 << 16];
    let mut idle_polls = 0;
    while idle_polls < 3 {
        match client.read(&mut scratch) {
            Ok(0) => break,
            Ok(_) => idle_polls = 0,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                idle_polls += 1;
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => panic!("drain: {e}"),
        }
    }
    client.set_nonblocking(false).expect("blocking");
}

fn set_small_sndbuf(fd: i32) {
    set_sndbuf(fd, 4096);
}

fn set_sndbuf(fd: i32, size: libc::c_int) {
    // SAFETY: setsockopt with a valid int pointer on a live socket.
    unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_SNDBUF,
            (&raw const size).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
}

/// The `sqes_per_submit` tripwire's canary, in tree (ADR-0209 D5): 16
/// closes of fresh sockets, each one SQE with nothing in flight on its fd,
/// read at the driver and through a cell loop under each submit policy.
/// The driver leg reads the loop's two inputs (`SubmitStats`); the loop leg
/// reads the loop's own fold. A restock of P provided buffers may ride the
/// first call: batched reads (P + 16) / 2 >= 8 SQEs an enter, per-SQE
/// (P + 16) / (P + 18) < 1.
#[cfg(all(target_os = "linux", feature = "uring"))]
mod submit_policy {
    use std::net::UdpSocket;
    use std::os::fd::IntoRawFd;

    use inf_alloc::BufferPool;
    use inf_foundation::CellId;
    use inf_foundation::bounded::{Cap, CapCensus, CapFill};
    use inf_foundation::time::StdClock;
    use inf_runtime::{
        BackendDriver, CellLoop, CellPlane, Completion, CompletionResult, CompletionToken, IoOp,
        LoopConfig, LoopCx, SubmitPolicy, SubmitStats, TimerSet, TokenClass, Wait,
    };

    use super::{SMALL_RING, make_ring, uring_env};

    const CLOSES: u32 = 16;
    const OWNERS: Cap = Cap::entries::<1>("submit-policy-owners", CapFill::Serving);
    /// The loop leg's hang bound: the closes complete within a few
    /// iterations, so this bound ends a hang and decides nothing.
    const ITERATIONS_MAX: u32 = 10_000;

    fn closes() -> Vec<IoOp> {
        (0..CLOSES)
            .map(|slot| {
                let fd = UdpSocket::bind("127.0.0.1:0").expect("socket").into_raw_fd();
                IoOp::Close { fd, token: CompletionToken::new(TokenClass::Close, slot, 0) }
            })
            .collect()
    }

    /// The driver leg: the stats of the call that carries the closes, after
    /// a warm-up call (`submit_and_reap` resets them at each call).
    fn measured_call(policy: SubmitPolicy) -> SubmitStats {
        let mut driver = make_ring(SMALL_RING, uring_env::config().with_submit(policy));
        let mut pool = BufferPool::new(16, 4096);
        let mut out = Vec::new();
        driver.submit_and_reap(&mut pool, Wait::Poll, &mut out).expect("warm-up");
        for op in closes() {
            driver.push(op);
        }
        out.clear();
        driver.submit_and_reap(&mut pool, Wait::Poll, &mut out).expect("the measured call");
        driver.submit_stats()
    }

    #[test]
    fn a_batched_ring_enters_once_for_every_queued_sqe() {
        let stats = measured_call(SubmitPolicy::Batched);
        assert!(stats.sqes >= u64::from(CLOSES), "every close rode the call: {stats:?}");
        assert_eq!(stats.syscalls, 1, "one enter for the call's SQEs: {stats:?}");
    }

    #[test]
    fn a_per_sqe_ring_enters_before_every_chain() {
        let stats = measured_call(SubmitPolicy::PerSqe);
        assert!(stats.sqes >= u64::from(CLOSES), "every close rode the call: {stats:?}");
        // Every queued chain is a single SQE (a close, or a restock), so the
        // call enters once for each and once more for its reap.
        assert_eq!(stats.syscalls, stats.sqes + 1, "an enter before every SQE: {stats:?}");
    }

    /// Pushes the closes once, in its first PARSE, and counts their `Closed`.
    struct ClosePlane {
        pending: Vec<IoOp>,
        closed: u32,
    }

    impl CellPlane for ClosePlane {
        fn on_completion(&mut self, _cx: &mut LoopCx<'_>, c: Completion) {
            if matches!(c.result, CompletionResult::Closed) {
                self.closed += 1;
            }
        }
        fn parse_execute(&mut self, cx: &mut LoopCx<'_>) {
            for op in self.pending.drain(..) {
                cx.push(op);
            }
        }
        fn respond(&mut self, _cx: &mut LoopCx<'_>) {}
    }

    /// The loop leg: `tripwires()`'s `sqes_per_submit` (x1000) once every
    /// close completed.
    fn sqes_per_submit(policy: SubmitPolicy) -> u64 {
        let (census, serve_mark) = CapCensus::new(CellId(0));
        let timers = TimerSet::build(OWNERS, &census).expect("the leg's timer set");
        let driver = make_ring(SMALL_RING, uring_env::config().with_submit(policy));
        let pool = BufferPool::new(16, 4096);
        let config = LoopConfig::default();
        let executor = inf_runtime::ExecutorLayout::new(&census).build().expect("no class");
        let mut cell =
            CellLoop::new(driver, StdClock::new(), pool, config, serve_mark, timers, executor);
        let mut plane = ClosePlane { pending: closes(), closed: 0 };
        let mut iterations = 0;
        while plane.closed < CLOSES {
            assert!(iterations < ITERATIONS_MAX, "{} of {CLOSES} closes completed", plane.closed);
            cell.run_iteration(&mut plane).expect("an iteration");
            iterations += 1;
        }
        let (name, value) = cell.tripwires()[0];
        assert_eq!(name, inf_foundation::tripwire::SQES_PER_SUBMIT);
        value
    }

    #[test]
    #[cfg(not(feature = "no-tripwires"))]
    fn the_tripwire_reads_a_batched_loop_at_eight_sqes_an_enter_or_more() {
        let ratio = sqes_per_submit(SubmitPolicy::Batched);
        assert!(ratio >= 8_000, "sqes_per_submit x1000 = {ratio}: batching is not exercised");
    }

    #[test]
    #[cfg(not(feature = "no-tripwires"))]
    fn the_tripwire_trips_on_a_per_sqe_loop() {
        let ratio = sqes_per_submit(SubmitPolicy::PerSqe);
        assert!(ratio < 1_000, "sqes_per_submit x1000 = {ratio}: the canary did not trip");
    }
}

/// The product's ring over a cell's first turn, and a turn that fills it (ADR-0179 A1.1): the
/// flush reaps before each enter, and no turn parks over a completion it holds.
#[cfg(all(target_os = "linux", feature = "uring"))]
mod full_submission_queue {
    use std::io::Write;
    use std::net::{TcpListener, TcpStream, UdpSocket};
    use std::os::fd::{AsRawFd, IntoRawFd, RawFd};
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc;

    use inf_alloc::BufferPool;
    use inf_foundation::FileOffset;
    use inf_runtime::{
        BackendDriver, Completion, CompletionResult, CompletionToken, IoOp, RingEntries,
        SetupFlags, StableBytes, SubmitPolicy, SubmitStats, TokenClass, UringDriver, Wait,
        WriteBarrier,
    };

    use super::{hang, make_ring, multishot_receive, recv_token, uring_env};

    /// `infinityd`'s.
    const RING: RingEntries = RingEntries::of::<512>();
    /// `infinityd`'s default pool, half of it staged for receives in the first turn: 2,048
    /// `ProvideBuffers`, one completion each, and the wake descriptor's watch.
    const BUFFERS: usize = 4_096;
    const FIRST_TURN_SQES: u64 = 2_049;

    /// The first turn of a cell under `policy`: its stats and the enters that left completions
    /// on the kernel's list. None on a degraded leg, whose ring provides no buffer.
    fn first_turn(policy: SubmitPolicy) -> Option<(SubmitStats, u64)> {
        let mut driver = make_ring(RING, uring_env::config().with_submit(policy));
        if !multishot_receive(driver.capabilities()) {
            return None;
        }
        let (watch, _waker) = inf_runtime::net::wake_pair().expect("an eventfd");
        driver.adopt_wake_fd(watch);
        let mut pool = BufferPool::new(BUFFERS, 64);
        let mut out = Vec::new();
        driver.submit_and_reap(&mut pool, Wait::Poll, &mut out).expect("the first turn");
        assert_eq!(pool.staged(), BUFFERS / 2, "the turn stages the receive half of the pool");
        Some((driver.submit_stats(), driver.uring_cq_overflowed()))
    }

    #[test]
    fn a_cells_first_turn_leaves_no_completion_on_the_kernels_list() {
        let Some((stats, overflowed)) = first_turn(SubmitPolicy::Batched) else { return };
        assert_eq!(stats.sqes, FIRST_TURN_SQES, "{stats:?}");
        // One enter for each full submission queue, and the turn's own.
        assert_eq!(stats.syscalls, 4 + 1, "{stats:?}");
        assert_eq!(overflowed, 0, "enters that left completions on the kernel's list: {stats:?}");
    }

    #[test]
    fn a_per_sqe_first_turn_leaves_no_completion_on_the_kernels_list() {
        let Some((stats, overflowed)) = first_turn(SubmitPolicy::PerSqe) else { return };
        assert_eq!((stats.sqes, stats.syscalls), (FIRST_TURN_SQES, FIRST_TURN_SQES + 1));
        assert_eq!(overflowed, 0, "enters that left completions on the kernel's list: {stats:?}");
    }

    /// A turn that closes as many sockets as fill the submission queue, then arms a receive on a
    /// peer that never writes, and parks with no timeout: what each completion of it reports.
    fn turn_over_a_silent_peer() -> Vec<Completion> {
        let mut driver = make_ring(RING, uring_env::config());
        let mut pool = BufferPool::new(16, 4_096);
        let mut out = Vec::new();
        driver.submit_and_reap(&mut pool, Wait::Poll, &mut out).expect("warm-up");
        out.clear();
        for slot in 0..RING.submissions() {
            let fd = UdpSocket::bind("127.0.0.1:0").expect("socket").into_raw_fd();
            driver
                .push(IoOp::Close { fd, token: CompletionToken::new(TokenClass::Close, slot, 0) });
        }
        let (silent, _peer) = UnixStream::pair().expect("a pair");
        driver.push(IoOp::RecvArm { fd: silent.into_raw_fd(), token: recv_token(0) });
        driver
            .submit_and_reap(&mut pool, Wait::Park { timeout: None }, &mut out)
            .expect("the turn");
        assert_eq!(driver.submit_stats().syscalls, 2, "the closes filled the submission queue");
        out
    }

    /// The closes complete in the flush's enter and nothing completes after it, so a turn that
    /// waited for one more completion would wait for ever: the call is on a thread of its own,
    /// and its hang is this test's red.
    #[test]
    fn a_turn_never_parks_over_a_completion_its_flush_reaped() {
        let deadline = hang::Deadline::hang("the turn");
        let (done, turned) = mpsc::channel();
        std::thread::spawn(move || done.send(turn_over_a_silent_peer()));
        let out = turned.recv_timeout(deadline.left()).unwrap_or_else(|end| {
            panic!("the turn parked over completions its flush had reaped ({end})")
        });
        let mut closed: Vec<u32> = out
            .iter()
            .filter(|c| matches!(c.result, CompletionResult::Closed))
            .map(|c| c.token.slot())
            .collect();
        closed.sort_unstable();
        assert_eq!(closed, (0..RING.submissions()).collect::<Vec<_>>(), "each close once: {out:?}");
    }

    /// Pushes `count` closes, each of a socket nothing else holds: one completion each, posted in
    /// the enter that takes it.
    fn push_closes(driver: &mut UringDriver, count: u32) {
        for slot in 0..count {
            let fd = UdpSocket::bind("127.0.0.1:0").expect("socket").into_raw_fd();
            driver
                .push(IoOp::Close { fd, token: CompletionToken::new(TokenClass::Close, slot, 0) });
        }
    }

    /// A linked pair that finds one free entry waits for the enter and goes in whole: its write
    /// fails, and the link holds only inside one submission, so its sync is cancelled.
    #[test]
    fn a_linked_pair_at_the_last_entry_is_entered_whole() {
        let mut driver = make_ring(RING, uring_env::config());
        let mut pool = BufferPool::new(16, 4_096);
        let mut out = Vec::new();
        driver.submit_and_reap(&mut pool, Wait::Poll, &mut out).expect("warm-up");
        out.clear();
        push_closes(&mut driver, RING.submissions() - 1);
        let unconnected = UdpSocket::bind("127.0.0.1:0").expect("socket");
        let frame: &'static [u8] = &[0x5A; 512];
        // SAFETY: a static's bytes are live and never written.
        let data = unsafe { StableBytes::new(frame) };
        let (write, sync) = (
            CompletionToken::new(TokenClass::LogWrite, 1, 0),
            CompletionToken::new(TokenClass::Fsync, 2, 0),
        );
        driver.push(IoOp::LogWrite {
            fd: unconnected.as_raw_fd(),
            offset: FileOffset::new(0).expect("zero"),
            data,
            token: write,
            barrier: WriteBarrier::LinkedFsync { fsync_token: sync },
        });
        let errno_of = |out: &[Completion], token| {
            out.iter().find_map(|c| match c.result {
                CompletionResult::Error { errno, .. } if c.token == token => Some(errno),
                _ => None,
            })
        };
        let deadline = hang::Deadline::hang("the pair's completions");
        let mut enters = 0;
        while errno_of(&out, write).is_none() || errno_of(&out, sync).is_none() {
            driver.submit_and_reap(&mut pool, Wait::Poll, &mut out).expect("a turn");
            enters = if enters == 0 { driver.submit_stats().syscalls } else { enters };
            deadline.check(|| format!("the pair's completions: {out:?}"));
        }
        assert_eq!(enters, 2, "the closes left the pair one entry");
        assert_eq!(errno_of(&out, write), Some(libc::EDESTADDRREQ));
        assert_eq!(errno_of(&out, sync), Some(libc::ECANCELED), "the pair was split");
    }

    /// Bytes of a receive buffer below: a segment of that many bytes is one completion.
    const SEGMENT: usize = 64;

    /// A ring on the no-`DEFER_TASKRUN` tier, whose kernel posts between enters, with its pool
    /// staged and one multishot receive armed on the returned peer; none on a degraded leg.
    fn armed_stream() -> Option<(UringDriver, BufferPool, UnixStream, RawFd)> {
        let config = uring_env::config().with_setup(SetupFlags::NoDeferTaskrun);
        let mut driver = make_ring(RING, config);
        if !multishot_receive(driver.capabilities()) {
            return None;
        }
        let mut pool = BufferPool::new(BUFFERS, SEGMENT);
        let mut out = Vec::new();
        driver.submit_and_reap(&mut pool, Wait::Poll, &mut out).expect("the pool staged");
        let (conn, peer) = UnixStream::pair().expect("a pair");
        let conn = conn.into_raw_fd();
        driver.push(IoOp::RecvArm { fd: conn, token: recv_token(0) });
        driver.submit_and_reap(&mut pool, Wait::Poll, &mut out).expect("the receive armed");
        assert!(out.is_empty(), "nothing was sent: {out:?}");
        Some((driver, pool, peer, conn))
    }

    /// Completions that stood in the queue before the turn leave it before the turn's own enter,
    /// so the ones that enter posts fit: 600 receives, then a submission queue of closes.
    #[test]
    fn a_turns_own_enter_starts_with_an_empty_completion_queue() {
        const STANDING: usize = 600;
        let Some((mut driver, mut pool, mut peer, _conn)) = armed_stream() else { return };
        push_closes(&mut driver, RING.submissions());
        peer.write_all(&[0x5A; STANDING * SEGMENT]).expect("the segments");
        let mut out = Vec::new();
        driver.submit_and_reap(&mut pool, Wait::Poll, &mut out).expect("the turn");
        assert_eq!(driver.submit_stats().syscalls, 1, "no enter but the turn's own");
        assert_eq!(out.len(), STANDING + RING.submissions() as usize, "both kinds, in one turn");
        assert_eq!(driver.uring_cq_overflowed(), 0, "completions were left on the kernel's list");
    }

    /// A receive the kernel ends at a full completion queue posts its last bytes without
    /// `F_MORE`; the driver delivers them and arms it again, and the stream goes on in order.
    #[test]
    fn a_receive_ended_at_a_full_completion_queue_is_armed_again() {
        const SEGMENTS: usize = 1_500;
        let Some((mut driver, mut pool, mut peer, _conn)) = armed_stream() else { return };
        let sent: Vec<u8> = (0..SEGMENTS * SEGMENT).map(|at| (at / SEGMENT % 251) as u8).collect();
        peer.write_all(&sent).expect("the segments");
        let deadline = hang::Deadline::hang("the stream");
        let (mut got, mut receives, mut sqes) = (Vec::new(), 0, 0);
        let mut turn = |got: &mut Vec<u8>, receives: &mut u64| {
            let mut out = Vec::new();
            driver.submit_and_reap(&mut pool, Wait::Poll, &mut out).expect("a turn");
            sqes += driver.submit_stats().sqes;
            for completion in out {
                let CompletionResult::Recv { buf, len } = completion.result else {
                    panic!("no receive: {completion:?}")
                };
                got.extend_from_slice(&pool.bytes(buf)[..len as usize]);
                pool.release(buf);
                *receives += 1;
            }
        };
        while got.len() < sent.len() {
            turn(&mut got, &mut receives);
            deadline.check(|| format!("{} of {} bytes: armed again?", got.len(), sent.len()));
        }
        assert!(got == sent, "the stream came out of order");
        // The last turn's buffers are staged again, and its receive armed.
        turn(&mut got, &mut receives);
        assert!(sqes > receives, "the queue never ended the receive: {sqes} SQEs, {receives}");
    }

    /// An accept that finds the completion queue full ends with its socket: the driver delivers
    /// the connection and arms the accept again, so the next one is accepted too.
    #[test]
    fn an_accept_ended_at_a_full_completion_queue_is_armed_again() {
        const SEGMENTS: usize = 1_500;
        let Some((mut driver, mut pool, mut peer, _conn)) = armed_stream() else { return };
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("the listener's address");
        let accept = CompletionToken::new(TokenClass::Accept, 1, 0);
        driver.push(IoOp::AcceptArm { listener: listener.into_raw_fd(), token: accept });
        let mut out = Vec::new();
        driver.submit_and_reap(&mut pool, Wait::Poll, &mut out).expect("the accept armed");
        // The receive's completions fill the queue as the write returns, then a client connects.
        peer.write_all(&[0x5A; SEGMENTS * SEGMENT]).expect("the segments");
        let deadline = hang::Deadline::hang("an accepted connection");
        let mut accepted = 0;
        for client in 1..=2 {
            let _client = TcpStream::connect(address).expect("connect");
            while accepted < client {
                driver.submit_and_reap(&mut pool, Wait::Poll, &mut out).expect("a turn");
                if accepted == 0 {
                    let full = 2 * RING.submissions() as usize;
                    assert!(out.len() > full, "the queue was not full: {} completions", out.len());
                }
                for completion in out.drain(..) {
                    match completion.result {
                        CompletionResult::Accepted { .. } => accepted += 1,
                        CompletionResult::Recv { buf, .. } => pool.release(buf),
                        other => panic!("neither an accept nor a receive: {other:?}"),
                    }
                }
                deadline.check(|| format!("{accepted} of {client} connections accepted"));
            }
        }
        assert_eq!(accepted, 2, "each connection once");
    }
}
