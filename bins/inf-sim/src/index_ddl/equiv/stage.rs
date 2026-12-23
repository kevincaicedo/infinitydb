//! Where a life's power cut lands, drawn a life, and the act it cuts.

use inf_foundation::CellId;
use inf_foundation::rng::{Entropy, SplitMix64};
use inf_server::BracketPlant;
use inf_store::{AttachState, BackfillPhase, NsId, RebuildRequest};

use super::{
    Act, CELLS, CUT_STEPS, Carried, Clients, Cut, DOCS, INDEXES, Life, Moving, Node, Run,
    SHORT_STORM_COMMANDS, Stormed, argv, below, check, drawn_members, key_of, loaded, rest, storm,
};

/// Documents a walk stage adds to the pool: a tick measures up to 1,024 of a
/// cell's, so a cell holds more than one tick's and a walk is met between two
/// steps.
pub(super) const FILLER: u64 = 2_400;

/// Steps a cut waits past its storm for a walk to begin, and for a
/// checkpoint its stage needs published.
pub(super) const WALK_STEPS_MAX: u64 = 1_600;
/// Steps a cut waits for the edge its stage lands on.
pub(super) const EDGE_STEPS_MAX: u64 = 64;
/// Steps into an open stream a cut is drawn over: about as long as one lasts.
const STREAM_STEPS: usize = 24;
/// Writes after a published checkpoint: the tail its boot replays.
pub(super) const TAIL_COMMANDS: u32 = 40;

/// The stage a power cut is drawn at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Stage {
    /// Nothing in flight: the first check's rest, or a second storm and its
    /// DDL answered.
    Idle,
    /// A step of the second storm, its writes and its DDL outstanding.
    Storm,
    /// A copy walks for a `REBUILD`.
    Walk,
    /// A checkpoint's stream open on a cell, none published.
    Checkpoint,
    /// A checkpoint published on every cell, and a storm's writes after it.
    Tail,
    /// A `Ready` copy closed by a lost bracket, its rebuild asked.
    Lost,
}

/// Every stage, in the draw's order: the fold's rows.
pub(super) const STAGES: [(Stage, &str); 6] = [
    (Stage::Idle, "idle"),
    (Stage::Storm, "storm"),
    (Stage::Walk, "walk"),
    (Stage::Checkpoint, "ckpt"),
    (Stage::Tail, "tail"),
    (Stage::Lost, "lost"),
];

/// Whether some cell's copy of the index `at` walks.
fn walks(node: &Node, ns: NsId, at: usize) -> bool {
    (0..usize::from(CELLS)).any(|cell| {
        let ks = node.plane(cell).keyspace();
        let Some(spec) = ks.idx_registry().get(ns, INDEXES[at].name.as_bytes()) else {
            return false;
        };
        ks.idx_backfill_progress()
            .iter()
            .any(|row| row.id == spec.id && row.phase == BackfillPhase::Walking)
    })
}

/// Whether `reached` holds of the node within `steps_max` steps; `None` is a
/// red.
pub(super) fn waited(
    run: &mut Run<'_>,
    node: &mut Node,
    steps_max: u64,
    reached: impl Fn(&Node) -> bool,
) -> Option<bool> {
    for _ in 0..steps_max {
        if reached(node) {
            return Some(true);
        }
        if !run.step(node) {
            return None;
        }
    }
    Some(reached(node))
}

/// The checkpoints each cell has published since its boot: a stage's own are
/// those past the first storm's.
pub(super) type Published = [u64; CELLS as usize];

pub(super) fn published(node: &Node) -> Published {
    std::array::from_fn(|cell| node.plane(cell).manifest_stats().map_or(0, |s| s.published))
}

/// Cells whose stream is open, and cells that published a checkpoint past
/// `before`'s.
pub(super) fn checkpoints(node: &Node, before: &Published) -> (usize, usize) {
    let open = |cell: &usize| {
        node.plane(*cell).durable_stats().is_some_and(|stats| stats.ckpt_in_progress == 1)
    };
    let past = published(node).iter().zip(before).filter(|(now, before)| now > before).count();
    ((0..usize::from(CELLS)).filter(open).count(), past)
}

/// Whether the first storm's checkpoint, if one was begun, has ended on every
/// cell, so the stage's request begins its own.
pub(super) fn no_stream_open(run: &mut Run<'_>, node: &mut Node) -> Option<bool> {
    waited(run, node, WALK_STEPS_MAX, |node| checkpoints(node, &published(node)).0 == 0)
}

/// A drawn step of an open stream, while no cell has published it: the window
/// may close first.
fn inside_a_checkpoint(run: &mut Run<'_>, node: &mut Node, clients: &mut Clients) -> Option<bool> {
    if !no_stream_open(run, node)? {
        return Some(false);
    }
    let before = published(node);
    clients.ddl.send(node, &[b"INF.CKPT"]);
    let inside = |node: &Node| matches!(checkpoints(node, &before), (1.., 0));
    if !waited(run, node, EDGE_STEPS_MAX, inside)? {
        return Some(false);
    }
    for _ in 0..below(&mut run.rng, STREAM_STEPS) {
        if !inside(node) {
            break;
        }
        if !run.step(node) {
            return None;
        }
    }
    Some(inside(node))
}

/// A write whose bracket one cell loses: every copy it takes part in closes
/// and its rebuild is asked, the cut at the first step that shows one.
fn lost(run: &mut Run<'_>, node: &mut Node, clients: &mut Clients, ns: NsId) -> Option<bool> {
    let cell = below(&mut run.rng, usize::from(CELLS));
    node.plane_mut(cell).plant_index_bracket(BracketPlant::TokenLost);
    let owner = CellId(u16::try_from(cell).expect("a cell"));
    let owned: Vec<Vec<u8>> =
        (0..DOCS).map(key_of).filter(|key| run.router.is_local(key, owner)).collect();
    let key = &owned[below(&mut run.rng, owned.len())];
    let document = format!("{{{}}}", drawn_members(&mut run.rng).join(","));
    // Sent on the cell's own connection, where the write is its pump's, whose
    // bracket the plant loses; delivered whole and with no pad, so the wait is
    // for the loss and not for the write's bytes.
    let delivery = node.nets[cell].borrow_mut().deliver_whole();
    clients.writers[cell].send(node, &[b"JSON.SET", key, b"$", document.as_bytes()]);
    let landed = waited(run, node, EDGE_STEPS_MAX, |node| {
        let ks = node.plane(cell).keyspace();
        INDEXES.iter().filter_map(|index| ks.idx_registry().get(ns, index.name.as_bytes())).any(
            |spec| {
                matches!(ks.idx_phase(ns, spec.id), Some(AttachState::Vetoed(_)))
                    && ks
                        .idx_rebuild_request(ns, spec.id)
                        .is_some_and(|r| r != RebuildRequest::None)
            },
        )
    });
    node.nets[cell].borrow_mut().restore_delivery(delivery);
    landed
}

/// The second storm's own check, its DDL answered and its index served again:
/// the cut rebuilds the tree it moved before the second check. The cursors the
/// life keeps are the cut's, so none is asked here; `false` is a red.
fn second_storm_holds(
    run: &mut Run<'_>,
    node: &mut Node,
    clients: &mut Clients,
    life: &mut Life,
    ns: NsId,
) -> bool {
    let row = "the second storm";
    rest(run, node, ns, row)
        && check(run, node, clients, life, (ns, row, &Carried::default())).is_some()
}

/// A seed's stage, by a mix of it apart from the run's draws: a change that
/// moves a life's steps moves where its cut lands, never the stage a seed of
/// the corpus is kept for.
pub(super) fn drawn(seed: u64) -> usize {
    below(&mut SplitMix64::new(seed ^ 0x57A6_E0C7), STAGES.len())
}

/// The life run to its cut's stage: whether the cut lands inside the stage's
/// window, or where the life stood once that passed. `None` is a red.
pub(super) fn run_to(
    run: &mut Run<'_>,
    node: &mut Node,
    clients: &mut Clients,
    life: &mut Life,
    (stage, ns): (Stage, NsId),
) -> Option<bool> {
    if stage == Stage::Walk {
        let keys = (DOCS..DOCS + FILLER).map(key_of);
        let sets: Vec<_> = keys.map(|key| argv(&[b"JSON.SET", &key, b"$", b"{}"])).collect();
        loaded(run, node, &mut clients.writers[0], &sets)?;
        life.filler = FILLER;
    }
    let moved = below(&mut run.rng, INDEXES.len());
    let drawn_act = [Act::None, Act::Rebuild, Act::Recreate][below(&mut run.rng, 3)];
    let act = if stage == Stage::Walk { Act::Rebuild } else { drawn_act };
    let mut stormed = |run: &mut Run<'_>, node: &mut Node, cut| {
        let moving = Moving::of(act, ns, &INDEXES[moved]);
        storm(run, node, clients, life, (SHORT_STORM_COMMANDS, moving, cut))
    };
    match stage {
        Stage::Idle if act == Act::None => Some(true),
        Stage::Idle => {
            stormed(run, node, Cut::Answered)?;
            life.checks_owed += 1;
            second_storm_holds(run, node, clients, life, ns).then_some(true)
        }
        Stage::Storm => {
            let steps = run.rng.next_u64() % CUT_STEPS;
            stormed(run, node, Cut::Within(steps)).map(|end| end == Stormed::ToCut)
        }
        Stage::Walk => {
            let walking = move |node: &Node| walks(node, ns, moved);
            stormed(run, node, Cut::At(&walking))?;
            waited(run, node, WALK_STEPS_MAX, walking)
        }
        Stage::Checkpoint => inside_a_checkpoint(run, node, clients),
        Stage::Tail => {
            let ended = no_stream_open(run, node)?;
            let before = published(node);
            clients.ddl.send(node, &[b"INF.CKPT"]);
            let all = |node: &Node| checkpoints(node, &before).1 == usize::from(CELLS);
            let published = ended && waited(run, node, WALK_STEPS_MAX, all)?;
            let still = Moving::of(Act::None, ns, &INDEXES[moved]);
            storm(run, node, clients, life, (TAIL_COMMANDS, still, Cut::Answered))?;
            Some(published)
        }
        Stage::Lost => lost(run, node, clients, ns),
    }
}
