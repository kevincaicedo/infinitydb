//! A consumer cell's step routes and turns (ADR-0249 D3, D4), through a real mesh: each result is
//! the peer's answer, drained, so the fabric's credits and the table's routes are read as the plane
//! reads them (I24's ledgers).

use core::num::NonZeroU64;

use inf_fabric::{
    CellFabric, FabricToken, Mesh, MeshConfig, Op, ProgressToken, StreamAction, StreamId,
    StreamResult,
};
use inf_foundation::CellId;
use inf_foundation::bounded::CapCensus;

use super::super::ConnKey;
use super::super::stream_budget::{EntryIndex, OwedStep, Owes};
use super::{PlaneFabric, Returned, StepRoute};

const CREDITS: u32 = 2;
/// Connection slots of the plane's cell.
const CONNS: u32 = 128;

/// A peer's raw handle and the steps it holds unanswered, oldest first.
struct Peer {
    fabric: CellFabric,
    held: Vec<(ProgressToken, StreamId, u64)>,
}

/// A plane on cell 0 of `cells`, two progress credits a pair, and every
/// peer's raw handle to answer it.
fn plane_of(cells: u16) -> (PlaneFabric, Vec<Peer>) {
    let config = MeshConfig { ring_capacity: 16, data_credits: 4, progress_credits: CREDITS };
    let mut handles = Mesh::new(cells, config);
    let peers =
        handles.split_off(1).into_iter().map(|fabric| Peer { fabric, held: Vec::new() }).collect();
    let (census, _mark) = CapCensus::new(CellId(0));
    let (plane, _reserve) =
        PlaneFabric::new(handles.pop().expect("cell 0"), None, CONNS, &census).expect("built");
    (plane, peers)
}

fn conn(slot: u32) -> ConnKey {
    ConnKey { slot, generation: 0 }
}

/// The entry of a connection's step: its index is its own, so a route that
/// loses it reads apart.
fn route(slot: u32) -> StepRoute {
    StepRoute { conn: conn(slot), entry: EntryIndex::for_test(slot + 3) }
}

/// A stream's first Next.
fn next() -> OwedStep {
    OwedStep { stream: stream(), sequence: 0, action: StreamAction::Next }
}

fn stream() -> StreamId {
    StreamId { request_token: FabricToken(1), owner_generation: NonZeroU64::MIN }
}

/// Every turn there is toward `to`, each staging its connection's step, which was its one: the
/// connections that stepped, in order.
fn turns(plane: &mut PlaneFabric, to: CellId) -> Vec<u32> {
    let mut stepped = Vec::new();
    while let Some(turn) = plane.step_turn(to) {
        stepped.push(turn.slot);
        plane.stream_step(&turn, route(turn.slot), next());
        plane.end_step_turn(turn, false);
    }
    stepped
}

fn want(plane: &mut PlaneFabric, to: CellId, slots: &[u32]) {
    for &slot in slots {
        plane.want_step(slot, Owes::for_test(to));
    }
}

/// The peer answers its `answers` oldest steps `Cancelled`, and the plane
/// drains them: each result's route, in order.
fn answer(plane: &mut PlaneFabric, peer: &mut Peer, answers: usize) -> Vec<Option<StepRoute>> {
    plane.flush();
    let held = &mut peer.held;
    peer.fabric.drain(usize::MAX, |_, op| {
        if let Op::StreamStep { progress, stream, sequence, .. } = op {
            held.push((progress, stream, sequence));
        }
    });
    for (progress, stream, sequence) in peer.held.drain(..answers.min(peer.held.len())) {
        peer.fabric.stream_result(CellId(0), progress, stream, sequence, StreamResult::Cancelled);
    }
    deliver(plane, peer)
}

/// A result of `token` the peer sends with no step of it out: a stray.
fn stray(plane: &mut PlaneFabric, peer: &mut Peer, token: u64) -> Vec<Option<StepRoute>> {
    let result = StreamResult::Cancelled;
    peer.fabric.stream_result(CellId(0), ProgressToken(token), stream(), 0, result);
    deliver(plane, peer)
}

/// FABRIC-IN's drain: each result's route is read in the step that
/// returned its credit.
fn deliver(plane: &mut PlaneFabric, peer: &mut Peer) -> Vec<Option<StepRoute>> {
    peer.fabric.flush();
    let mut routed = Vec::new();
    plane.drain(usize::MAX, |_, op, returned| {
        if let Op::StreamResult { .. } = op {
            routed.push(match returned {
                Returned::Step(route) => Some(route),
                Returned::Nothing | Returned::Entry(_) => None,
            });
        }
    });
    routed
}

/// I24 by type (`step_routes_keyed_by_peer`; plant `key_drops_peer`): steps
/// toward every peer of planes of 2 to 64 cells each mint their pair's
/// token 1; every insert is `Vacant`, each result reaches its own
/// connection, and another pair's live token is a stray.
#[test]
fn step_routes_keyed_by_peer() {
    for cells in [2u16, 3, 4, 8, 17, 33, 64] {
        let (mut plane, mut peers) = plane_of(cells);
        want(&mut plane, CellId(1), &[1]);
        assert_eq!(turns(&mut plane, CellId(1)), [1], "a slot toward peer 1");
        if cells > 2 {
            let routed = stray(&mut plane, &mut peers[1], 1);
            assert_eq!(routed, [None], "another pair's live token is a stray, {cells} cells");
            assert_eq!(plane.stray_results(), 1);
        }
        for peer in 2..cells {
            want(&mut plane, CellId(peer), &[u32::from(peer)]);
            assert_eq!(
                turns(&mut plane, CellId(peer)),
                [u32::from(peer)],
                "a slot toward each peer"
            );
        }
        for (at, peer) in peers.iter_mut().enumerate() {
            let routed = answer(&mut plane, peer, 1);
            let slot = u32::try_from(at + 1).expect("a peer");
            assert_eq!(routed, [Some(route(slot))]);
        }
        for peer in 1..cells {
            assert_eq!(plane.steps_out(CellId(peer)), 0, "quiescent, {cells} cells");
        }
    }
}

/// I24, Q9 and Q10 (plants `token_per_conn`, `freed_at_consume`, `cursor_restarts`,
/// `credit_owes_no_pass`, `pass_keeps_flag`): a peer's routes stop at its credits and the steps
/// past them wait with no pass owed; a result owes one; and a connection that wants again as its
/// answer lands steps after every one that waited.
#[test]
fn a_peers_routes_stop_at_its_credits_and_its_connections_step_in_turn() {
    let (mut plane, mut peers) = plane_of(2);
    let peer = CellId(1);
    want(&mut plane, peer, &[1, 2, 3, 70]);
    assert!(plane.begin_steps(), "a step wanted owes the pass");
    assert_eq!(turns(&mut plane, peer), [1, 2], "the peer's two credits");
    assert_eq!(plane.steps_out(peer), CREDITS, "engagement: no credit is free");
    assert!(!plane.steps_owed(), "pass-owed-over-a-spent-credit: the cell would never park");
    let (mut stepped, mut answered) = (Vec::new(), Vec::new());
    for _ in 0..6 {
        let landed = answer(&mut plane, &mut peers[0], 1);
        assert_eq!(plane.steps_out(peer), CREDITS - 1, "route-held-past-its-result");
        assert!(plane.begin_steps(), "credit-owes-its-pass");
        let [Some(at)] = landed[..] else { panic!("one result, one route: {landed:?}") };
        answered.push(at);
        want(&mut plane, peer, &[at.conn.slot]);
        let _ = plane.begin_steps();
        stepped.extend(turns(&mut plane, peer));
    }
    assert_eq!(stepped, [3, 70, 1, 2, 3, 70], "step-out-of-turn: each once before any again");
    assert_eq!(answered, [1, 2, 3, 70, 1, 2].map(route), "each result at its own connection");
    assert_eq!(plane.steps_out(peer), CREDITS, "a returned credit is a step's again");
}

/// A turn's connection with a further step to make keeps its bit, and takes its next turn after
/// the others'; a credit returned beside no bit owes no pass.
#[test]
fn a_connection_with_a_second_step_takes_a_second_turn() {
    let (mut plane, mut peers) = plane_of(2);
    let peer = CellId(1);
    want(&mut plane, peer, &[4, 9]);
    let turn = plane.step_turn(peer).expect("a credit and a step");
    plane.stream_step(&turn, route(4), next());
    plane.end_step_turn(turn, true);
    assert_eq!(turns(&mut plane, peer), [9], "the other connection's turn");
    let _ = answer(&mut plane, &mut peers[0], 2);
    assert_eq!(turns(&mut plane, peer), [4], "second-step-forgotten");
    assert!(plane.begin_steps(), "the wants owed it");
    let _ = answer(&mut plane, &mut peers[0], 1);
    assert!(!plane.steps_owed(), "a credit with no step to stage owes no pass");
}

/// `reply_eager_over_chunk` (FB12's instrument): the owner's replies to a
/// remote origin over one chunk answered whole, and none at or below it.
#[test]
fn a_reply_over_one_chunk_answered_whole_is_counted() {
    let (mut plane, _peers) = plane_of(2);
    let chunk = inf_fabric::limits::REPLY_CHUNK_BYTES_MAX;
    plane.reply(CellId(1), FabricToken(1), &inf_fabric::Outcome::Bytes(&vec![b'x'; chunk]));
    plane.reply(CellId(1), FabricToken(2), &inf_fabric::Outcome::Int(7));
    assert_eq!(plane.eager_over_chunk(), 0, "a reply of one chunk is no eager producer's");
    plane.reply(CellId(1), FabricToken(3), &inf_fabric::Outcome::Bytes(&vec![b'x'; chunk + 1]));
    plane.reply(
        CellId(1),
        FabricToken(4),
        &inf_fabric::Outcome::ErrorReply(&vec![b'e'; chunk + 1]),
    );
    assert_eq!(plane.eager_over_chunk(), 2, "each reply over one chunk counted once");
}
