//! Where a life's power cut lands, drawn a life, and the act it cuts.

use inf_foundation::rng::{Entropy, SplitMix64};
use inf_store::{BackfillPhase, NsId};

use super::{
    Act, CELLS, CUT_STEPS, Clients, Cut, DOCS, INDEXES, Life, Moving, Node, Run,
    SHORT_STORM_COMMANDS, Stormed, argv, below, key_of, loaded, storm,
};

/// Documents a walk stage adds to the pool: a tick measures up to 1,024 of a
/// cell's, so a cell holds more than one tick's and a walk is met between two
/// steps.
pub(super) const FILLER: u64 = 2_400;

/// Steps a cut waits past its storm for a walk to begin.
const WALK_STEPS_MAX: u64 = 1_600;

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
}

/// Every stage, in the draw's order: the fold's rows.
pub(super) const STAGES: [(Stage, &str); 3] =
    [(Stage::Idle, "idle"), (Stage::Storm, "storm"), (Stage::Walk, "walk")];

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

pub(super) fn drawn(rng: &mut SplitMix64) -> usize {
    below(rng, STAGES.len())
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
        Stage::Idle => stormed(run, node, Cut::Answered).map(|_| true),
        Stage::Storm => {
            let steps = run.rng.next_u64() % CUT_STEPS;
            stormed(run, node, Cut::Within(steps)).map(|end| end == Stormed::ToCut)
        }
        Stage::Walk => {
            let walking = move |node: &Node| walks(node, ns, moved);
            if stormed(run, node, Cut::At(&walking))? == Stormed::ToCut {
                return Some(true);
            }
            for _ in 0..WALK_STEPS_MAX {
                if !run.step(node) {
                    return None;
                }
                if walking(node) {
                    return Some(true);
                }
            }
            Some(false)
        }
    }
}
