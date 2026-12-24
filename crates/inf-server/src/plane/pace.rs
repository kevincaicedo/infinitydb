//! What an origin holds back of a tiered namespace's commands (ADR-0255 D3):
//! the [`Pace`] each goes to its owner at, and the command that stays with its
//! connection until the next reply.
//!
//! An op keeps its credit and its bytes until its reply, and in a tiered
//! namespace a reply may wait for the device: a blob write's for its extent, a
//! read's for an extent's bytes, and any command's behind such a one of its
//! own connection. So each of the three is bounded here, and what they may
//! hold together leaves credits for a connection that has nothing out.

use inf_store::{BlobThreshold, TieredTable};
use inf_wire::CommandMeta;

use super::dispatch::Window;
use super::pair::Pace;
use super::*;

/// The threshold of the tiered namespace `ns`, read at this cell; `None` for a
/// namespace that has no extents.
pub(super) fn extents_from(ks: &Keyspace, ns: NsId) -> Option<BlobThreshold> {
    ks.tiered_store(ns).map(|table| TieredTable::blob_config(table).threshold())
}

/// The pace at which `argv` goes to its one owner `to`, from a connection owed
/// `window`; `None` where its connection waits for its next reply first.
/// `extents` is its namespace's threshold: a namespace without one is paced by
/// credits and bytes alone.
#[inline]
pub(super) fn to_owner(
    fabric: &RefCell<PlaneFabric>,
    window: &Window<'_>,
    to: CellId,
    extents: Option<BlobThreshold>,
    (meta, argv): (&CommandMeta, &[&[u8]]),
) -> Option<Pace> {
    let Some(threshold) = extents else { return Some(Pace::First) };
    let reads = meta.reads.of_value(argv);
    let blob = tiered::writes_blob_by_arguments(meta.value, argv, threshold);
    // With the half free and nobody waiting, whether the connection has an op
    // out there decides nothing now, and it is not asked. Should the frame's
    // bytes not fit, the op waits as a follower, which is asked again at its
    // turn.
    if !blob && fabric.borrow().clear_toward(to) {
        return Some(if reads { Pace::Read } else { Pace::Follower });
    }
    beside_others(&fabric.borrow(), window, to, blob, reads)
}

/// [`to_owner`] where the pair is not clear, or for a blob write.
#[cold]
#[inline(never)]
fn beside_others(
    fabric: &PlaneFabric,
    window: &Window<'_>,
    to: CellId,
    blob: bool,
    reads: bool,
) -> Option<Pace> {
    // Canary: a command behind its connection's own asks for nothing more.
    let follows = !cfg!(inf_canary_follower_takes_all) && window.unreplied_at(fabric, to);
    if follows && !fabric.half_free(to) {
        return None;
    }
    Some(match (blob, follows) {
        (true, true) => Pace::BlobFollower,
        (true, false) => Pace::Blob,
        (false, true) => Pace::Follower,
        // Canary: a first read of a value asks for nothing more.
        (false, false) if reads && !cfg!(inf_canary_reads_take_all) => Pace::Read,
        (false, false) => Pace::First,
    })
}
