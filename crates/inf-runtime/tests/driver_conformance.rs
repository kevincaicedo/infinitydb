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
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use inf_alloc::{BufferPool, LeaseKind};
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
        self.out.clear();
        self.driver
            .submit_and_reap(
                &mut self.pool,
                Wait::Park { timeout: Some(Duration::from_millis(20)) },
                &mut self.out,
            )
            .expect("submit_and_reap");
        std::mem::take(&mut self.out)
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
/// `count` streams, each with a receive armed on its own slot and nothing sent
/// yet, by their peers.
fn armed_streams(
    driver: &mut impl BackendDriver,
    pool: &mut BufferPool,
    count: u32,
) -> Vec<UnixStream> {
    let mut out = Vec::new();
    // The first turn hands the kernel its buffers, before any receive asks.
    driver.submit_and_reap(pool, Wait::Poll, &mut out).expect("the pool staged");
    let mut peers = Vec::new();
    for slot in 0..count {
        let (conn, peer) = UnixStream::pair().expect("a pair");
        conn.set_nonblocking(true).expect("non-blocking");
        driver.push(IoOp::RecvArm { fd: conn.into_raw_fd(), token: recv_token(slot) });
        peers.push(peer);
    }
    driver.submit_and_reap(pool, Wait::Poll, &mut out).expect("the receives armed");
    assert!(out.is_empty(), "nothing was sent: {out:?}");
    peers
}

/// One turn takes every receive that is ready, each once: 100 sockets, on every
/// backend. A kernel from 6.13 on finishes 20 of them in one enter, so the ring
/// enters again (ADR-0007 A1); a backend that takes fewer than are ready leaves
/// the rest of a cell's requests to as many turns.
#[test]
fn a_turn_delivers_every_receive_that_is_ready() {
    const READY: u32 = 100;
    let mut driver = make_driver();
    // Twice the receives: a ring hands half of its pool to them.
    let mut pool = BufferPool::new(4 * READY as usize, 64);
    let mut peers = armed_streams(&mut driver, &mut pool, READY);
    for peer in &mut peers {
        peer.write_all(b"ready").expect("the bytes");
    }
    let mut out = Vec::new();
    BackendDriver::submit_and_reap(&mut driver, &mut pool, Wait::Poll, &mut out).expect("a turn");
    let mut got: Vec<u32> = out.iter().map(|completion| completion.token.slot()).collect();
    // The ring's kernel lists its work in the order it came; kqueue promises none.
    if cfg!(target_os = "macos") {
        got.sort_unstable();
    }
    assert_eq!(got.len(), READY as usize, "a turn took fewer receives than were ready");
    assert_eq!(got, (0..READY).collect::<Vec<_>>(), "each once, in the order they came");
    for completion in out {
        let CompletionResult::Recv { buf, len } = completion.result else {
            panic!("no receive: {completion:?}")
        };
        assert_eq!(pool.bytes(buf)[..len as usize], *b"ready");
        pool.release(buf);
    }
    #[cfg(target_os = "linux")]
    {
        let stats = driver.submit_stats();
        assert_eq!(stats.syscalls - stats.harvests, 1, "one enter of the turn's own: {stats:?}");
        harvested(stats);
    }
}

/// Whether the turn read by `stats`, whose work was more than a kernel's cut,
/// entered again for it. If not, this kernel cut nothing, and the turn proved
/// nothing about the harvest: said on the process's own stderr, which the test
/// runner does not hide, with the kernel's name.
#[cfg(all(target_os = "linux", feature = "uring"))]
fn harvested(stats: inf_runtime::SubmitStats) -> bool {
    if stats.harvests > 0 {
        return true;
    }
    let release = std::fs::read_to_string("/proc/sys/kernel/osrelease").expect("the release");
    let said = format!(
        "VACUOUS uncut-kernel: Linux {} finished everything in the turn's own enter, so no \
         harvest was tested\n",
        release.trim()
    );
    if cfg!(inf_canary_ring_harvest_off) {
        panic!("{said}");
    }
    let _ = std::io::stderr().write_all(said.as_bytes());
    false
}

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

/// What bounds a turn that enters again only to reap (ADR-0007 A1), on the product's ring. The
/// oracle is each test's own list of what it sent. A kernel that cuts no enter brings everything
/// in the turn's own, so a bound is judged where a harvest ran, and the count and the order
/// everywhere.
#[cfg(all(target_os = "linux", feature = "uring"))]
mod harvest {
    use std::collections::BTreeMap;
    use std::io::{Read, Write};
    use std::net::UdpSocket;
    use std::os::fd::IntoRawFd;
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc;

    use inf_alloc::{BufferPool, LeaseKind};
    use inf_runtime::limits::{HARVEST_BYTES_MAX, HARVEST_COMPLETIONS_MAX, TASK_WORK_CUT};
    use inf_runtime::{
        BackendDriver, Completion, CompletionResult, CompletionToken, IoOp, RingEntries,
        SubmitStats, TokenClass, UringDriver, Wait,
    };

    use super::{hang, harvested, make_ring, multishot_receive, recv_token, send_token, uring_env};

    /// `infinityd`'s ring, and its default pool.
    const RING: RingEntries = RingEntries::of::<512>();
    const BUFFERS: usize = 4_096;
    const SEGMENT: usize = 64;
    /// The most completions of earlier requests a turn takes: one enter's past its bound.
    const COMPLETIONS_MOST: usize = HARVEST_COMPLETIONS_MAX + TASK_WORK_CUT - 1;
    /// The enters a turn's completions pay for.
    const HARVESTS_MOST: u64 = (HARVEST_COMPLETIONS_MAX / TASK_WORK_CUT) as u64;

    /// A ring, its pool, what its last turn posted, and the most harvests a turn of its made.
    struct Turns {
        driver: UringDriver,
        pool: BufferPool,
        out: Vec<Completion>,
        harvests_max: u64,
    }

    impl Turns {
        /// `count` streams armed over `buffers` buffers, half of them the kernel's, and their
        /// peers. None on a degraded leg, whose ring provides no buffer.
        fn armed(buffers: usize, count: u32) -> Option<(Turns, Vec<UnixStream>)> {
            let mut driver = make_ring(RING, uring_env::config());
            if !multishot_receive(driver.capabilities()) {
                return None;
            }
            let mut pool = BufferPool::new(buffers, SEGMENT);
            let peers = super::armed_streams(&mut driver, &mut pool, count);
            Some((Turns { driver, pool, out: Vec::new(), harvests_max: 0 }, peers))
        }

        /// One polling turn: its stats, with its completions in `out`.
        fn turn(&mut self) -> SubmitStats {
            self.out.clear();
            self.driver.submit_and_reap(&mut self.pool, Wait::Poll, &mut self.out).expect("a turn");
            let stats = self.driver.submit_stats();
            self.harvests_max = self.harvests_max.max(stats.harvests);
            stats
        }

        /// The last turn's receives as slot and length, in order, their buffers given back.
        fn receives(&mut self) -> Vec<(u32, u32)> {
            let mut got = Vec::new();
            for completion in self.out.drain(..) {
                if let CompletionResult::Recv { buf, len } = completion.result {
                    self.pool.release(buf);
                    got.push((completion.token.slot(), len));
                }
            }
            got
        }

        /// The slots of the last turn's receives, in order.
        fn slots(&mut self) -> Vec<u32> {
            self.receives().into_iter().map(|(slot, _)| slot).collect()
        }

        /// Turns until `ready` receives came, those in `got` first: no turn made a loop of enters.
        fn take_the_rest(&mut self, mut got: Vec<u32>, ready: u32) -> Vec<u32> {
            let deadline = hang::Deadline::hang("the receives left to later turns");
            while got.len() < ready as usize {
                self.turn();
                got.extend(self.slots());
                deadline.check(|| format!("{} of {ready} receives", got.len()));
            }
            assert!(self.harvests_max <= HARVESTS_MOST, "{} harvests in a turn", self.harvests_max);
            got
        }
    }

    fn write_each(peers: &mut [UnixStream], bytes: &[u8]) {
        for peer in peers {
            peer.write_all(bytes).expect("the bytes");
        }
    }

    /// A cell that parks and wakes to 100 receives takes them all too, as a polling turn does.
    #[test]
    fn a_turn_that_parks_takes_every_receive() {
        const READY: u32 = 100;
        let Some((mut turns, mut peers)) = Turns::armed(BUFFERS, READY) else { return };
        write_each(&mut peers, b"ready");
        let park = Wait::Park { timeout: None };
        turns.driver.submit_and_reap(&mut turns.pool, park, &mut turns.out).expect("a turn");
        assert_eq!(turns.slots(), (0..READY).collect::<Vec<_>>(), "each once, in order");
        harvested(turns.driver.submit_stats());
    }

    /// Work the cut left may post nothing: a receive woken for bytes that something else read
    /// first. The harvest's enter then ends by its zero timeout, which is no error of the ring. A
    /// harvest that waited would hold the cell until the next request, so the turns are on a
    /// thread of their own, and their hang is this test's red.
    #[test]
    fn a_harvest_that_finds_nothing_ends_the_turn() {
        let deadline = hang::Deadline::hang("the turn");
        let (done, ended) = mpsc::channel();
        std::thread::spawn(move || {
            turns_over_bytes_read_by_another();
            done.send(())
        });
        ended.recv_timeout(deadline.left()).unwrap_or_else(|end| panic!("no turn's end ({end})"));
    }

    fn turns_over_bytes_read_by_another() {
        const READY: u32 = TASK_WORK_CUT as u32;
        let Some((mut turns, mut peers)) = Turns::armed(BUFFERS, READY) else { return };
        if !turns.driver.capabilities().defer_taskrun {
            return; // The kernel receives as the peer writes, before anything else can read.
        }
        let (conn, mut peer) = UnixStream::pair().expect("a pair");
        conn.set_nonblocking(true).expect("non-blocking");
        let mut thief = conn.try_clone().expect("a second descriptor");
        turns.driver.push(IoOp::RecvArm { fd: conn.into_raw_fd(), token: recv_token(READY) });
        assert_eq!(turns.turn().cqes, 0, "nothing was sent");
        write_each(&mut peers, b"ready");
        peer.write_all(b"taken").expect("the bytes");
        thief.read_exact(&mut [0; 5]).expect("the bytes the wakeup was for");
        let stats = turns.turn();
        assert_eq!(turns.slots(), (0..READY).collect::<Vec<_>>(), "the streams that hold bytes");
        if harvested(stats) {
            assert_eq!((stats.harvests, stats.cqes), (1, u64::from(READY)), "{stats:?}");
        }
        peer.write_all(b"later").expect("the bytes");
        assert_eq!(turns.take_the_rest(Vec::new(), 1), [READY], "its receive is still armed");
    }

    /// 1,000 receives ready: the turn ends at its bound, and the kernel keeps the rest, in order.
    #[test]
    fn a_turn_ends_at_its_bound_and_loses_nothing() {
        const READY: u32 = 1_000;
        let Some((mut turns, mut peers)) = Turns::armed(BUFFERS, READY) else { return };
        write_each(&mut peers, b"ready");
        let stats = turns.turn();
        let first = turns.slots();
        if harvested(stats) {
            let taken = first.len();
            assert!(taken <= COMPLETIONS_MOST, "{taken} receives of at most {COMPLETIONS_MOST}");
        }
        let got = turns.take_the_rest(first, READY);
        assert_eq!(got, (0..READY).collect::<Vec<_>>(), "each once, in the order they came");
    }

    /// 1,000 peers that hang up carry no bytes, so the completions alone bound the turn.
    #[test]
    fn a_turn_of_hang_ups_ends_at_its_completions() {
        const READY: u32 = 1_000;
        let Some((mut turns, peers)) = Turns::armed(BUFFERS, READY) else { return };
        drop(peers);
        let stats = turns.turn();
        let first = turns.receives();
        assert!(first.iter().all(|&(_, len)| len == 0), "an end of stream each");
        if harvested(stats) {
            let taken = first.len();
            assert!(taken <= COMPLETIONS_MOST, "{taken} ends of at most {COMPLETIONS_MOST}");
        }
        let got = turns.take_the_rest(first.into_iter().map(|(slot, _)| slot).collect(), READY);
        assert_eq!(got, (0..READY).collect::<Vec<_>>(), "each once, in the order they came");
    }

    /// 400 receives of a full buffer: the bytes end the turn long before the completions do.
    #[test]
    fn a_turn_of_long_receives_ends_at_its_bytes() {
        const READY: u32 = 400;
        let most = HARVEST_BYTES_MAX / SEGMENT + TASK_WORK_CUT - 1;
        let Some((mut turns, mut peers)) = Turns::armed(BUFFERS, READY) else { return };
        write_each(&mut peers, &[0x5A; SEGMENT]);
        let stats = turns.turn();
        let first = turns.slots();
        if harvested(stats) {
            assert!(first.len() <= most, "{} full buffers of at most {most}", first.len());
        }
        let got = turns.take_the_rest(first, READY);
        assert_eq!(got, (0..READY).collect::<Vec<_>>(), "each once, in the order they came");
    }

    /// 20 receives ready, all that one enter runs: the ring says that nothing is left, so the turn
    /// does not ask again. It is every turn of a kernel that cuts nothing, where a further enter
    /// would find no work and cost its price.
    #[test]
    fn a_turn_whose_enter_left_nothing_makes_no_harvest() {
        const READY: u32 = TASK_WORK_CUT as u32;
        let Some((mut turns, mut peers)) = Turns::armed(BUFFERS, READY) else { return };
        write_each(&mut peers, b"ready");
        let stats = turns.turn();
        assert_eq!(turns.slots(), (0..READY).collect::<Vec<_>>(), "all of them, in order");
        assert_eq!(stats.harvests, 0, "an enter for work the ring did not name: {stats:?}");
    }

    /// Requests the turn itself makes count for nothing, even while the ring says that work is
    /// left: 64 receives armed and 64 sends that fill them, in one turn.
    #[test]
    fn a_turns_own_sends_open_no_harvest() {
        const PAIRS: u32 = 64;
        let Some((mut turns, _)) = Turns::armed(BUFFERS, 0) else { return };
        for slot in 0..PAIRS {
            let (reader, writer) = UnixStream::pair().expect("a pair");
            turns.driver.push(IoOp::RecvArm { fd: reader.into_raw_fd(), token: recv_token(slot) });
            let buf = turns.pool.try_lease(LeaseKind::Send).expect("a send buffer");
            turns.driver.push(IoOp::Send {
                fd: writer.into_raw_fd(),
                buf,
                len: 5,
                token: send_token(slot),
            });
        }
        let stats = turns.turn();
        let sent = turns.out.iter().filter(|c| matches!(c.result, CompletionResult::Sent { .. }));
        assert_eq!(sent.count(), PAIRS as usize, "each send in its own turn");
        assert_eq!(stats.harvests, 0, "a turn's own requests opened a harvest: {stats:?}");
        let first = turns.slots();
        // Left for the next turn, so the ring said so and the turn did not follow; else the
        // kernel cut nothing, and there was nothing to follow.
        if first.len() == PAIRS as usize {
            harvested(stats);
        }
        let mut got = turns.take_the_rest(first, PAIRS);
        got.sort_unstable();
        assert_eq!(got, (0..PAIRS).collect::<Vec<_>>(), "each once");
    }

    /// 256 replies to send in the turn, and 256 buffers to give back, take nothing from its
    /// allowance: each of the 256 requests that are ready is received, as with none to send.
    #[test]
    fn a_turn_with_replies_to_send_takes_every_receive() {
        const READY: u32 = 256;
        let Some((mut turns, mut peers)) = Turns::armed(BUFFERS, READY) else { return };
        write_each(&mut peers, b"first");
        turns.turn();
        let first = turns.slots();
        let first = turns.take_the_rest(first, READY);
        assert_eq!(first, (0..READY).collect::<Vec<_>>(), "each once, in the order they came");
        let mut readers = Vec::new();
        for slot in 0..READY {
            let (reader, writer) = UnixStream::pair().expect("a pair");
            let buf = turns.pool.try_lease(LeaseKind::Send).expect("a send buffer");
            let fd = writer.into_raw_fd();
            turns.driver.push(IoOp::Send { fd, buf, len: 5, token: send_token(slot) });
            readers.push(reader);
        }
        write_each(&mut peers, b"again");
        let stats = turns.turn();
        let sent = turns.out.iter().filter(|c| matches!(c.result, CompletionResult::Sent { .. }));
        assert_eq!(sent.count(), READY as usize, "every reply left with the turn: {stats:?}");
        assert!(stats.sqes >= 2 * u64::from(READY), "a buffer given back for each: {stats:?}");
        let got = turns.slots();
        assert_eq!(got.len(), READY as usize, "the turn's own sends spent its allowance");
        assert_eq!(got, (0..READY).collect::<Vec<_>>(), "each once, in the order they came");
        harvested(stats);
        for reader in &mut readers {
            reader.read_exact(&mut [0; 5]).expect("the reply");
        }
    }

    /// 1,000 receives ready over 32 buffers: the turn takes the 32 and stops at the first enter
    /// that finds none, since each further one would only end receives, to be armed again.
    #[test]
    fn a_dry_pool_ends_the_harvest() {
        const READY: u32 = 1_000;
        const STAGED: usize = 32;
        let Some((mut turns, mut peers)) = Turns::armed(2 * STAGED, READY) else { return };
        write_each(&mut peers, b"ready");
        let stats = turns.turn();
        let dropped =
            turns.out.iter().filter(|c| matches!(c.result, CompletionResult::RecvDropped));
        let dropped = dropped.count();
        let first = turns.slots();
        assert_eq!(first.len(), STAGED, "every buffer the kernel had");
        if harvested(stats) {
            assert!(dropped <= TASK_WORK_CUT, "{dropped} receives ended for want of a buffer");
        }
        let mut got = turns.take_the_rest(first, READY);
        got.sort_unstable();
        assert_eq!(got, (0..READY).collect::<Vec<_>>(), "each once");
    }

    /// A submission queue of closes, then 100 receives that are ready: the flush reaps the closes
    /// first, they are the turn's own and open nothing by themselves, and the order holds.
    #[test]
    fn a_flushed_queue_of_closes_comes_before_the_receives() {
        const READY: u32 = 100;
        const CLOSES: u32 = RING.submissions() + 1;
        let Some((mut turns, mut peers)) = Turns::armed(BUFFERS, READY) else { return };
        for slot in 0..CLOSES {
            let fd = UdpSocket::bind("127.0.0.1:0").expect("socket").into_raw_fd();
            let token = CompletionToken::new(TokenClass::Close, slot, 0);
            turns.driver.push(IoOp::Close { fd, token });
        }
        write_each(&mut peers, b"ready");
        let stats = turns.turn();
        let deferred = harvested(stats);
        assert_eq!(stats.syscalls - stats.harvests, 2, "the flush's enter and the turn's own");
        let mut closed: BTreeMap<u32, usize> = BTreeMap::new();
        for (at, completion) in turns.out.iter().enumerate() {
            if matches!(completion.result, CompletionResult::Closed) {
                assert_eq!(closed.insert(completion.token.slot(), at), None, "closed once");
            }
        }
        assert_eq!(closed.len(), CLOSES as usize, "each close in its turn");
        // A ring that defers nothing completes a receive wherever it falls, between two closes too.
        if deferred {
            let flushed = closed.values().filter(|&&at| at < RING.submissions() as usize).count();
            assert_eq!(flushed, RING.submissions() as usize, "the flush's completions first");
        }
        assert_eq!(turns.slots(), (0..READY).collect::<Vec<_>>(), "then each receive, in order");
    }

    /// What a turn's flush received is in the turn's bytes: 513 receives armed over full buffers
    /// spend them before its own enter, which finds 100 earlier streams ready and is the last.
    #[test]
    fn a_flushs_receives_count_in_the_turns_bytes() {
        const READY: u32 = 100;
        const ARMED: u32 = RING.submissions() + 1;
        let Some((mut turns, mut peers)) = Turns::armed(BUFFERS, READY) else { return };
        write_each(&mut peers, b"ready");
        for slot in READY..READY + ARMED {
            let (reader, mut writer) = UnixStream::pair().expect("a pair");
            writer.write_all(&[0x5A; SEGMENT]).expect("the bytes");
            turns.driver.push(IoOp::RecvArm { fd: reader.into_raw_fd(), token: recv_token(slot) });
            peers.push(writer);
        }
        let stats = turns.turn();
        assert_eq!(stats.syscalls - stats.harvests, 2, "the flush's enter and the turn's own");
        assert_eq!(stats.harvests, 0, "a harvest past the bytes: {stats:?}");
        let first = turns.slots();
        let earlier = first.iter().filter(|&&slot| slot < READY).count();
        assert!(earlier >= TASK_WORK_CUT, "{earlier} of {READY}: too few to ask for a harvest");
        // Some were left, so the bytes stopped the turn; else the kernel cut nothing.
        if earlier == READY as usize {
            harvested(stats);
        }
        let mut got = turns.take_the_rest(first, READY + ARMED);
        got.sort_unstable();
        assert_eq!(got, (0..READY + ARMED).collect::<Vec<_>>(), "each once");
    }

    /// 40 streams of 33 full buffers, all that one piece of the kernel's work posts: the turn's
    /// own enter is past the bytes, so no other follows, and each stream comes whole.
    #[test]
    fn a_turn_of_streams_makes_no_harvest() {
        const STREAMS: u32 = 40;
        const BURST: usize = 33;
        let Some((mut turns, mut peers)) = Turns::armed(BUFFERS, STREAMS) else { return };
        write_each(&mut peers, &[0x5A; BURST * SEGMENT]);
        let stats = turns.turn();
        assert_eq!(stats.harvests, 0, "a harvest past the bytes: {stats:?}");
        let first = turns.slots();
        assert!(first.len() * SEGMENT >= HARVEST_BYTES_MAX, "{} buffers", first.len());
        let got = turns.take_the_rest(first, STREAMS * BURST as u32);
        let mut taken = [0; STREAMS as usize];
        for slot in got {
            taken[slot as usize] += 1;
        }
        assert_eq!(taken, [BURST; STREAMS as usize], "each stream whole");
    }

    /// The same streams in a turn that also submits, whose enter so runs the kernel's cut twice:
    /// 1,320 completions, past the queue's 1,024. The enter that left some on the kernel's list is
    /// counted (ADR-0179 A1.1), and each stream still comes whole. Without deferred task work the
    /// queue fills as the peers write, the turn reaps it first, and its enter leaves none.
    #[test]
    fn a_turns_own_enter_past_the_completion_queue_is_counted() {
        const STREAMS: u32 = 40;
        const BURST: usize = 33;
        let Some((mut turns, mut peers)) = Turns::armed(BUFFERS, STREAMS) else { return };
        write_each(&mut peers, &[0x5A; BURST * SEGMENT]);
        let (_reader, writer) = UnixStream::pair().expect("a pair");
        let buf = turns.pool.try_lease(LeaseKind::Send).expect("a send buffer");
        let token = send_token(STREAMS);
        turns.driver.push(IoOp::Send { fd: writer.into_raw_fd(), buf, len: 5, token });
        assert_eq!(turns.driver.uring_cq_overflowed(), 0, "before the turn");
        turns.turn();
        let passed = u64::from(turns.driver.capabilities().defer_taskrun);
        assert_eq!(turns.driver.uring_cq_overflowed(), passed, "enters that passed the queue");
        let first = turns.slots();
        let mut taken = [0; STREAMS as usize];
        for slot in turns.take_the_rest(first, STREAMS * BURST as u32) {
            taken[slot as usize] += 1;
        }
        assert_eq!(taken, [BURST; STREAMS as usize], "each stream whole");
    }
}
