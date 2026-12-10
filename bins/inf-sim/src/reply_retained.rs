//! `m45-reply-retained`: the retained account's DST oracle fed by the store
//! (ADR-0229 A2). Two cells, every
//! cell's effect log armed at its build; each drained batch goes through the
//! port (`harness::retained`), whose violations are the run's.
//!
//! The seed draws the owner cell; the other is the consumer. On the owner
//! the cap is lowered to 1 MiB and the turn's count to 4 before the first
//! command. Its own driver, one command at a time, settled, none naming a
//! key twice (asserted), records each command's op by key hash, the port's
//! ledger of a `Step` retirement's cause, and each deadline it sets, the
//! port's check of an `Expiry`. No `maxmemory` is set: an `Eviction` is red.
//!
//! 1. **K39.** Six documents of 256 KiB under one hash tag; six consumer
//!    connections open a remote `JSON.GET` of each in one step; the
//!    consumer is held from the step its six opens are begun until one
//!    `DEL` of the six ends on the owner. B's bound: the owner's high water
//!    at most the cap and the largest charge the step retired; liveness, the
//!    `DEL`'s step frees at least twice (`VACUOUS`).
//! 2. **Floor.** Under a 256 KiB cap, held documents whose bodies are under
//!    the least charge, retired to the cap, then a larger one: its step frees
//!    at its bound, ⌈its charge ÷ the least charge⌉, two or more.
//! 3. **Stores.** A held document of database 1 retired first, then four of
//!    database 0 past the cap: the rule frees in database 1, in that step.
//! 4. **Queue.** Under a turn of one version, six documents' reads end at
//!    once, and while three or more of them wait Queued one `DEL` retires a
//!    held document past the cap: the rule frees a Queued version first.
//! 5. **Flush.** A nested and a flat document's reads held across `FLUSHDB`.
//! 6. **Expiry.** A held and an unheld document given a 1 ms deadline.
//! 7. **Writes.** Unheld overwrite, edit and delete.
//!
//! Each phase settles until the owner's account is empty; at the run's end
//! every cell's port reads its drained check. FB15's liveness, held
//! retirements, and FB16's, served steps, marked `Next`s and turns that
//! free, each at least one a seed, else `VACUOUS`; so is each phase's own
//! clause, the case its canaries read apart.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::os::fd::RawFd;
use std::rc::Rc;

use inf_alloc::BufferPool;
use inf_fabric::{Mesh, MeshConfig};
use inf_foundation::rng::{Entropy, SplitMix64};
use inf_foundation::time::{Clock, Nanos, VirtualClock};
use inf_foundation::{CellId, hash64};
use inf_runtime::{CellLoop, LoopConfig};
use inf_server::{
    ExecOrigin, ExecScope, NodeInfo, PlaneObserver, RetainedStep, ServerPlane, StdSegmentFs,
    StreamEvent,
};
use inf_store::limits::REPLY_RETAINED_CHARGE_BYTES_MIN;
use inf_store::{FreedBody, KeyspaceSeed, RetainedEffect, RetainedRead, SlotRouter, StoreConfig};

use crate::driver::Violations;
use crate::harness::retained::adapter::Port;
use crate::harness::retained::oracle::Letter;
use crate::net::{CellNet, Plant, SimDriver, listener_fd};
use crate::resp::reply_len;

const CELLS: u16 = 2;
const STEP_NS: u64 = 50_000;
const RECV_BUFFER_BYTES: usize = 64 << 10;
const RECV_BUFFERS: usize = 64;
/// The log's bound: effects one step may push, passed at arming.
const RETAINED_EFFECTS_PER_STEP_MAX: usize = 16_384;
/// The scenario holds at most this many keys a cell, so no step
/// retires more than the bound's arithmetic allows.
const KEYS_PER_CELL_MAX: usize = 1_024;
/// K39's cap and documents.
const K39_CAP_BYTES: u64 = 1 << 20;
const K39_DOCS: usize = 6;
const K39_DOC_BYTES: usize = 256 << 10;
/// OQ-4's turn leg.
const TURN_COUNT: u64 = 4;
/// The floor phase: its cap, 16 least charges; its small documents, each a
/// string of control characters stored in 11,000 B, under the least
/// charge, and sent escaped in 66,002 B, over one chunk; its large one.
const FLOOR_CAP_BYTES: u64 = 256 << 10;
const FLOOR_SMALL_DOCS: usize = 23;
const FLOOR_SMALL_CHARS: usize = 11_000;
const FLOOR_LARGE_BYTES: usize = 140_000;
/// The stores phase's documents in database 0.
const STORES_DOCS: usize = 4;
/// The queue phase: eight documents of two chunks, under the cap together,
/// whose readers reset; the held document the `DEL` retires, past the cap
/// beside them.
const QUEUE_DOCS: usize = 8;
const QUEUE_DOC_BYTES: usize = 120_000;
const QUEUE_HELD_BYTES: usize = 300_000;
const PHASE_STEPS_MAX: u64 = 200_000;

type Plane = ServerPlane<Tap, StdSegmentFs>;

/// What the run reached: the liveness counters and K39's readings.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Reached {
    pub held_retirements: u64,
    pub served: u64,
    pub asked: u64,
    pub turns_freeing: u64,
    pub k39_frees: u64,
    pub k39_high_water: u64,
    pub k39_bound: u64,
    /// The floor phase's large retirement: its frees and its bound.
    pub floor_frees: u64,
    pub floor_bound: u64,
    /// The stores phase's frees in another store than the `DEL`'s.
    pub cross_store_frees: u64,
    /// The queue phase's `DEL`: its cap frees, and the Queued count before.
    pub queue_cap_frees: u64,
    pub queue_waiting: u32,
    /// The flat and nested reads held when `FLUSHDB` was sent.
    pub flush_held_reads: u32,
    pub log_high_water: u64,
    pub engaged: BTreeMap<String, i64>,
}

#[derive(Debug)]
pub struct ReplyRetainedReport {
    pub violations: Violations,
    pub reached: Reached,
    pub scheduler_steps: u64,
    pub trace_hash: u64,
    pub state_hash: u64,
}

impl ReplyRetainedReport {
    #[must_use]
    pub fn ok(&self) -> bool {
        self.violations.is_empty()
    }
}

/// The observer's state: the port, the streams begun a cell, the counters.
#[derive(Default)]
struct Seen {
    port: Port,
    begun: [u64; CELLS as usize],
    /// The batches that dropped a store, a cell: a flush's step there.
    dropped: [u64; CELLS as usize],
    /// The `Cancel` steps' batches, a cell.
    cancels: [u64; CELLS as usize],
    /// The Queued count the cell's last drain read.
    queued: [u32; CELLS as usize],
    reached: Reached,
    /// The owner's command batches while a watched command is in flight.
    watch: Option<Watch>,
}

/// What a watched command's batches did: versions freed, the unheld ones
/// among them its own retirements freed inline, frees in a store other than
/// database 0, the largest charge a held retirement took, and the Queued
/// count the drain before its first batch read.
#[derive(Clone, Copy, Debug, Default)]
struct Watch {
    frees: u64,
    inline: u64,
    foreign: u64,
    charge: u64,
    queued_before: Option<u32>,
}

impl Watch {
    /// The cap rule's frees: every free but the retirements' own.
    fn cap_frees(self) -> u64 {
        self.frees.saturating_sub(self.inline)
    }
}

#[derive(Clone)]
struct Tap(Rc<RefCell<Seen>>);

impl PlaneObserver for Tap {
    fn on_execute(
        &mut self,
        _: CellId,
        _: ExecOrigin,
        _: ExecScope,
        _: &[&[u8]],
        _: &[u8],
        _: Nanos,
    ) {
    }

    fn on_stream(&mut self, cell: CellId, event: StreamEvent<'_>) {
        if let StreamEvent::Begin { .. } = event {
            self.0.borrow_mut().begun[usize::from(cell.0)] += 1;
        }
    }

    fn on_retained(
        &mut self,
        cell: CellId,
        step: RetainedStep,
        batch: &[RetainedEffect],
        read: &RetainedRead,
    ) {
        let mut seen = self.0.borrow_mut();
        seen.port.on_retained(cell, step, batch, read);
        let has = |f: fn(&RetainedEffect) -> bool| batch.iter().any(f);
        let at = usize::from(cell.0);
        seen.dropped[at] += u64::from(has(|e| matches!(e, RetainedEffect::StoreDropped { .. })));
        seen.cancels[at] += u64::from(step == RetainedStep::Cancel);
        let queued_before = seen.queued[at];
        seen.queued[at] = read.queued;
        let reached = &mut seen.reached;
        reached.held_retirements +=
            u64::from(has(|e| matches!(e, RetainedEffect::Retired { held: true, .. })));
        reached.served += u64::from(
            step == RetainedStep::Pull && has(|e| matches!(e, RetainedEffect::Pulled { .. })),
        );
        reached.asked += u64::from(
            step == RetainedStep::Ask && has(|e| matches!(e, RetainedEffect::Asked { .. })),
        );
        reached.turns_freeing += u64::from(
            step == RetainedStep::ReleaseTurn && has(|e| matches!(e, RetainedEffect::Freed { .. })),
        );
        reached.log_high_water = reached.log_high_water.max(read.log_high_water);
        if let Some(watch) = seen.watch.as_mut()
            && step == RetainedStep::Command
        {
            watch.queued_before.get_or_insert(queued_before);
            for effect in batch {
                match effect {
                    RetainedEffect::Retired { held: true, bytes, .. } => {
                        let charge = (*bytes).max(REPLY_RETAINED_CHARGE_BYTES_MIN);
                        watch.charge = watch.charge.max(charge);
                    }
                    RetainedEffect::Retired { held: false, .. } => watch.inline += 1,
                    RetainedEffect::Freed { body: FreedBody::Version(key), .. } => {
                        watch.frees += 1;
                        watch.foreign += u64::from(key.store != inf_store::Lent::Db(0));
                    }
                    RetainedEffect::Freed { body: FreedBody::Own(_), .. }
                    | RetainedEffect::Edited { .. }
                    | RetainedEffect::StoreDropped { .. }
                    | RetainedEffect::Opened { .. }
                    | RetainedEffect::Refused { .. }
                    | RetainedEffect::Captured { .. }
                    | RetainedEffect::OwnCharged { .. }
                    | RetainedEffect::Returned { .. }
                    | RetainedEffect::Revoked { .. }
                    | RetainedEffect::Ended { .. }
                    | RetainedEffect::Asked { .. }
                    | RetainedEffect::Pulled { .. } => {}
                }
            }
        }
    }
}

struct Cell {
    reactor: CellLoop<SimDriver, Rc<VirtualClock>>,
    plane: Plane,
    net: Rc<RefCell<CellNet>>,
}

struct Client {
    cell: usize,
    fd: RawFd,
    rx: Vec<u8>,
    owed: usize,
    received: usize,
}

struct Run {
    cells: Vec<Cell>,
    clock: Rc<VirtualClock>,
    tap: Rc<RefCell<Seen>>,
    step: u64,
    trace: u64,
    clients: Vec<Client>,
    violations: Violations,
    owner: usize,
    keys: usize,
}

fn cell_id(cell: usize) -> CellId {
    CellId(u16::try_from(cell).expect("a u16 cell"))
}

fn wire(argv: &[&[u8]]) -> Vec<u8> {
    let mut out = format!("*{}\r\n", argv.len()).into_bytes();
    for arg in argv {
        out.extend_from_slice(format!("${}\r\n", arg.len()).as_bytes());
        out.extend_from_slice(arg);
        out.extend_from_slice(b"\r\n");
    }
    out
}

/// A hash tag the owner holds: every key under it is the owner's.
fn tag_of(owner: usize) -> String {
    let router = SlotRouter::new_contiguous(CELLS);
    (0u32..)
        .map(|n| format!("{{rr{n}}}"))
        .find(|tag| router.cell_of(SlotRouter::slot_of(tag.as_bytes())) == cell_id(owner))
        .expect("a tag")
}

/// A JSON document of about `bytes`: a string, or nested one level.
fn doc(bytes: usize, nested: bool) -> Vec<u8> {
    let body = "a".repeat(bytes);
    if nested { format!("{{\"n\":{{\"m\":\"{body}\"}}}}") } else { format!("\"{body}\"") }
        .into_bytes()
}

fn boot(seed: u64, tap: &Rc<RefCell<Seen>>) -> Run {
    let clock = Rc::new(VirtualClock::default());
    clock.advance(Nanos(1));
    let mut rng = SplitMix64::new(seed ^ 0x2E7A_0000);
    let owner = usize::try_from(rng.next_u64() % u64::from(CELLS)).expect("a cell");
    let cells = Mesh::new(CELLS, MeshConfig::default()).into_iter().enumerate();
    let built = cells.map(|(index, fabric)| {
        let cell = u16::try_from(index).expect("a u16 cell");
        let net = CellNet::new(cell, seed, Plant::None);
        net.borrow_mut().deliver_whole();
        let (node, admission) = NodeInfo::try_default().expect("fixture cache allocation");
        let node = Rc::new(node);
        node.rng_state.set(seed ^ (0x2E7A_0000 + u64::from(cell)));
        let (plane, serve_mark, timers, executor) = Plane::new(
            CellId(cell),
            CELLS,
            listener_fd(cell),
            KeyspaceSeed::Uncataloged { cfg: StoreConfig::default(), specs: Vec::new() },
            fabric,
            node,
            admission,
            Tap(Rc::clone(tap)),
            false,
        )
        .unwrap_or_else(|refused| panic!("cell {cell}'s assembly refused: {refused}"));
        plane.arm_retained_for_sim(RETAINED_EFFECTS_PER_STEP_MAX);
        if index == owner {
            plane.set_reply_retained_cap_for_sim(K39_CAP_BYTES);
            plane.set_reply_turn_for_sim(TURN_COUNT);
        }
        let reactor = CellLoop::new(
            SimDriver::new(Rc::clone(&net)),
            Rc::clone(&clock),
            BufferPool::new(RECV_BUFFERS, RECV_BUFFER_BYTES),
            LoopConfig { spin_iters: 4, ..LoopConfig::default() },
            serve_mark,
            timers,
            executor,
        );
        Cell { reactor, plane, net }
    });
    Run {
        cells: built.collect(),
        clock,
        tap: Rc::clone(tap),
        step: 0,
        trace: 0,
        clients: Vec::new(),
        violations: Violations::new(),
        owner,
        keys: 0,
    }
}

impl Run {
    fn other(&self) -> usize {
        1 - self.owner
    }

    /// One scheduler step: every cell but `held` runs an iteration, then
    /// every client reads.
    fn step(&mut self, held: Option<usize>) {
        self.step += 1;
        for (index, cell) in self.cells.iter_mut().enumerate() {
            if held != Some(index) {
                cell.reactor.run_iteration(&mut cell.plane).expect("sim iteration");
            }
        }
        self.clock.advance(Nanos(STEP_NS));
        for (index, client) in self.clients.iter_mut().enumerate() {
            let bytes = self.cells[client.cell].net.borrow_mut().client_recv(client.fd);
            client.rx.extend_from_slice(&bytes);
            while let Some(length) = reply_len(&client.rx) {
                let folded =
                    [self.step, index as u64, length as u64, hash64(&client.rx[..length], 7)];
                let folded: Vec<u8> = folded.iter().flat_map(|w| w.to_le_bytes()).collect();
                self.trace = hash64(&folded, self.trace);
                client.received += 1;
                client.rx.drain(..length);
            }
        }
    }

    fn connect(&mut self, cell: usize) -> usize {
        let fd = self.cells[cell].net.borrow_mut().connect();
        self.clients.push(Client { cell, fd, rx: Vec::new(), owed: 0, received: 0 });
        (0..16).for_each(|_| self.step(None));
        self.clients.len() - 1
    }

    /// Sends one command, its keys named once each (asserted), each key's
    /// op in the port's ledger.
    fn send(&mut self, client: usize, argv: &[&[u8]], keys: &[&[u8]], op: &'static str) {
        let mut sorted = keys.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), keys.len(), "no command names a key twice");
        let plane = &self.cells[self.owner].plane;
        for key in keys {
            // Every store of the cell hashes with the one hasher its config
            // names, so database 0's hash is the key's in any database.
            let hash = plane.key_hash_for_sim(0, key).expect("database 0 is built");
            self.tap.borrow_mut().port.ledger.insert(hash, op);
        }
        let Client { cell, fd, owed, .. } = &mut self.clients[client];
        *owed += 1;
        self.cells[*cell].net.borrow_mut().client_send(*fd, &wire(argv));
    }

    /// Steps until `done`, within the phase's bound; red past it.
    fn drive(&mut self, what: &str, held: Option<usize>, done: impl Fn(&Run) -> bool) -> bool {
        let start = self.step;
        while !done(self) {
            if self.step - start >= PHASE_STEPS_MAX {
                self.violations.push(format!("hang.{what}: not reached past the bound"));
                return false;
            }
            self.step(held);
        }
        true
    }

    fn replied(&self, client: usize) -> bool {
        let c = &self.clients[client];
        c.received >= c.owed
    }

    /// One command to its reply.
    fn command(&mut self, client: usize, argv: &[&[u8]], keys: &[&[u8]], op: &'static str) {
        self.keys += keys.len();
        assert!(self.keys <= KEYS_PER_CELL_MAX, "at most 1,024 keys a cell, the log's bound");
        self.send(client, argv, keys, op);
        self.drive("command", None, |run| run.replied(client));
    }

    fn read(&self, cell: usize) -> RetainedRead {
        self.cells[cell].plane.reply_retained_for_sim()
    }

    /// Steps until the owner's account is empty: no hold, nothing charged.
    fn settle(&mut self, what: &str) {
        let owner = self.owner;
        self.drive(what, None, |run| {
            let read = run.read(owner);
            read.charge_bytes == 0 && read.holds_live == 0 && read.queued == 0 && read.held == 0
        });
    }

    /// `keys.len()` remote reads of `keys` from fresh consumers in one
    /// step, all in database 0; the consumer is held from the step their
    /// opens are begun.
    fn hold_reads(&mut self, keys: &[Vec<u8>]) -> Option<Vec<usize>> {
        let keys: Vec<(&[u8], &[u8])> = keys.iter().map(|key| (&b"0"[..], &key[..])).collect();
        self.hold_reads_in(&keys)
    }

    /// [`Run::hold_reads`] of `(database, key)` pairs: each consumer selects
    /// its database first, then every read is sent in one step. The
    /// readers, once every open is begun.
    fn hold_reads_in(&mut self, keys: &[(&[u8], &[u8])]) -> Option<Vec<usize>> {
        let other = self.other();
        let readers: Vec<usize> = keys.iter().map(|_| self.connect(other)).collect();
        for (reader, (db, _)) in readers.iter().zip(keys) {
            if *db != b"0" {
                self.select(*reader, db, None);
            }
        }
        let begun = self.tap.borrow().begun[self.owner];
        for (reader, (_, key)) in readers.iter().zip(keys) {
            self.send(*reader, &[b"JSON.GET", key], &[key], "read");
        }
        let owner = self.owner;
        let want = begun + keys.len() as u64;
        let opened = self.drive("open", None, |run| run.tap.borrow().begun[owner] >= want);
        opened.then_some(readers)
    }

    /// The owner's command `argv`, the consumer held, to its reply.
    fn under_hold(&mut self, client: usize, argv: &[&[u8]], keys: &[&[u8]], op: &'static str) {
        let other = self.other();
        self.send(client, argv, keys, op);
        self.drive("held-command", Some(other), |run| run.replied(client));
    }

    /// `SELECT db` on `client`'s connection, to its reply, `held` held.
    fn select(&mut self, client: usize, db: &[u8], held: Option<usize>) {
        self.send(client, &[b"SELECT", db], &[], "select");
        self.drive("select", held, |run| run.replied(client));
    }

    /// One owner `DEL` to its reply, `held` held, its batches watched.
    fn watched(
        &mut self,
        client: usize,
        argv: &[&[u8]],
        keys: &[&[u8]],
        held: Option<usize>,
    ) -> Watch {
        self.tap.borrow_mut().watch = Some(Watch::default());
        self.send(client, argv, keys, "delete");
        self.drive("watched", held, |run| run.replied(client));
        self.tap.borrow_mut().watch.take().unwrap_or_default()
    }

    /// Resets `readers`, the owner held until the consumer has closed every
    /// one and sent their cancels.
    fn reset_readers(&mut self, readers: &[usize]) -> bool {
        let (owner, other) = (self.owner, self.other());
        for reader in readers {
            let Client { cell, fd, .. } = self.clients[*reader];
            self.cells[cell].net.borrow_mut().client_reset(fd);
        }
        let fds: Vec<RawFd> = readers.iter().map(|reader| self.clients[*reader].fd).collect();
        let closed = |run: &Run| fds.iter().all(|fd| run.cells[other].net.borrow().closed(*fd));
        // One step more: the closing iteration's FABRIC-OUT sends the cancels.
        self.drive("reset", Some(owner), closed) && {
            self.step(Some(owner));
            true
        }
    }

    /// The owner's cap and turn, set while its account is empty.
    fn owner_limits(&mut self, cap_bytes: u64, turn: u64) {
        let plane = &self.cells[self.owner].plane;
        plane.set_reply_retained_cap_for_sim(cap_bytes);
        plane.set_reply_turn_for_sim(turn);
    }
}

/// A `DEL` of `keys`, its argv and the keys it names.
fn del_of(keys: &[Vec<u8>]) -> (Vec<&[u8]>, Vec<&[u8]>) {
    let named: Vec<&[u8]> = keys.iter().map(Vec::as_slice).collect();
    let mut argv: Vec<&[u8]> = vec![b"DEL"];
    argv.extend(&named);
    (argv, named)
}

/// K39: one `DEL` of six held documents over a 1 MiB cap.
fn k39(run: &mut Run, writer: usize, tag: &str) {
    let keys: Vec<Vec<u8>> = (0..K39_DOCS).map(|i| format!("{tag}:k39:{i}").into_bytes()).collect();
    let body = doc(K39_DOC_BYTES, false);
    for key in &keys {
        run.command(writer, &[b"JSON.SET", key, b"$", &body], &[key], "overwrite");
    }
    if run.hold_reads(&keys).is_none() {
        return;
    }
    let (argv, named) = del_of(&keys);
    let other = run.other();
    let watch = run.watched(writer, &argv, &named, Some(other));
    let frees = watch.cap_frees();
    let high = run.read(run.owner).high_water_bytes;
    let bound = K39_CAP_BYTES + watch.charge;
    {
        let reached = &mut run.tap.borrow_mut().reached;
        (reached.k39_frees, reached.k39_high_water, reached.k39_bound) = (frees, high, bound);
    }
    if high > bound {
        run.violations.push(format!(
            "retained.bound: K39's high water {high} B past the cap and the largest charge \
             {bound} B"
        ));
    }
    run.settle("k39");
}

/// Small held versions under a lowered cap: their bodies under the least
/// charge, each charged it, so the cap holds 16; a larger retirement then
/// frees at its bound, ⌈its charge ÷ the least charge⌉, and no more.
fn floor(run: &mut Run, writer: usize, tag: &str) {
    run.owner_limits(FLOOR_CAP_BYTES, TURN_COUNT);
    let small: Vec<Vec<u8>> =
        (0..FLOOR_SMALL_DOCS).map(|i| format!("{tag}:floor:{i}").into_bytes()).collect();
    let large = format!("{tag}:floor:large").into_bytes();
    let body = format!("\"{}\"", "\\u0001".repeat(FLOOR_SMALL_CHARS)).into_bytes();
    for key in &small {
        run.command(writer, &[b"JSON.SET", key, b"$", &body], &[key], "overwrite");
    }
    let body = doc(FLOOR_LARGE_BYTES, false);
    run.command(writer, &[b"JSON.SET", &large, b"$", &body], &[&large], "overwrite");
    let mut keys = small.clone();
    keys.push(large.clone());
    if run.hold_reads(&keys).is_some() {
        let other = run.other();
        let (argv, named) = del_of(&small);
        run.under_hold(writer, &argv, &named, "delete");
        let watch = run.watched(writer, &[b"DEL", &large], &[&large], Some(other));
        let bound = watch.charge.div_ceil(REPLY_RETAINED_CHARGE_BYTES_MIN);
        let reached = &mut run.tap.borrow_mut().reached;
        (reached.floor_frees, reached.floor_bound) = (watch.cap_frees(), bound);
    }
    run.settle("floor");
    run.owner_limits(K39_CAP_BYTES, TURN_COUNT);
}

/// A cap rule's victim in another store: one read of a database 1 document
/// and four of database 0, opened in one step, so stamped alike; database
/// 1's is retired first, so it is the least fresh Held version when
/// database 0's `DEL` passes the cap, and the rule frees it in its store.
fn stores(run: &mut Run, writer: usize, tag: &str) {
    let other_db = format!("{tag}:db1").into_bytes();
    let keys: Vec<Vec<u8>> =
        (0..STORES_DOCS).map(|i| format!("{tag}:db0:{i}").into_bytes()).collect();
    let body = doc(K39_DOC_BYTES, false);
    run.select(writer, b"1", None);
    run.command(writer, &[b"JSON.SET", &other_db, b"$", &body], &[&other_db], "overwrite");
    run.select(writer, b"0", None);
    for key in &keys {
        run.command(writer, &[b"JSON.SET", key, b"$", &body], &[key], "overwrite");
    }
    let mut reads: Vec<(&[u8], &[u8])> = vec![(b"1", &other_db)];
    reads.extend(keys.iter().map(|key| (&b"0"[..], key.as_slice())));
    if run.hold_reads_in(&reads).is_some() {
        let other = run.other();
        run.select(writer, b"1", Some(other));
        run.under_hold(writer, &[b"DEL", &other_db], &[&other_db], "delete");
        run.select(writer, b"0", Some(other));
        let (argv, named) = del_of(&keys);
        let watch = run.watched(writer, &argv, &named, Some(other));
        run.tap.borrow_mut().reached.cross_store_frees = watch.foreign;
    }
    run.settle("stores");
}

/// The cap rule meets a Queued version: eight held documents are retired
/// and their readers reset, the owner paused until every cancel is sent.
/// The owner applies one cancel an iteration, its version Queued until that
/// iteration's MAINTAIN turn; the `DEL` of a ninth held document, sent
/// before the owner resumes, executes after its first FABRIC-IN pass and
/// passes the cap: the rule frees the Queued version before any Held.
fn queue(run: &mut Run, writer: usize, tag: &str) {
    let queued: Vec<Vec<u8>> =
        (0..QUEUE_DOCS).map(|i| format!("{tag}:queue:{i}").into_bytes()).collect();
    let held = format!("{tag}:queue:held").into_bytes();
    let body = doc(QUEUE_DOC_BYTES, false);
    for key in &queued {
        run.command(writer, &[b"JSON.SET", key, b"$", &body], &[key], "overwrite");
    }
    let body = doc(QUEUE_HELD_BYTES, false);
    run.command(writer, &[b"JSON.SET", &held, b"$", &body], &[&held], "overwrite");
    let mut keys = queued.clone();
    keys.push(held.clone());
    if let Some(readers) = run.hold_reads(&keys) {
        let (argv, named) = del_of(&queued);
        run.under_hold(writer, &argv, &named, "delete");
        if run.reset_readers(&readers[..QUEUE_DOCS]) {
            let watch = run.watched(writer, &[b"DEL", &held], &[&held], None);
            let waiting = watch.queued_before.unwrap_or(0);
            let reached = &mut run.tap.borrow_mut().reached;
            (reached.queue_cap_frees, reached.queue_waiting) = (watch.cap_frees(), waiting);
        }
    }
    run.settle("queue");
}

/// A nested and a flat document's reads held across their store's flush:
/// the nested one owns bytes the flush frees, the flat one owns none and
/// learns the flush at its pull by the store's instance.
fn flush(run: &mut Run, writer: usize, tag: &str) {
    let nested = format!("{tag}:flush:nested").into_bytes();
    let flat = format!("{tag}:flush:flat").into_bytes();
    for (key, nest) in [(&nested, true), (&flat, false)] {
        let body = doc(K39_DOC_BYTES, nest);
        run.command(writer, &[b"JSON.SET", key, b"$", &body], &[key], "overwrite");
    }
    if run.hold_reads(&[nested, flat]).is_some() {
        // `FLUSHDB` is every cell's, the consumer's too: it is held until
        // the owner's flush step, then both run to the reply.
        let (owner, other) = (run.owner, run.other());
        run.tap.borrow_mut().reached.flush_held_reads = run.read(owner).holds_live;
        let dropped = run.tap.borrow().dropped[owner];
        run.send(writer, &[b"FLUSHDB"], &[], "flush");
        run.drive("flush", Some(other), |run| run.tap.borrow().dropped[owner] > dropped);
        run.drive("flush-reply", None, |run| run.replied(writer));
    }
    run.settle("flush");
}

/// A held and an unheld document past a 1 ms deadline.
fn expiry(run: &mut Run, writer: usize, tag: &str) {
    let held = format!("{tag}:exp:held").into_bytes();
    let unheld = format!("{tag}:exp:unheld").into_bytes();
    let body = doc(K39_DOC_BYTES, false);
    for key in [&held, &unheld] {
        run.command(writer, &[b"JSON.SET", key, b"$", &body], &[key], "overwrite");
    }
    if run.hold_reads(std::slice::from_ref(&held)).is_some() {
        for key in [&held, &unheld] {
            let deadline = run.clock.now().0 / 1_000_000 + 1;
            let hash = run.cells[run.owner].plane.key_hash_for_sim(0, key).expect("database 0");
            run.tap.borrow_mut().port.deadlines.insert(hash, deadline);
            run.under_hold(writer, &[b"PEXPIRE", key, b"1"], &[key], "expire");
        }
        let owner = run.owner;
        let other = run.other();
        run.drive("expiry", Some(other), |run| run.read(owner).expired_keys >= 2);
    }
    run.settle("expiry");
}

/// Unheld overwrite, edit and delete.
fn writes(run: &mut Run, writer: usize, tag: &str) {
    let key = format!("{tag}:w").into_bytes();
    run.command(writer, &[b"JSON.SET", &key, b"$", b"{\"a\":1}"], &[&key], "overwrite");
    run.command(writer, &[b"JSON.SET", &key, b"$", b"{\"a\":2}"], &[&key], "overwrite");
    run.command(writer, &[b"JSON.SET", &key, b"$.a", b"3"], &[&key], "edit");
    run.command(writer, &[b"DEL", &key], &[&key], "delete");
    run.settle("writes");
}

impl Run {
    fn take_port_violations(&mut self) {
        for (letter, text) in self.tap.borrow_mut().port.violations.drain(..) {
            push_property(&mut self.violations, letter, format!("retained: {text}"));
        }
    }

    fn vacuous(&mut self) {
        if !self.violations.is_empty() {
            return;
        }
        let reached = self.tap.borrow().reached.clone();
        let floor_at_bound = reached.floor_frees >= 2 && reached.floor_frees == reached.floor_bound;
        let queue_cap = reached.queue_cap_frees > 0 && reached.queue_waiting > 0;
        for (clause, engaged) in [
            ("k39-cap-frees-twice", reached.k39_frees >= 2),
            ("floor-frees-at-bound", floor_at_bound),
            ("cross-store-free", reached.cross_store_frees > 0),
            ("queue-cap-frees-queued", queue_cap),
            ("flush-held-reads", reached.flush_held_reads >= 2),
            ("held-retirement", reached.held_retirements > 0),
            ("served", reached.served > 0),
            ("next-marked", reached.asked > 0),
            ("turn-frees", reached.turns_freeing > 0),
        ] {
            if !engaged {
                let text = format!("VACUOUS reply-retained: {clause} — reached by no step");
                self.violations.push(text);
            }
        }
    }
}

#[must_use]
pub fn run_reply_retained_scenario(seed: u64) -> ReplyRetainedReport {
    let tap = Rc::new(RefCell::new(Seen::default()));
    let mut run = boot(seed, &tap);
    let tag = tag_of(run.owner);
    let writer = run.connect(run.owner);
    k39(&mut run, writer, &tag);
    run.take_port_violations();
    for phase in [floor, stores, queue, flush, expiry, writes] {
        if run.violations.is_empty() {
            phase(&mut run, writer, &tag);
            run.take_port_violations();
        }
    }
    for cell in 0..run.cells.len() {
        let read = run.read(cell);
        tap.borrow_mut().port.drained(cell_id(cell), &read);
    }
    let mut seen = tap.borrow_mut();
    for (letter, text) in seen.port.violations.drain(..) {
        push_property(&mut run.violations, letter, format!("retained: {text}"));
    }
    seen.reached.engaged = seen.port.engaged();
    drop(seen);
    run.vacuous();
    let reached = tap.borrow().reached.clone();
    let state = format!("{reached:?} {} {}", run.step, run.owner);
    ReplyRetainedReport {
        trace_hash: run.trace,
        state_hash: hash64(state.as_bytes(), 0x2E7A),
        violations: run.violations,
        reached,
        scheduler_steps: run.step,
    }
}

/// A port violation under its property's own check: a run prints each
/// check's first line whatever came before it, so each push here is its
/// own line of source, one a property, and a property broken after another
/// is still printed.
fn push_property(violations: &mut Violations, letter: Letter, text: String) {
    match letter {
        Letter::B => violations.push(text),
        Letter::F => violations.push(text),
        Letter::H => violations.push(text),
        Letter::L => violations.push(text),
        Letter::M => violations.push(text),
        Letter::O => violations.push(text),
        Letter::P => violations.push(text),
        Letter::R => violations.push(text),
        Letter::T => violations.push(text),
        Letter::V => violations.push(text),
        Letter::W => violations.push(text),
        Letter::X => violations.push(text),
    }
}
