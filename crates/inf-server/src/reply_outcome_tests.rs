//! A reply's outcome is read from the reply, never from its first byte
//! (ADR-0190). Each test drives a real program on cell 0 of a two-cell
//! fabric; the peer answers through its own drain and staging, so the
//! outcome crosses the fabric exactly as a node carries it, and the test
//! reads what the client would receive.

use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use inf_fabric::{Mesh, MeshConfig};
use inf_foundation::KeySlot;
use inf_foundation::fault::FaultSpec;
use inf_store::{
    AddrClass, InstanceIssuer, LogicalAddr, NsSpec, ShadowProbe, ShadowVerdict, StoreConfig,
    TierSpec, TieredTable,
};

use crate::fault::SHADOW_TWIN_READ_FAIL;

use super::conn::Wants;
use super::dispatch::{Dispatched, Settled, dispatch_scatter, program_mset, settle_reply};
#[cfg(feature = "doc")]
use super::json_gather::{GatherTarget, json_gather, test_support};
use super::publish::program_pubsub;
use super::scatter::read_array_leg;
use super::scatter::{PROGRAM_REPLY_MALFORMED, read_scan_leg};
#[cfg(feature = "doc")]
use super::split::{OwnerSplit, split_by_owner};
use super::*;

/// The reply a test's slot settled into.
trait SettledReply {
    fn reply(self) -> OwnedReply;
}

impl SettledReply for Settled {
    fn reply(self) -> OwnedReply {
        let Settled::Reply(reply) = self else { panic!("a reply slot settled into no reply") };
        reply
    }
}

/// A connection task's gate units.
const GATE_UNITS: u32 = crate::limits::GATE_UNITS_PER_CONN_TASK;

/// The client-side key every settled reply is written for (no connection
/// is live: a publish stash lookup finds none).
const KEY: ConnKey = ConnKey { slot: 0, generation: 0 };
const ORIGIN: ExecOrigin = ExecOrigin::Conn(0, 0);

/// Receivers for `legs` legs, promised by no account.
fn receivers(legs: u32) -> LegReceivers {
    ReplyGrant::unlinked(Wants::legs(legs)).legs()
}

struct Cells {
    planes: Vec<ServerPlane<NoopObserver>>,
    /// Per cell, in cell order: the applies its ns-apply pumps took, which
    /// a row that claims a pump arm reads as its engagement.
    pumped: Vec<Cell<usize>>,
}

impl Cells {
    fn new() -> Self {
        let planes: Vec<_> = Mesh::new(2, MeshConfig::default())
            .into_iter()
            .enumerate()
            .map(|(cell, fabric)| {
                let (fixture_node, admission) =
                    NodeInfo::try_default().expect("fixture cache allocation");
                let (plane, _serve_mark, _timer_set, _executor) = ServerPlane::new(
                    CellId(cell as u16),
                    2,
                    -1,
                    KeyspaceSeed::Uncataloged { cfg: StoreConfig::default(), specs: Vec::new() },
                    fabric,
                    Rc::new(fixture_node),
                    admission,
                    NoopObserver,
                    false,
                )
                .expect("the server's timer owners fit their cap");
                plane
            })
            .collect();
        let pumped = planes.iter().map(|_| Cell::new(0)).collect();
        Cells { planes, pumped }
    }

    fn origin(&self) -> &Rc<Shared<NoopObserver, StdSegmentFs>> {
        &self.planes[0].shared
    }

    /// A key cell `owner` owns.
    fn key_on(&self, owner: u16) -> Vec<u8> {
        (0..1000)
            .map(|n| format!("reply:{n}").into_bytes())
            .find(|k| self.origin().router.cell_of(SlotRouter::slot_of(k)) == CellId(owner))
            .expect("both owners reachable")
    }

    /// `argv` executed on `cell`'s own store, as a program's local leg.
    fn local(&self, cell: usize, argv: &[&[u8]]) -> Vec<u8> {
        run_local(&self.planes[cell].shared, ORIGIN, Protocol::Resp2, 0, 0, argv).into_bytes()
    }

    /// Polls `program` to completion; between polls every cell drains its
    /// fabric through the plane's own drain, unless `answer` answers an op
    /// itself (a peer completing a leg with a chosen outcome), and wakes
    /// the ns-apply pumps whose origins wait, as the cell loop does.
    fn drive<T>(
        &self,
        program: impl Future<Output = T>,
        mut answer: impl FnMut(&[&[u8]]) -> Option<Outcome<'static>>,
    ) -> T {
        let mut program = pin!(program);
        let mut cx = Context::from_waker(Waker::noop());
        for _ in 0..32 {
            if let Poll::Ready(reply) = program.as_mut().poll(&mut cx) {
                return reply;
            }
            for plane in &self.planes {
                plane.shared.fabric.borrow_mut().flush();
            }
            for (plane, pumped) in self.planes.iter().zip(&self.pumped) {
                drain(&plane.shared, &mut answer);
                pumped.set(pumped.get() + wake_ns_pumps(&plane.shared));
            }
        }
        panic!("the program exceeded its bounded legs");
    }
}

/// The cell loop's wake of each origin's ns-apply pump after a FABRIC-IN
/// pass, where a tiered apply waits in its origin's FIFO. The harness runs
/// no executor, so a pump's one poll must drain its queue and park: no leg
/// here suspends, since no cold read reaches a device. Returns the applies
/// the woken pumps took: a pump that parked took its whole queue.
fn wake_ns_pumps(shared: &Rc<Shared<NoopObserver, StdSegmentFs>>) -> usize {
    let (origins, applies) = {
        let queues = shared.ns_applies.borrow();
        let origins: Vec<u16> = queues.origins_waiting().map(|origin| origin.0).collect();
        let applies: usize = origins.iter().map(|&origin| queues.len_for(CellId(origin))).sum();
        (origins, applies)
    };
    let mut cx = Context::from_waker(Waker::noop());
    for origin in origins {
        shared.ns_pumps.borrow_mut()[usize::from(origin)] = PumpState::Runs;
        let pump = pin!(ns_apply_pump(Rc::clone(shared), origin));
        assert!(pump.poll(&mut cx).is_pending(), "the ns-apply pump never ends");
        assert_eq!(
            shared.ns_pumps.borrow()[usize::from(origin)],
            PumpState::Idle,
            "the ns-apply pump suspended before its queue drained: no device here"
        );
    }
    applies
}

/// One FABRIC-IN pass of `shared`, then its staged replies shipped.
fn drain(
    shared: &Shared<NoopObserver, StdSegmentFs>,
    answer: &mut impl FnMut(&[&[u8]]) -> Option<Outcome<'static>>,
) {
    let (mut scratch, mut staged, mut orphans) = (ReplyStream::new(Vec::new()), Vec::new(), 0u64);
    let mut answered = Vec::new();
    let now = shared.now.get();
    shared.fabric.borrow_mut().drain(64, |from, op, _| {
        if let Op::Apply { token, args, .. } = &op
            && let Some(outcome) = answer(&args.iter().collect::<Vec<_>>())
        {
            answered.push((from, *token, outcome));
            return;
        }
        handle_fabric_op(shared, now, from, op, &mut scratch, &mut staged, &mut orphans);
    });
    assert!(
        !shared.gated.waits() && !shared.owner_pubs.borrow().waits(),
        "no durable or publish leg in these rows"
    );
    // The cell loop's own shipping of each staged reply (the tag from the
    // reply's outcome).
    let mut fabric = shared.fabric.borrow_mut();
    for (to, token, reply) in staged {
        fabric.reply(to, token, &staged_outcome(scratch.as_bytes(), &reply));
    }
    for (to, token, outcome) in answered {
        fabric.reply(to, token, &outcome);
    }
    fabric.flush();
}

fn no_answer(_: &[&[u8]]) -> Option<Outcome<'static>> {
    None
}

/// A peer's error in RESP3's second encoding (`!`): a leg that reads its
/// outcome from the first byte takes it for a success.
const BLOB: &[u8] = b"!5\r\nERR x\r\n";

/// An error as this build's writer encodes it, so a row reads the same
/// under the blob-error plant as on the plain build.
fn written_error(text: &str) -> Vec<u8> {
    let mut reply = OpenReply::new(Vec::new());
    RespWriter::new(reply.reply(), Protocol::Resp2).error(text);
    reply.finish().into_bytes()
}

/// Under `inf_canary_resp3_blob_error` the peer's error is written in the
/// second encoding; a row whose peer wrote no such error proves nothing.
fn engaged(peer_error: &[u8]) {
    if cfg!(inf_canary_resp3_blob_error) {
        assert_eq!(peer_error.first(), Some(&b'!'), "VACUOUS: the plant wrote no blob error");
    }
}

/// Puts `cell` under a one-byte budget that refuses every write.
fn refuse_writes(cells: &Cells, cell: usize) -> Vec<u8> {
    let budget: &[&[u8]] =
        &[b"CONFIG", b"SET", b"maxmemory", b"1", b"maxmemory-policy", b"noeviction"];
    assert_eq!(cells.local(cell, budget), b"+OK\r\n");
    let refusal = cells.local(cell, &[b"SET", b"probe", b"v"]);
    engaged(&refusal);
    refusal
}

/// A fan leg completed with a fabric refusal (`Err(code)`) is the fan's
/// failure: the fold answers the one refusal text, never `+OK`.
#[test]
fn reply_outcome_mset_refused_leg_is_not_ok() {
    let cells = Cells::new();
    let remote = cells.key_on(1);
    let shared = cells.origin();
    let argv: &[&[u8]] = &[b"MSET", &remote, b"v"];
    let reply = cells.drive(
        async {
            let units = shared.gate.borrow().units(GATE_UNITS).expect("a task's units");
            let proto = Protocol::Resp2;
            let legs = receivers(1);
            let pending = program_mset(shared, &units, ORIGIN, proto, 0, 0, argv, legs).await;
            settle_reply(shared, KEY, pending, &mut None).await.reply().into_bytes()
        },
        |args| (args[0] == b"SET").then_some(Outcome::Err(ErrCode::OutOfMemory)),
    );
    assert_eq!(reply, written_error(CROSS_CELL_EXECUTION_FAILED));
}

/// A remote pair the peer refuses: the client reads the peer's own error.
#[test]
fn reply_outcome_mset_remote_error_leg_is_the_reply() {
    let cells = Cells::new();
    let remote = cells.key_on(1);
    let refusal = refuse_writes(&cells, 1);
    let shared = cells.origin();
    let argv: &[&[u8]] = &[b"MSET", &remote, b"v"];
    let reply = cells.drive(
        async {
            let units = shared.gate.borrow().units(GATE_UNITS).expect("a task's units");
            let proto = Protocol::Resp2;
            let legs = receivers(1);
            let pending = program_mset(shared, &units, ORIGIN, proto, 0, 0, argv, legs).await;
            settle_reply(shared, KEY, pending, &mut None).await.reply().into_bytes()
        },
        no_answer,
    );
    assert_eq!(reply, refusal);
}

/// A counted leg that answers an error: the fold's reply is that error,
/// not the fail-closed internal one a non-count success leg earns.
#[test]
fn reply_outcome_dbsize_drain_error_is_the_reply() {
    let cells = Cells::new();
    let argv: &[&[u8]] = &[b"DBSIZE", b"extra"];
    let expected = cells.local(1, argv);
    engaged(&expected);
    let shared = cells.origin();
    let reply = cells.drive(
        async {
            let units = shared.gate.borrow().units(GATE_UNITS).expect("a task's units");
            let waiter = send_apply(
                shared,
                &units,
                CellId(1).into(),
                ApplyOrigin::Client,
                Protocol::Resp2,
                0,
                argv,
            )
            .await
            .expect("the leg is sent");
            let mut legs = CountedLegs::new(0, Protocol::Resp2, receivers(1));
            legs.push(waiter);
            let counted = PendingReply::Counted(legs);
            settle_reply(shared, KEY, counted, &mut None).await.reply().into_bytes()
        },
        no_answer,
    );
    assert_eq!(reply, expected);
}

/// The tiered namespace of the drain row, registered and materialized on
/// both cells, as the catalog is on every cell of a node.
const TIERED: NsId = NsId(16);

fn tiered_namespace(cells: &Cells) {
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    for plane in &cells.planes {
        let spec = NsSpec {
            id: TIERED,
            name: b"tiered".to_vec(),
            mode: NsMode::Durable,
            fsync: None,
            policy: None,
            maxmemory: None,
            tier: Some(TierSpec::for_budget(64 << 20)),
            path_entries_max: None,
        };
        plane.shared.store.borrow_mut().ns_create(spec, &census).expect("a fresh tiered namespace");
    }
}

/// ADR-0083 D1, ADR-0255 D1: an origin's flat durable apply waits behind the
/// one its pump holds. The pump has taken that one, so the queue is empty and
/// only the pump's flag says that it applies; a pump that is parked with
/// nothing queued diverts nothing.
#[test]
fn a_flat_apply_waits_behind_the_one_its_pump_holds() {
    let cells = Cells::new();
    let (origin, ns) = (CellId(1), TIERED);
    let shared = &cells.planes[0].shared;
    let census = inf_foundation::bounded::CapCensus::new(CellId(0)).0;
    let spec = NsSpec {
        id: ns,
        name: b"flat".to_vec(),
        mode: NsMode::Durable,
        fsync: Some(inf_store::FsyncClass::Everysec),
        policy: None,
        maxmemory: None,
        tier: None,
        path_entries_max: None,
    };
    shared.store.borrow_mut().ns_create(spec, &census).expect("a fresh flat namespace");
    shared.ns_pumps.borrow_mut()[1] = PumpState::Idle;
    assert!(
        !shared.diverts_to_pump((origin, LaneNumber::default()), ns),
        "a parked pump holds nothing"
    );
    shared.ns_pumps.borrow_mut()[1] = PumpState::Runs;
    assert!(shared.diverts_to_pump((origin, LaneNumber::default()), ns), "divert-passed-the-pump");
}

/// Makes `key`'s record cold in `shared`'s tiered table, then overwrites
/// it through the shadow path, the store's own sequence: the watermarks
/// are advanced past the record as a flush would advance them (no flush
/// runs and no tier file exists, and none is read: the fault point fires
/// first), and the write opens one ticket whose twin is unread. Returns
/// the ticket's hash and cold address with the twin's image, which
/// verifies the ticket as a twin read would.
fn open_unread_twin(
    shared: &Shared<NoopObserver, StdSegmentFs>,
    key: &[u8],
) -> (u64, LogicalAddr, Vec<u8>) {
    let mut store = shared.store.borrow_mut();
    let table = store.tiered_store_mut(TIERED).expect("materialized");
    table.set_shadow_enabled(true);
    let hash = table.hash_key(key);
    let cold = table.insert(key, b"v1", hash).expect("fits");
    let image = table.record_bytes(cold, table.record(cold).encoded_len).to_vec();
    let tail = table.space().tail();
    let space = table.space_mut();
    space.advance_ro_boundary(tail);
    space.advance_flushed(tail);
    space.advance_head(tail);
    assert_eq!(table.space().resolve(cold), AddrClass::Cold);
    assert_eq!(table.shadow_probe(key, hash), ShadowProbe::One(cold));
    let overwrite: &[u8] = b"v2";
    let record_len = TieredTable::RECORD_HEADER_LEN + key.len() + overwrite.len();
    table.shadow_admit(hash, cold, record_len).expect("admitted");
    let winner = table.insert(key, overwrite, hash).expect("fits");
    table.register_shadow(hash, cold, winner);
    assert_eq!(table.shadow_unverified(), 1);
    (hash, cold, image)
}

fn shadow_read_errors(shared: &Shared<NoopObserver, StdSegmentFs>) -> u64 {
    let store = shared.store.borrow();
    store.tiered_store(TIERED).expect("materialized").shadow_counters().read_errors
}

/// `argv` on a connection bound to the tiered namespace, dispatched and
/// settled as the connection's pump does: the connection's next reply.
#[allow(clippy::disallowed_types, reason = "test-only: the dispatcher's reply queue (ADR-0163 D2)")]
fn tiered_command(cells: &Cells, argv: &[&[u8]]) -> OwnedReply {
    let shared = cells.origin();
    let meta = lookup(argv[0]).expect("a registered command");
    cells.drive(
        async {
            let units = shared.gate.borrow().units(GATE_UNITS).expect("a task's units");
            let mut pending = Window::for_test();
            let proto = Protocol::Resp2;
            let dispatched = dispatch_ns(
                shared,
                &units,
                KEY,
                ORIGIN,
                meta,
                argv,
                proto,
                0,
                0,
                TIERED,
                &mut pending,
            )
            .await;
            assert_eq!(dispatched, Dispatched::Done, "the connection stays");
            let front = pending.take_front().expect("one reply slot");
            assert!(pending.is_empty(), "one command, one reply slot");
            settle_reply(shared, KEY, front, &mut None).await.reply()
        },
        no_answer,
    )
}

/// A tiered peer whose `DBSIZE` drain errors: its twin read fails at the
/// fault point that stands in for a device error, and the peer's ns-apply
/// pump sends the drain's error reply tagged from its outcome (ADR-0190
/// D3). The client reads that error, `Error` by its outcome, where a
/// reply tagged a success would earn the fold's fail-closed internal
/// error. The namespace's `DBSIZE` before and after it are exact counts.
#[test]
fn reply_outcome_tiered_dbsize_drain_error_is_the_reply() {
    let cells = Cells::new();
    tiered_namespace(&cells);
    let peer = &cells.planes[1].shared;
    let before = tiered_command(&cells, &[b"DBSIZE"]);
    let (hash, cold, image) = open_unread_twin(peer, &cells.key_on(1));
    inf_foundation::fault::arm(SHADOW_TWIN_READ_FAIL, FaultSpec::Always);
    let own = ns_dbsize_local(peer, ExecOrigin::Fabric(CellId(0)), TIERED, Protocol::Resp2);
    let expected = cells.drive(own, no_answer).expect_err("the peer's own drain fails its read");
    let peer_errors = shadow_read_errors(peer);
    let failed = tiered_command(&cells, &[b"DBSIZE"]);
    inf_foundation::fault::disarm(SHADOW_TWIN_READ_FAIL);
    assert_eq!(shadow_read_errors(peer) - peer_errors, 1, "VACUOUS: the peer's drain read no twin");
    assert_eq!(shadow_read_errors(cells.origin()), 0, "the origin's own leg read no twin");
    assert!(expected.is_error(), "the drain's reply is an error");
    engaged(expected.bytes());
    assert_eq!(
        String::from_utf8_lossy(failed.bytes()),
        String::from_utf8_lossy(expected.bytes()),
        "the client reads the peer's drain error"
    );
    assert_eq!(failed.outcome(), ReplyOutcome::Error);
    // Healed: the twin's image verifies the ticket, so the next drain
    // reads nothing and counts the key once. The after-row proves the
    // peer's pump and drain recover from the error: a pump left active
    // would never run the next leg, and the drive's bound would panic.
    let verdict = {
        let mut store = peer.store.borrow_mut();
        let table = store.tiered_store_mut(TIERED).expect("materialized");
        table.verify_shadow(hash, cold, &image)
    };
    assert_eq!(verdict, ShadowVerdict::SameKey);
    let after = tiered_command(&cells, &[b"DBSIZE"]);
    assert_eq!(before.outcome(), ReplyOutcome::Success);
    assert_eq!(after.outcome(), ReplyOutcome::Success);
    let mut out = inf_wire::ReplyBlocks::new();
    for reply in [&before, &failed, &after] {
        out.emit(reply);
    }
    assert_eq!(out.unsent(), [b":0\r\n".as_slice(), expected.bytes(), b":1\r\n"].concat());
}

/// A tiered peer's `SCAN` refusal through its ns-apply pump's tiered arm:
/// the cursor addresses cell 1, so the one leg runs on cell 1's pump,
/// whose tiered `SCAN` refuses `MATCH` (the string family only), and the
/// pump tags that reply from its outcome (ADR-0190 D3). The client reads
/// the peer's own refusal, `Error` by its outcome, where a reply tagged a
/// success would read as a scan leg without its head and earn the
/// malformed-reply error. A client reaches it when its cursor has moved to
/// the next cell and the call carries an option.
#[test]
fn reply_outcome_tiered_scan_refusal_is_the_reply() {
    let cells = Cells::new();
    tiered_namespace(&cells);
    let peer = &cells.planes[1].shared;
    let leg: &[&[u8]] = &[b"SCAN", b"0", b"MATCH", b"x"];
    let meta = lookup(leg[0]).expect("a registered command");
    let class = peer.store.borrow().ns_fsync_class(TIERED);
    let origin = ExecOrigin::Fabric(CellId(0));
    let gate = ApplyGate::on_watermark(NsApplyRead::new(meta, class));
    let seat = tiered::MayWait::own_task();
    let ns = tiered::TieredNs::of(&peer.store.borrow(), TIERED).expect("a tiered namespace");
    let own = tiered::dispatch_tiered(peer, origin, ns, meta, leg, Protocol::Resp2, gate, seat);
    let Ok(tiered::TieredReply::Done(expected)) = cells.drive(own, no_answer) else {
        panic!("a read is never gated on a durable write");
    };
    assert!(expected.is_error(), "the peer's tiered SCAN refuses MATCH");
    engaged(expected.bytes());
    let cursor = (1u64 << SCAN_CELL_SHIFT).to_string();
    let reply = tiered_command(&cells, &[b"SCAN", cursor.as_bytes(), b"MATCH", b"x"]);
    assert_eq!(cells.pumped[1].get(), 1, "VACUOUS: no leg reached the peer's ns-apply pump");
    assert_eq!(cells.pumped[0].get(), 0, "the origin's pumps took nothing");
    assert_eq!(
        String::from_utf8_lossy(reply.bytes()),
        String::from_utf8_lossy(expected.bytes()),
        "the client reads the peer's refusal"
    );
    assert_eq!(reply.outcome(), ReplyOutcome::Error);
}

/// An invalid `CONFIG SET`: the local leg's error is the reply and nothing
/// fans.
#[test]
fn reply_outcome_config_set_invalid_is_the_reply() {
    let cells = Cells::new();
    let argv: &[&[u8]] = &[b"CONFIG", b"SET", b"maxmemory", b"bogus"];
    let expected = cells.local(0, argv);
    engaged(&expected);
    let shared = cells.origin();
    let mut fanned = 0;
    let reply = cells.drive(
        async {
            let units = shared.gate.borrow().units(GATE_UNITS).expect("a task's units");
            let mut window = Window::for_test();
            let pending = dispatch_scatter(
                shared,
                &units,
                OwnDone::for_test(),
                (&mut window, KEY),
                CommandId::Config,
                ORIGIN,
                Protocol::Resp2,
                0,
                0,
                argv,
            )
            .await
            .expect("a vacant slot holds nothing");
            settle_reply(shared, KEY, pending, &mut None).await.reply().into_bytes()
        },
        |args| {
            fanned += usize::from(args[0] == b"CONFIG");
            None
        },
    );
    assert_eq!(reply, expected);
    assert_eq!(fanned, 0, "a refused local leg fans nothing");
}

/// `COPY` whose put leg the destination refuses: the client reads that
/// refusal, not a malformed-reply error.
#[test]
fn reply_outcome_copy_refused_put_is_the_reply() {
    let cells = Cells::new();
    let source = cells.key_on(0);
    let target = cells.key_on(1);
    assert_eq!(cells.local(0, &[b"SET", &source, b"v"]), b"+OK\r\n");
    let refusal = refuse_writes(&cells, 1);
    let shared = cells.origin();
    let argv: &[&[u8]] = &[b"COPY", &source, &target];
    let reply = cells.drive(
        async {
            let units = shared.gate.borrow().units(GATE_UNITS).expect("a task's units");
            program_move(shared, &units, ORIGIN, Protocol::Resp2, 0, 0, CommandId::Copy, argv)
                .await
                .into_bytes()
        },
        no_answer,
    );
    assert_eq!(reply, refusal);
}

/// A `PUBSUB CHANNELS` leg that succeeded without an array is a malformed
/// peer reply, never the client's whole answer.
#[test]
fn reply_outcome_channels_success_without_array_is_malformed() {
    let cells = Cells::new();
    let reply = cells.drive(channels(&cells), |args| {
        (args[0] == b"INF.PUBSUB").then_some(Outcome::Bytes(b"+OK\r\n"))
    });
    assert_eq!(reply, written_error("ERR cross-cell program reply malformed"));
}

/// Control: a peer's error leg is passed through untouched.
#[test]
fn reply_outcome_channels_error_leg_is_the_reply() {
    let cells = Cells::new();
    let reply = cells.drive(channels(&cells), |args| {
        (args[0] == b"INF.PUBSUB").then_some(Outcome::ErrorReply(b"-ERR x\r\n"))
    });
    assert_eq!(reply, b"-ERR x\r\n");
}

/// `argv` answered on a slot no connection holds, whose receivers no account bounds.
async fn pubsub_answer(
    shared: &Rc<Shared<NoopObserver, StdSegmentFs>>,
    units: &GateUnits,
    key: ConnKey,
    argv: &[&[u8]],
) -> Vec<u8> {
    let mut window = Window::for_test();
    let answered = program_pubsub(shared, units, (&mut window, key), Protocol::Resp2, argv).await;
    answered.expect("a vacant slot holds nothing").into_bytes()
}

async fn channels(cells: &Cells) -> Vec<u8> {
    let shared = cells.origin();
    let units = shared.gate.borrow().units(GATE_UNITS).expect("a task's units");
    let asker = ConnKey::unpack(0);
    let argv: [&[u8]; 2] = [b"PUBSUB", b"CHANNELS"];
    pubsub_answer(shared, &units, asker, &argv).await
}

async fn numpat(cells: &Cells) -> Vec<u8> {
    let shared = cells.origin();
    let units = shared.gate.borrow().units(GATE_UNITS).expect("a task's units");
    let asker = ConnKey::unpack(0);
    let argv: [&[u8]; 2] = [b"PUBSUB", b"NUMPAT"];
    pubsub_answer(shared, &units, asker, &argv).await
}

/// A `LIVE` leg that is no page of its walk is the reply's error, a walk's first page or a later
/// one, never a shorter list (ADR-0248 D14); a peer's error leg is the reply, untouched. Control:
/// two pages of a walk, the second after the name the first stopped at, listed in order.
#[test]
fn reply_outcome_live_leg_that_is_no_page_is_the_reply() {
    let cells = Cells::new();
    let failed = written_error("ERR cross-cell execution failed");
    let malformed = written_error("ERR cross-cell program reply malformed");
    let legs: [(Outcome<'static>, &[u8]); 16] = [
        (Outcome::Err(ErrCode::Unknown(0)), &failed),
        (Outcome::Int(1), &failed),
        (Outcome::Ok, &failed),
        (Outcome::Nil, &failed),
        (Outcome::Bool(true), &failed),
        (Outcome::Bytes(b"+OK\r\n"), &malformed),
        (Outcome::Bytes(b"*0\r\n"), &malformed),
        (Outcome::Bytes(b"*-1\r\n"), &malformed),
        (Outcome::Bytes(b"*2\r\n$-1\r\n$1\r\nm\r\n"), &malformed),
        (Outcome::Bytes(b"*3\r\n$-1\r\n$1\r\np\r\n$1\r\no\r\n"), &malformed),
        (Outcome::Bytes(b"*3\r\n$-1\r\n$1\r\np\r\n$1\r\np\r\n"), &malformed),
        (Outcome::Bytes(b"*2\r\n$1\r\nn\r\n$1\r\np\r\n"), &malformed),
        (Outcome::Bytes(b"*1\r\n$1\r\nm\r\n"), &malformed),
        (Outcome::Bytes(b"*1\r\n$-1\r\n$1\r\np\r\n"), &malformed),
        (Outcome::ErrorReply(b"-ERR x\r\n"), b"-ERR x\r\n"),
        (Outcome::Bytes(b"*3\r\n$-1\r\n$1\r\nn\r\n$1\r\np\r\n"), b":3\r\n"),
    ];
    for (leg, want) in legs {
        let what = format!("live-shortened: {leg:?}");
        let reply = cells.drive(numpat(&cells), |args| {
            let live = args[0] == b"INF.PUBSUB" && args[1] == b"LIVE" && args[2] == b"p";
            match args[3] {
                b"-" if live => Some(Outcome::Bytes(b"*2\r\n$1\r\nm\r\n$1\r\nb\r\n")),
                b"(m" if live => Some(leg),
                _ => None,
            }
        });
        assert_eq!(reply, want, "{what}");
        let reply = cells.drive(channels(&cells), |args| match args[3] {
            b"-" if args[2] == b"c" => Some(Outcome::Bytes(b"*2\r\n$1\r\nm\r\n$1\r\nb\r\n")),
            b"(m" if args[2] == b"c" => Some(leg),
            _ => None,
        });
        let names: &[u8] = b"*3\r\n$1\r\nb\r\n$1\r\nn\r\n$1\r\np\r\n";
        assert_eq!(reply, if want == b":3\r\n" { names } else { want }, "CHANNELS: {what}");
    }
}

async fn numsub(cells: &Cells) -> Vec<u8> {
    let shared = cells.origin();
    let units = shared.gate.borrow().units(GATE_UNITS).expect("a task's units");
    let asker = ConnKey::unpack(0);
    let argv: [&[u8]; 5] = [b"PUBSUB", b"NUMSUB", b"b", b"a", b"b"];
    pubsub_answer(shared, &units, asker, &argv).await
}

/// A `PUBSUB NUMSUB` leg that is not exactly the counts it was asked is the reply's error, never a
/// partial array or a count of 0 (ADR-0248 D4); a peer's error leg is the reply, untouched.
/// Control: its two counts, each at its name's places.
#[test]
fn reply_outcome_numsub_leg_that_is_not_its_counts_is_the_reply() {
    let cells = Cells::new();
    let failed = written_error("ERR cross-cell execution failed");
    let malformed = written_error("ERR cross-cell program reply malformed");
    let legs: [(Outcome<'static>, Vec<u8>); 14] = [
        (Outcome::Err(ErrCode::Unknown(0)), failed.clone()),
        (Outcome::Int(1), failed.clone()),
        (Outcome::Ok, failed.clone()),
        (Outcome::Nil, failed.clone()),
        (Outcome::Bool(true), failed),
        (Outcome::Bytes(b"*1\r\n:1\r\n"), malformed.clone()),
        (Outcome::Bytes(b"*3\r\n:1\r\n:1\r\n:1\r\n"), malformed.clone()),
        (Outcome::Bytes(b"*2\r\n:1\r\n:-1\r\n"), malformed.clone()),
        (Outcome::Bytes(b"*2\r\n:1\r\n:x\r\n"), malformed.clone()),
        (Outcome::Bytes(b"*2\r\n:1\r\n:16777216\r\n"), malformed.clone()),
        (Outcome::Bytes(b"*2\r\n:1\r\n:4294967296\r\n"), malformed.clone()),
        (Outcome::Bytes(b"*2\r\n:1\r\n:9223372036854775807\r\n"), malformed),
        (Outcome::ErrorReply(b"-ERR x\r\n"), b"-ERR x\r\n".to_vec()),
        (
            Outcome::Bytes(b"*2\r\n:7\r\n:16777215\r\n"),
            b"*6\r\n$1\r\nb\r\n:16777215\r\n$1\r\na\r\n:7\r\n$1\r\nb\r\n:16777215\r\n".to_vec(),
        ),
    ];
    for (leg, want) in legs {
        let what = format!("failed-leg-counted: {leg:?}");
        let reply = cells.drive(numsub(&cells), |args| {
            let names: [&[u8]; 2] = [b"a", b"b"];
            let asked = args[0] == b"INF.PUBSUB" && args[1] == b"NUMSUB" && args[2..] == names;
            asked.then_some(leg)
        });
        assert_eq!(reply, want, "{what}");
    }
}

/// A `KEYS` peer leg that succeeded without an array header is a malformed
/// peer reply, never the client's whole answer.
#[test]
fn reply_outcome_keys_success_leg_without_header_is_malformed() {
    let cells = Cells::new();
    let reply = cells
        .drive(keys(&cells), |args| (args[0] == b"KEYS").then_some(Outcome::Bytes(b"+OK\r\n")));
    assert_eq!(reply, written_error("ERR cross-cell program reply malformed"));
}

/// Control: a `KEYS` peer leg's error is the reply, untouched, whatever its
/// first byte.
#[test]
fn reply_outcome_keys_error_leg_is_the_reply() {
    let cells = Cells::new();
    let reply =
        cells.drive(keys(&cells), |args| (args[0] == b"KEYS").then_some(Outcome::ErrorReply(BLOB)));
    assert_eq!(reply, BLOB);
}

/// A `SCAN` leg on the peer's cell that succeeded without its head is a
/// malformed peer reply, never the client's whole answer.
#[test]
fn reply_outcome_scan_success_leg_without_head_is_malformed() {
    let cells = Cells::new();
    let reply = cells.drive(scan_on_peer(&cells), |args| {
        (args[0] == b"SCAN").then_some(Outcome::Bytes(b"+OK\r\n"))
    });
    assert_eq!(reply, written_error("ERR cross-cell program reply malformed"));
}

/// Control: a `SCAN` leg's error is the reply, untouched, whatever its
/// first byte.
#[test]
fn reply_outcome_scan_error_leg_is_the_reply() {
    let cells = Cells::new();
    let reply = cells.drive(scan_on_peer(&cells), |args| {
        (args[0] == b"SCAN").then_some(Outcome::ErrorReply(BLOB))
    });
    assert_eq!(reply, BLOB);
}

/// A leg reply as the decode builds it, its outcome from the wire.
fn leg(bytes: &[u8], outcome: ReplyOutcome) -> OwnedReply {
    OwnedReply::received(bytes.to_vec(), outcome).expect("a non-empty leg")
}

/// An array leg's three answers, decided by its reader: an `Error` leg is
/// the reply untouched, a `Success` leg without a header the malformed
/// refusal, a well-formed one its count and body. No producer answers a
/// `KEYS` local leg a headerless success, so this row is that leg's.
#[test]
fn reply_outcome_array_leg_reader_answers_each_outcome() {
    let cells = Cells::new();
    let shared = cells.origin();
    let read = |reply| read_array_leg(shared, Protocol::Resp2, reply);
    let passed = read(leg(BLOB, ReplyOutcome::Error)).expect_err("an error leg");
    assert_eq!((passed.bytes(), passed.is_error()), (BLOB, true));
    let refused = read(leg(b"+OK\r\n", ReplyOutcome::Success)).expect_err("a malformed success");
    assert_eq!(refused.bytes(), written_error(PROGRAM_REPLY_MALFORMED));
    assert!(refused.is_error());
    let array = read(leg(b"*1\r\n$1\r\nk\r\n", ReplyOutcome::Success)).expect("a well-formed leg");
    assert_eq!((array.count(), array.body()), (1, &b"$1\r\nk\r\n"[..]));
}

/// A scan leg's three answers, decided by its reader.
#[test]
fn reply_outcome_scan_leg_reader_answers_each_outcome() {
    let cells = Cells::new();
    let shared = cells.origin();
    let read = |reply| read_scan_leg(shared, Protocol::Resp2, reply);
    let passed = read(leg(BLOB, ReplyOutcome::Error)).expect_err("an error leg");
    assert_eq!((passed.bytes(), passed.is_error()), (BLOB, true));
    let refused = read(leg(b"*1\r\n", ReplyOutcome::Success)).expect_err("a malformed success");
    assert_eq!(refused.bytes(), written_error(PROGRAM_REPLY_MALFORMED));
    assert!(refused.is_error());
    let head = read(leg(b"*2\r\n$1\r\n7\r\n*0\r\n", ReplyOutcome::Success)).expect("a well-formed");
    assert_eq!((head.cursor(), head.rest()), (7, &b"*0\r\n"[..]));
}

async fn keys(cells: &Cells) -> Vec<u8> {
    let argv: &[&[u8]] = &[b"KEYS", b"*"];
    let shared = cells.origin();
    let units = shared.gate.borrow().units(GATE_UNITS).expect("a task's units");
    let legs = receivers(2);
    program_keys(shared, &units, ORIGIN, Protocol::Resp2, 0, 0, ScatterScope::Db, argv, legs)
        .await
        .into_bytes()
}

/// `SCAN` at the first cursor of cell 1, so the one leg crosses the fabric.
async fn scan_on_peer(cells: &Cells) -> Vec<u8> {
    let cursor = (1u64 << SCAN_CELL_SHIFT).to_string();
    let argv: &[&[u8]] = &[b"SCAN", cursor.as_bytes()];
    let shared = cells.origin();
    let units = shared.gate.borrow().units(GATE_UNITS).expect("a task's units");
    program_scan(shared, &units, ORIGIN, Protocol::Resp2, 0, 0, ScatterScope::Db, argv)
        .await
        .into_bytes()
}

/// A peer's error in RESP3's second encoding (`!`), carried by the wire's
/// error tag: the fan's reply is that error, whatever its first byte. The
/// plant-free arm of the blob-error row, kept on the plain build.
#[test]
fn reply_outcome_blob_error_leg_is_the_reply() {
    let cells = Cells::new();
    let remote = cells.key_on(1);
    let shared = cells.origin();
    let argv: &[&[u8]] = &[b"MSET", &remote, b"v"];
    let reply = cells.drive(
        async {
            let units = shared.gate.borrow().units(GATE_UNITS).expect("a task's units");
            let proto = Protocol::Resp2;
            let legs = receivers(1);
            let pending = program_mset(shared, &units, ORIGIN, proto, 0, 0, argv, legs).await;
            settle_reply(shared, KEY, pending, &mut None).await.reply().into_bytes()
        },
        |args| (args[0] == b"SET").then_some(Outcome::ErrorReply(BLOB)),
    );
    assert_eq!(reply, BLOB);
}

/// A `-` reply the wire tags a success is a success leg: the tag decides,
/// the bytes are never read.
#[test]
fn reply_outcome_dash_reply_tagged_success_is_a_success_leg() {
    let cells = Cells::new();
    let remote = cells.key_on(1);
    let shared = cells.origin();
    let argv: &[&[u8]] = &[b"MSET", &remote, b"v"];
    let reply = cells.drive(
        async {
            let units = shared.gate.borrow().units(GATE_UNITS).expect("a task's units");
            let proto = Protocol::Resp2;
            let legs = receivers(1);
            let pending = program_mset(shared, &units, ORIGIN, proto, 0, 0, argv, legs).await;
            settle_reply(shared, KEY, pending, &mut None).await.reply().into_bytes()
        },
        |args| (args[0] == b"SET").then_some(Outcome::Bytes(b"-ERR x\r\n")),
    );
    assert_eq!(reply, b"+OK\r\n");
}

/// A leg that answers zero bytes is refused once, at the decode, and the
/// client reads the one refusal text.
#[test]
fn reply_outcome_empty_leg_is_refused() {
    let cells = Cells::new();
    let remote = cells.key_on(1);
    let shared = cells.origin();
    let argv: &[&[u8]] = &[b"GET", &remote];
    let reply = cells.drive(
        async {
            let units = shared.gate.borrow().units(GATE_UNITS).expect("a task's units");
            let waiter = send_apply(
                shared,
                &units,
                CellId(1).into(),
                ApplyOrigin::Client,
                Protocol::Resp2,
                0,
                argv,
            )
            .await
            .expect("the leg is sent");
            let remote = PendingReply::Remote { waiter, proto: Protocol::Resp2 };
            settle_reply(shared, KEY, remote, &mut None).await.reply().into_bytes()
        },
        |args| (args[0] == b"GET").then_some(Outcome::Bytes(b"")),
    );
    assert_eq!(reply, written_error(CROSS_CELL_EXECUTION_FAILED));
}

/// `Op::Read` stages the bare value, no frame: a hit on an empty value is
/// a zero-byte `Success` reply, which the origin refuses as every empty
/// leg is (`reply_outcome_empty_leg_is_refused`). The op has no production
/// sender; this pins the consequence until one gives the value a frame.
#[test]
fn reply_outcome_read_of_an_empty_value_stages_zero_bytes() {
    let cells = Cells::new();
    let key = cells.key_on(1);
    assert_eq!(cells.local(1, &[b"SET", &key, b""]), b"+OK\r\n");
    let shared = &cells.planes[1].shared;
    let (mut scratch, mut staged, mut orphans) = (ReplyStream::new(Vec::new()), Vec::new(), 0u64);
    let read = Op::Read { token: FabricToken(1), slot: KeySlot::of_key(&key), key: &key };
    let now = shared.now.get();
    handle_fabric_op(shared, now, CellId(0), read, &mut scratch, &mut staged, &mut orphans);
    let [(_, _, reply)] = staged.as_slice() else { panic!("one staged reply: {}", staged.len()) };
    assert!(matches!(staged_outcome(scratch.as_bytes(), reply), Outcome::Bytes(b"")));
}

/// `MSETNX`'s `SET` fan: a leg's error reply is the client's reply, read by
/// its outcome, whatever its first byte (ADR-0190 D2).
#[test]
fn reply_outcome_msetnx_set_leg_error_is_the_reply() {
    let cells = Cells::new();
    let remote = cells.key_on(1);
    let shared = cells.origin();
    let argv: &[&[u8]] = &[b"MSETNX", &remote, b"v"];
    let reply = cells.drive(
        async {
            let units = shared.gate.borrow().units(GATE_UNITS).expect("a task's units");
            program_msetnx(shared, &units, ORIGIN, Protocol::Resp2, 0, 0, argv).await.into_bytes()
        },
        |args| (args[0] == b"SET").then_some(Outcome::ErrorReply(BLOB)),
    );
    assert_eq!(reply, BLOB);
}

/// A move's read leg (`INF.PEEK`) that errs: the client reads that error,
/// not a malformed-reply error.
#[test]
fn reply_outcome_copy_read_leg_error_is_the_reply() {
    let cells = Cells::new();
    let (source, target) = (cells.key_on(1), cells.key_on(0));
    let shared = cells.origin();
    let argv: &[&[u8]] = &[b"COPY", &source, &target];
    let reply = cells.drive(
        async {
            let units = shared.gate.borrow().units(GATE_UNITS).expect("a task's units");
            program_move(shared, &units, ORIGIN, Protocol::Resp2, 0, 0, CommandId::Copy, argv)
                .await
                .into_bytes()
        },
        |args| (args[0] == b"INF.PEEK").then_some(Outcome::ErrorReply(BLOB)),
    );
    assert_eq!(reply, BLOB);
}

/// A move's conditional remove (`INF.TAKE`) that errs after the put: the
/// client reads that error, not a malformed-reply error.
#[test]
fn reply_outcome_rename_take_leg_error_is_the_reply() {
    let cells = Cells::new();
    let (source, target) = (cells.key_on(1), cells.key_on(0));
    assert_eq!(cells.local(1, &[b"SET", &source, b"v"]), b"+OK\r\n");
    let shared = cells.origin();
    let argv: &[&[u8]] = &[b"RENAME", &source, &target];
    let reply = cells.drive(
        async {
            let units = shared.gate.borrow().units(GATE_UNITS).expect("a task's units");
            program_move(shared, &units, ORIGIN, Protocol::Resp2, 0, 0, CommandId::Rename, argv)
                .await
                .into_bytes()
        },
        |args| (args[0] == b"INF.TAKE").then_some(Outcome::ErrorReply(BLOB)),
    );
    assert_eq!(reply, BLOB);
}

/// `JSON.MGET` over one local and one remote key, gathered and settled as
/// the pump does, the remote leg answered by `answer`: the client's reply,
/// and the local key's element.
#[cfg(feature = "doc")]
fn json_mget(
    cells: &Cells,
    answer: impl FnMut(&[&[u8]]) -> Option<Outcome<'static>>,
) -> (OwnedReply, Vec<u8>) {
    let (local, remote) = (cells.key_on(0), cells.key_on(1));
    let element = cells.local(0, &[b"JSON.MGET", &local, b"$.a"]);
    let element = element.strip_prefix(b"*1\r\n").expect("a one-element leg").to_vec();
    let shared = cells.origin();
    let argv: &[&[u8]] = &[b"JSON.MGET", &local, &remote, b"$.a"];
    let meta = lookup(argv[0]).expect("a registered command");
    let target = GatherTarget {
        origin: ORIGIN,
        proto: Protocol::Resp2,
        id: 0,
        db: 0,
        scope: ScatterScope::Db,
    };
    let reply = cells.drive(
        async {
            let units = shared.gate.borrow().units(GATE_UNITS).expect("a task's units");
            let mut window = Window::for_test();
            let caller = (&mut window, KEY);
            let answered = json_gather(shared, &units, caller, target, meta, argv).await;
            let pending = answered.expect("a vacant slot holds nothing");
            let reply = settle_reply(shared, KEY, pending, &mut None).await.reply();
            assert_eq!(units.free(), units.count(), "every leg sent was awaited");
            reply
        },
        answer,
    );
    (reply, element)
}

/// A remote leg's `Error` reply is the whole reply, moved whole whatever its
/// first byte (ADR-0173 A1.2): never an element of the array.
#[cfg(feature = "doc")]
#[test]
fn reply_outcome_json_mget_error_leg_is_the_reply() {
    let cells = Cells::new();
    let (reply, _) =
        json_mget(&cells, |args| (args[0] == b"JSON.MGET").then_some(Outcome::ErrorReply(BLOB)));
    assert_eq!(String::from_utf8_lossy(reply.bytes()), String::from_utf8_lossy(BLOB));
    assert!(reply.is_error());
}

/// A `Success` leg without its array header is a malformed peer reply: the
/// leg rule's one line, `Error` by its outcome.
#[cfg(feature = "doc")]
#[test]
fn reply_outcome_json_mget_headerless_success_leg_is_malformed() {
    let cells = Cells::new();
    let (reply, _) =
        json_mget(&cells, |args| (args[0] == b"JSON.MGET").then_some(Outcome::Bytes(b"+OK\r\n")));
    assert_eq!(reply.bytes(), written_error(PROGRAM_REPLY_MALFORMED));
    assert!(reply.is_error());
}

/// A leg the fabric refused is the cross-cell failure line for the whole
/// reply, never a null element.
#[cfg(feature = "doc")]
#[test]
fn reply_outcome_json_mget_fabric_refusal_leg_fails() {
    let cells = Cells::new();
    let (reply, _) = json_mget(&cells, |args| {
        (args[0] == b"JSON.MGET").then_some(Outcome::Err(ErrCode::OutOfMemory))
    });
    assert_eq!(
        String::from_utf8_lossy(reply.bytes()),
        String::from_utf8_lossy(&written_error(CROSS_CELL_EXECUTION_FAILED))
    );
    assert!(reply.is_error());
}

/// Control: a `Success` leg's elements are pasted in argv order behind the
/// gather's own header.
#[cfg(feature = "doc")]
#[test]
fn reply_outcome_json_mget_success_element_is_stripped() {
    let cells = Cells::new();
    let (reply, element) = json_mget(&cells, |args| {
        (args[0] == b"JSON.MGET").then_some(Outcome::Bytes(b"*1\r\n$5\r\n[1,2]\r\n"))
    });
    assert_eq!(reply.bytes(), [b"*2\r\n".as_slice(), &element, b"$5\r\n[1,2]\r\n"].concat());
    assert!(!reply.is_error());
}

/// A split `JSON.MGET` on a tiered namespace answers what its one-owner form does, the tiered
/// arm's refusal, and reading the reply's account makes no `CellStore` for the namespace on the
/// accepting cell: a tiered namespace's records live in its tiered table, and a store beside it
/// would be state the keyspace's walks (`used_bytes`, eviction, the state digest) carry for
/// nothing until the namespace drops.
#[cfg(feature = "doc")]
#[test]
fn json_mget_split_on_a_tiered_namespace_makes_no_store() {
    let cells = Cells::new();
    tiered_namespace(&cells);
    let (local, remote) = (cells.key_on(0), cells.key_on(1));
    let one_owner = tiered_command(&cells, &[b"JSON.MGET", &local, b"$"]);
    let split = tiered_command(&cells, &[b"JSON.MGET", &local, &remote, b"$"]);
    assert!(one_owner.is_error(), "the tiered arm refuses JSON.MGET");
    assert_eq!(
        String::from_utf8_lossy(split.bytes()),
        String::from_utf8_lossy(one_owner.bytes()),
        "the split answers the one-owner refusal"
    );
    for (cell, plane) in cells.planes.iter().enumerate() {
        let store = plane.shared.store.borrow();
        assert!(store.is_tiered(TIERED), "cell {cell}: the namespace is tiered");
        assert!(store.ns_store(TIERED).is_none(), "cell {cell}: a CellStore beside the table");
    }
}

/// One answer a remote leg can give, by the settle table's rows.
#[cfg(feature = "doc")]
#[derive(Copy, Clone, Debug)]
enum LegAnswer {
    /// A one-element success, 9 B of element.
    Small,
    /// A one-element success, 24 B of element.
    Large,
    /// An `Error` reply in RESP2's line.
    DashError,
    /// An `Error` reply in RESP3's blob form.
    BlobError,
    /// A `Success` reply its decoder refuses.
    Malformed,
    /// Not a reply: the fabric refused the leg.
    Refused,
}

#[cfg(feature = "doc")]
impl LegAnswer {
    fn outcome(self) -> OwnedOutcome {
        let reply = |bytes: &[u8], outcome| {
            OwnedOutcome::Reply(OwnedReply::received(bytes.to_vec(), outcome).expect("bytes"))
        };
        match self {
            LegAnswer::Small => reply(b"*1\r\n$3\r\n[1]\r\n", ReplyOutcome::Success),
            LegAnswer::Large => {
                reply(b"*1\r\n$17\r\n[\"0123456789abc\"]\r\n", ReplyOutcome::Success)
            }
            LegAnswer::DashError => reply(b"-ERR a\r\n", ReplyOutcome::Error),
            LegAnswer::BlobError => reply(BLOB, ReplyOutcome::Error),
            LegAnswer::Malformed => reply(b"+OK\r\n", ReplyOutcome::Success),
            LegAnswer::Refused => OwnedOutcome::Err(ErrCode::OutOfMemory),
        }
    }
}

/// A plan of `legs` remote legs, one key each on cells 1 to `legs` of a
/// four-cell router, as cell 0 sees it.
#[cfg(feature = "doc")]
pub(super) fn remote_plan(legs: usize) -> super::split::GatherPlan {
    let router = SlotRouter::new_contiguous(4);
    let keys: Vec<Vec<u8>> = (1..=legs)
        .map(|cell| {
            (0..1000)
                .map(|n| format!("leg:{n}").into_bytes())
                .find(|k| router.cell_of(SlotRouter::slot_of(k)) == CellId(cell as u16))
                .expect("every cell owns a key")
        })
        .collect();
    let mut argv: Vec<&[u8]> = vec![b"JSON.MGET"];
    argv.extend(keys.iter().map(Vec::as_slice));
    argv.push(b"$");
    let meta = lookup(b"JSON.MGET").expect("a registered command");
    match split_by_owner(&router, CellId(0), meta, &argv) {
        OwnerSplit::Many(plan) => plan,
        OwnerSplit::One(owner) => panic!("one owner {owner:?} for {legs} legs"),
    }
}

/// A 40 B account: two small legs fit (22 B), a large one beside a small
/// one does not (37 B fits at two legs; 46 B at three).
#[cfg(feature = "doc")]
fn small_limit() -> inf_store::ReplyLimit {
    inf_store::CellStore::new(
        StoreConfig { doc_max_reply_bytes: 40, ..StoreConfig::default() },
        &mut InstanceIssuer::new(),
    )
    .doc_reply_limit()
}

/// The gather of `answers`, its legs' waiters on a gate of the test's own,
/// completed in `order` with the fold polled once after each completion (a
/// no-op waker): the reply, and the gate's live entries after it.
#[cfg(feature = "doc")]
fn gathered_in(cells: &Cells, answers: &[LegAnswer], order: &[usize]) -> (OwnedReply, usize) {
    let shared = cells.origin();
    const HOLDERS: Cap =
        Cap::entries::<GATE_UNITS>("test-gate-holders", inf_foundation::bounded::CapFill::Serving);
    let (census, _mark) = inf_foundation::bounded::CapCensus::new(CellId(0));
    let nodes = inf_runtime::WaitNodes::build(crate::limits::TEST_WAIT_NODES, &census)
        .expect("a test pool")
        .nodes;
    let gate = FabricGate::<OwnedOutcome>::build(0, GATE_UNITS, Some(HOLDERS), &census, &nodes);
    let gate = RefCell::new(gate.expect("a test gate"));
    let units = gate.borrow().units(GATE_UNITS).expect("a task's units");
    let mut keys = Vec::with_capacity(answers.len());
    let mut waiters = Vec::with_capacity(answers.len());
    for _ in answers {
        let mut open = gate.borrow_mut();
        let FabricAdmission::Granted(permit) = open.reserve(&units) else {
            panic!("a leg has a unit and a holder")
        };
        keys.push(permit.key());
        waiters.push(permit.register(&gate, None));
    }
    let plan = remote_plan(answers.len());
    let gather = test_support::in_flight(shared, Protocol::Resp2, plan, small_limit(), waiters);
    let reply = {
        let mut finish = pin!(gather.finish(shared));
        let mut cx = Context::from_waker(Waker::noop());
        let mut ready = None;
        for &leg in order {
            assert!(ready.is_none(), "the fold ended before every leg answered");
            let delivery = FabricGate::complete(
                &gate,
                keys[leg],
                answers[leg].outcome(),
                inf_foundation::time::Nanos(0),
            );
            assert_eq!(delivery, Delivery::Delivered, "a live waiter");
            if let Poll::Ready(reply) = finish.as_mut().poll(&mut cx) {
                ready = Some(reply);
            }
        }
        ready.expect("every leg answered: the fold is done")
    };
    assert_eq!(units.free(), units.count(), "every leg awaited");
    let live = gate.borrow().holders();
    (reply, live)
}

/// The verdict does not depend on the order the replies arrive in. For
/// 2 and 3 remote legs answering from every settle row, `Error` legs in
/// RESP2's line and RESP3's blob form among them, every completion order
/// gives the in-order run's bytes, outcome and an empty gate. The canary,
/// in the same test: the same fold fed in completion order gives another
/// reply when two legs answer different errors.
#[cfg(feature = "doc")]
#[test]
fn reply_outcome_json_mget_verdict_is_independent_of_arrival_order() {
    use LegAnswer::{BlobError, DashError, Large, Malformed, Refused, Small};
    let cells = Cells::new();
    let cases: &[&[LegAnswer]] = &[
        &[Small, Small],
        &[Small, Large],
        &[DashError, BlobError],
        &[BlobError, Malformed],
        &[Refused, DashError],
        &[Small, Small, Small],
        &[Small, Large, Small],
        &[Small, DashError, BlobError],
        &[Malformed, Small, Refused],
        &[Large, BlobError, Small],
    ];
    let permutations: &[&[usize]] =
        &[&[0, 1, 2], &[0, 2, 1], &[1, 0, 2], &[1, 2, 0], &[2, 0, 1], &[2, 1, 0]];
    for answers in cases {
        let orders: Vec<Vec<usize>> = permutations
            .iter()
            .map(|p| p.iter().copied().filter(|&leg| leg < answers.len()).collect::<Vec<_>>())
            .collect();
        let (in_order, live) = gathered_in(&cells, answers, &orders[0]);
        assert_eq!(live, 0, "{answers:?}: the gate holds nothing");
        for order in &orders {
            let (reply, live) = gathered_in(&cells, answers, order);
            assert_eq!(
                (String::from_utf8_lossy(reply.bytes()), reply.is_error(), live),
                (String::from_utf8_lossy(in_order.bytes()), in_order.is_error(), 0),
                "{answers:?} completed in {order:?}"
            );
        }
    }
    // The canary: the fold fed in completion order takes the first error to
    // arrive for the first leg's, which an arrival order can change.
    let fed = |order: &[usize]| {
        let answers = [DashError, BlobError];
        let outcomes = order.iter().map(|&leg| answers[leg].outcome()).collect();
        let plan = remote_plan(2);
        let shared = cells.origin();
        test_support::settled_as_given(shared, Protocol::Resp2, plan, small_limit(), outcomes)
    };
    assert_ne!(
        fed(&[0, 1]).bytes(),
        fed(&[1, 0]).bytes(),
        "VACUOUS: no order changed the fed fold"
    );
}

/// The gather's own refusal is its reply's first and only frame, `Error` by
/// its outcome, and one refusal on this cell.
#[cfg(feature = "doc")]
#[test]
fn reply_outcome_json_mget_sum_over_the_account_is_refused() {
    let cells = Cells::new();
    let shared = cells.origin();
    let before = shared.node.json_reply_refusals_cell.get();
    let outcomes =
        vec![LegAnswer::Small.outcome(), LegAnswer::Large.outcome(), LegAnswer::Small.outcome()];
    let reply = test_support::settled_as_given(
        shared,
        Protocol::Resp2,
        remote_plan(3),
        small_limit(),
        outcomes,
    );
    assert_eq!(reply.bytes(), written_error("ERR reply too large"));
    assert!(reply.is_error());
    assert_eq!(shared.node.json_reply_refusals_cell.get() - before, 1, "one refusal, on this cell");
}

/// A stub fan's window: `out` legs out, each settle taking the oldest, and `stop` ending the
/// fan at its next settle.
struct StubWindow {
    out: usize,
    settles: usize,
    stop: bool,
    receivers: LegReceivers,
}

/// What ends a stub fan at a settle.
struct StubStop;

impl LegWindow for StubWindow {
    type Stop = StubStop;

    fn receivers(&self) -> &LegReceivers {
        &self.receivers
    }

    async fn settle_oldest<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        &mut self,
        _shared: &Shared<O, F>,
    ) -> Result<bool, StubStop> {
        if self.stop {
            return Err(StubStop);
        }
        if self.out == 0 {
            return Ok(false);
        }
        self.out -= 1;
        self.settles += 1;
        self.receivers.settled();
        Ok(true)
    }
}

/// A stub send's answer, one per [`SendRefused`] variant and a sent leg.
#[derive(Clone, Copy)]
enum Scripted {
    Sent(u32),
    NoUnit,
    /// The codec's refusal, `SendRefused::Reply`.
    Refused,
}

/// `send_windowed` over a stub window of `out` legs and 32 receivers.
fn windowed(
    shared: &Shared<NoopObserver, StdSegmentFs>,
    out: usize,
    stop: bool,
    script: &[Scripted],
) -> (Result<Result<u32, SendRefused>, StubStop>, usize, usize) {
    windowed_over(shared, (out, receivers(32)), stop, script)
}

/// `send_windowed` over a stub window of `out` legs, one of `receivers` each, its sends answering
/// `script` in turn, polled once: nothing here suspends. Returns the answer, the sends run and
/// the settles taken; a send past the script is a loop the window never ends.
fn windowed_over(
    shared: &Shared<NoopObserver, StdSegmentFs>,
    (out, mut receivers): (usize, LegReceivers),
    stop: bool,
    script: &[Scripted],
) -> (Result<Result<u32, SendRefused>, StubStop>, usize, usize) {
    for _ in 0..out {
        receivers.sent();
    }
    let mut window = StubWindow { out, settles: 0, stop, receivers };
    let mut sends = 0;
    let answer = {
        let fan = send_windowed(&mut window, shared, async |_| {
            let answer = *script.get(sends).expect("a send past the script: the window looped");
            sends += 1;
            match answer {
                Scripted::Sent(leg) => Ok(leg),
                Scripted::NoUnit => Err(SendRefused::NoUnit),
                Scripted::Refused => {
                    let mut reply = OpenReply::new(Vec::new());
                    RespWriter::new(reply.reply(), Protocol::Resp2).error("ERR refused");
                    Err(SendRefused::Reply(reply.finish()))
                }
            }
        });
        let mut fan = pin!(fan);
        let mut cx = Context::from_waker(Waker::noop());
        let Poll::Ready(answer) = fan.as_mut().poll(&mut cx) else {
            panic!("a stub window never suspends");
        };
        answer
    };
    (answer, sends, window.settles)
}

/// The windowed send's four exits (ADR-0177 D4), each with the sends it ran and the settles it
/// took: a unit free sends at once; `NoUnit` with a leg out settles the oldest and sends again;
/// `NoUnit` with no leg out, or the codec's refusal with a leg out, is the refusal, answered
/// after one send, never another turn of the loop; and a settle that ends the fan is the
/// answer, with no send after it. A loop that re-sent with nothing out, or settled on the
/// codec's refusal, runs past its script and panics; one that dropped the refusal for a turn,
/// or sent after a `Stop`, reads another shape.
#[test]
fn windowed_send_answers_each_of_its_four_exits() {
    let cells = Cells::new();
    let shared = cells.origin();
    let (answer, sends, settles) = windowed(shared, 0, false, &[Scripted::Sent(7)]);
    assert!(matches!(answer, Ok(Ok(7))), "sent at the first try");
    assert_eq!((sends, settles), (1, 0), "sent at the first try");
    let script = [Scripted::NoUnit, Scripted::Sent(8)];
    let (answer, sends, settles) = windowed(shared, 1, false, &script);
    assert!(matches!(answer, Ok(Ok(8))), "sent after one settle");
    assert_eq!((sends, settles), (2, 1), "sent after one settle");
    let (answer, sends, settles) = windowed(shared, 0, false, &[Scripted::NoUnit]);
    assert!(matches!(answer, Ok(Err(SendRefused::NoUnit))), "no unit, nothing out");
    assert_eq!((sends, settles), (1, 0), "no unit, nothing out");
    let (answer, sends, settles) = windowed(shared, 1, false, &[Scripted::Refused]);
    assert!(matches!(answer, Ok(Err(SendRefused::Reply(_)))), "the codec's refusal, a leg out");
    assert_eq!((sends, settles), (1, 0), "the codec's refusal, a leg out");
    let (answer, sends, settles) = windowed(shared, 1, true, &[Scripted::NoUnit]);
    assert!(matches!(answer, Err(StubStop)), "a settle that stops the fan");
    assert_eq!((sends, settles), (1, 0), "a settle that stops the fan");
}

/// A window whose every receiver stands sends nothing before its oldest leg settles, whatever
/// units its task has free (ADR-0249 D8): two legs over two receivers settle one and send once;
/// over three they send at once.
#[test]
fn a_windowed_send_waits_for_a_receiver() {
    let cells = Cells::new();
    let shared = cells.origin();
    for (held, settled) in [(2, 1), (3, 0)] {
        let script = [Scripted::Sent(9)];
        let (answer, sends, settles) = windowed_over(shared, (2, receivers(held)), false, &script);
        assert!(matches!(answer, Ok(Ok(9))), "two legs over {held} receivers");
        assert_eq!((sends, settles), (1, settled), "two legs over {held} receivers");
    }
}
