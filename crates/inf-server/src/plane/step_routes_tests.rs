//! A consumer cell's step routes (ADR-0229 D3, D4), through a real mesh: each result is the peer's
//! answer, drained, so the fabric's credits and the table's routes are read as the plane reads them
//! (I24's ledgers).

use core::num::NonZeroU64;

use inf_fabric::{
    CellFabric, FabricToken, Mesh, MeshConfig, Op, ProgressToken, StreamAction, StreamId,
    StreamResult,
};
use inf_foundation::CellId;
use inf_foundation::bounded::CapCensus;

use super::super::ConnKey;
use super::super::stream_budget::{EntryIndex, OwedStep};
use super::{PlaneFabric, Returned, Routed, StepPaced, StepRoute, StepTurn};

const CREDITS: u32 = 2;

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
        PlaneFabric::new(handles.pop().expect("cell 0"), &census).expect("built");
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

fn fresh(plane: &mut PlaneFabric, to: CellId, slot: u32) -> Result<(), StepPaced> {
    plane.stream_step(StepTurn::Fresh(to), route(slot), next())
}

/// The peer answers its `answers` oldest steps `Cancelled`, and the plane
/// drains them: each result's route, in order.
fn answer(plane: &mut PlaneFabric, peer: &mut Peer, answers: usize) -> Vec<Option<Routed>> {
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
fn stray(plane: &mut PlaneFabric, peer: &mut Peer, token: u64) -> Vec<Option<Routed>> {
    let result = StreamResult::Cancelled;
    peer.fabric.stream_result(CellId(0), ProgressToken(token), stream(), 0, result);
    deliver(plane, peer)
}

/// FABRIC-IN's drain: each result's route is read in the step that
/// returned its credit.
fn deliver(plane: &mut PlaneFabric, peer: &mut Peer) -> Vec<Option<Routed>> {
    peer.fabric.flush();
    let mut routed = Vec::new();
    plane.drain(usize::MAX, |_, op, returned| {
        if let Op::StreamResult { .. } = op {
            routed.push(match returned {
                Returned::Step(routed) => Some(routed),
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
        fresh(&mut plane, CellId(1), 1).expect("a slot toward peer 1");
        if cells > 2 {
            let routed = stray(&mut plane, &mut peers[1], 1);
            assert_eq!(routed, [None], "another pair's live token is a stray, {cells} cells");
            assert_eq!(plane.stray_results(), 1);
        }
        for peer in 2..cells {
            fresh(&mut plane, CellId(peer), u32::from(peer)).expect("a slot toward each peer");
        }
        for (at, peer) in peers.iter_mut().enumerate() {
            let routed = answer(&mut plane, peer, 1);
            let slot = u32::try_from(at + 1).expect("a peer");
            assert_eq!(routed, [Some(Routed { route: route(slot), grant: false })]);
        }
        for peer in 1..cells {
            assert_eq!(plane.steps_for_sim(CellId(peer)), (0, 0, 0), "quiescent, {cells} cells");
        }
    }
}

/// I24, I26, I32 (plants `token_per_conn`, `step_barges`,
/// `result_grants_none`): a peer's routes stop at its credits; pumps past
/// them wait in the order they asked; a result grants the head; no fresh
/// step passes a waiter; at quiescence nothing waits or is granted.
#[test]
fn a_peers_routes_stop_at_its_credits_and_its_waiters_stage_in_order() {
    let (mut plane, mut peers) = plane_of(2);
    let peer = CellId(1);
    fresh(&mut plane, peer, 1).expect("first slot");
    fresh(&mut plane, peer, 2).expect("second slot");
    assert_eq!(fresh(&mut plane, peer, 3), Err(StepPaced), "no third slot");
    plane.join_step(peer);
    assert_eq!(fresh(&mut plane, peer, 4), Err(StepPaced), "behind a waiter");
    plane.join_step(peer);
    assert_eq!(plane.steps_for_sim(peer), (2, 2, 0), "engagement: two pumps wait");
    let first = answer(&mut plane, &mut peers[0], 1);
    assert_eq!(first, [Some(Routed { route: route(1), grant: true })], "granted to the head");
    assert_eq!(fresh(&mut plane, peer, 5), Err(StepPaced), "a fresh step waits behind the list");
    let grant = plane.claim_step(peer).expect("the head claims its grant");
    plane.stream_step(StepTurn::Granted(grant), route(3), next()).expect("a grant stages");
    assert_eq!(plane.claim_step(peer).map(|_| ()), None, "one grant a freed slot");
    let rest = answer(&mut plane, &mut peers[0], 2);
    assert_eq!(rest[0], Some(Routed { route: route(2), grant: true }), "granted to the head");
    assert_eq!(
        rest[1],
        Some(Routed { route: route(3), grant: false }),
        "each at its own connection"
    );
    let grant = plane.claim_step(peer).expect("the second waiter claims");
    plane.stream_step(StepTurn::Granted(grant), route(4), next()).expect("a grant stages");
    let last = answer(&mut plane, &mut peers[0], 1);
    assert_eq!(last, [Some(Routed { route: route(4), grant: false })], "the last step answered");
    assert_eq!(plane.steps_for_sim(peer), (0, 0, 0), "quiescent: no route, waiter or grant");
}

/// A waiter dropped after its wake, before its claim, gives its offer back
/// when no waiter is left to take the list's baton.
#[test]
fn a_waiter_dropped_unclaimed_returns_its_offer() {
    let (mut plane, mut peers) = plane_of(2);
    let peer = CellId(1);
    fresh(&mut plane, peer, 1).expect("first slot");
    fresh(&mut plane, peer, 2).expect("second slot");
    plane.join_step(peer);
    answer(&mut plane, &mut peers[0], 1);
    assert_eq!(plane.steps_for_sim(peer), (1, 0, 1), "offered, unclaimed");
    plane.leave_step_wait(peer);
    assert_eq!(plane.steps_for_sim(peer), (1, 0, 0), "the offer returned");
    fresh(&mut plane, peer, 3).expect("the slot stages fresh");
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

/// I26: the one slot free is the grant's while its waiter has not claimed
/// it, though no pump waits unoffered: a fresh step is paced, and the grant
/// then stages.
#[test]
fn a_fresh_step_never_takes_the_slot_a_grant_holds() {
    let (mut plane, mut peers) = plane_of(2);
    let peer = CellId(1);
    fresh(&mut plane, peer, 1).expect("first slot");
    fresh(&mut plane, peer, 2).expect("second slot");
    plane.join_step(peer);
    answer(&mut plane, &mut peers[0], 1);
    assert_eq!(plane.steps_for_sim(peer), (1, 0, 1), "engagement: one slot free, and granted");
    assert_eq!(fresh(&mut plane, peer, 3), Err(StepPaced), "step-past-the-grants");
    let grant = plane.claim_step(peer).expect("the waiter claims its grant");
    plane.stream_step(StepTurn::Granted(grant), route(4), next()).expect("a grant stages");
    answer(&mut plane, &mut peers[0], 2);
    assert_eq!(plane.steps_for_sim(peer), (0, 0, 0), "quiescent: no route, waiter or grant");
}

/// I32 (plant `grant_only_at_result`): a fresh step stages while the free
/// slots exceed the grants given, a grant offered and unclaimed beside it;
/// no pump waits beside a slot free beyond the grants.
#[test]
fn a_fresh_step_stages_beside_a_grant_while_a_slot_is_free() {
    let (mut plane, mut peers) = plane_of(2);
    let peer = CellId(1);
    fresh(&mut plane, peer, 1).expect("first slot");
    fresh(&mut plane, peer, 2).expect("second slot");
    plane.join_step(peer);
    answer(&mut plane, &mut peers[0], 1);
    answer(&mut plane, &mut peers[0], 1);
    assert_eq!(plane.steps_for_sim(peer), (0, 0, 1), "engagement: a grant given, two slots free");
    let staged = fresh(&mut plane, peer, 3);
    assert_eq!(staged, Ok(()), "a slot free beyond the grants stages fresh");
    let grant = plane.claim_step(peer).expect("the waiter claims its grant");
    plane.stream_step(StepTurn::Granted(grant), route(4), next()).expect("a grant stages");
    answer(&mut plane, &mut peers[0], 2);
    assert_eq!(plane.steps_for_sim(peer), (0, 0, 0), "quiescent: no route, waiter or grant");
}
