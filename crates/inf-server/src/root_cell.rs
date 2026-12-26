//! The cell's root as types: what commands the root lane and lands its
//! frames (ADR-0225 D5). A commander hands the lane a descriptor,
//! [`RootCommand`], never a batch's bytes. The cell's fix, [`CellFix`],
//! states the batch when the frame's content is fixed, from the fold and the
//! cell's facts as they stand then, and keeps that value until the batch is
//! whole in the frame: no slice of the build reads a fact again. The cell's
//! hands, [`CellHands`], judge a sealed frame by the fold it lands on and
//! land it there.
//!
//! | Descriptor | Its batch | Stated from |
//! |---|---|---|
//! | `Own` | `own`, a frame alone | the descriptor |
//! | `Counted` | `counted`, then a run of the open's owed edits | the descriptor; as `Owed` |
//! | `Owed` | a run of the open's owed edits: each `drop`, then each `create` | below |
//! | `Segment` | `segment` | the descriptor |
//! | `Commit` | a `ckpt` a section the walk held whole | the image's receipt; below |
//!
//! An owed `create` states the first position past the tail's durable end,
//! read once a batch. An owed `drop` lists its section's sealed objects that
//! no edit named, the oldest `ROOT_LIST_ITEMS_MAX` of them, less each one a
//! `ckpt` of that section stated ahead of it adds. A commit holds one `ckpt`
//! for each section its walk held whole that the commanded prefix holds
//! live: it adds the image, drops each image the section names beside it,
//! and states the greater of the image's begin and the section's own start.
//!
//! The commanded prefix of a batch is the fold and the batches stated ahead
//! of it at the same fix. One frame is in flight and only an idle lane
//! fixes one, so every batch commanded before those has landed, and those
//! land with it.
//!
//! The invariants:
//!
//! - A stated field is stamped once: [`RootAsk::State`] alone reads the
//!   fold and the cell's facts, and every slice is lent the value kept. Held
//!   by this module's one reader of [`RootSources`], and by the test that
//!   moves every fact between two slices and compares the frame's bytes.
//! - A batch that did not join its frame is stated again at the next fix,
//!   and the earlier value is dropped unread: a fix follows a build whose
//!   every batch joined, so what is kept then is the last frame's.
//! - What is kept is bounded by one frame's content and one batch more,
//!   `ROOT_FIX_KEPT_MAX` batches inside the codec's rows.
//! - An add reaches a `ckpt` from a receipt alone: the commit's descriptor
//!   holds its [`CoveredImage`], and the fix asks the add of it.

#[cfg(test)]
#[path = "root_cell_tests.rs"]
mod root_cell_tests;

use std::cell::RefCell;

use inf_foundation::KeyHashId;
use inf_log::limits::ROOT_LIST_ITEMS_MAX;
use inf_log::root::{
    ListRefused, ObjectKind, ObjectList, ObjectRef, PastFrame, ROOT_FORMAT_EPOCH, RootBatch,
    RootDecodeError, RootEdit, RootEpoch, RootFold, RootFrame, RootSection, SectionId,
};
use inf_log::{Lsn, NsId};
use inf_runtime::IoOp;

use crate::ckpt::CoveredImage;
use crate::durable::ImageEnd;
use crate::limits::ROOT_FIX_KEPT_MAX;
use crate::root_lane::{RootAsk, RootFix, RootFraming, RootHands, RootStop};

/// A run of the open's owed edits: `edits` of them from the `from`-th on,
/// in the order an open owes them, each `drop` by its section's id and then
/// each `create` by its own (ADR-0225 D4).
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(crate) struct OwedRun {
    pub(crate) from: u32,
    pub(crate) edits: u32,
}

/// One edit an open owes its root: what `META` holds and the fold lacks.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(crate) enum OwedEdit {
    /// A tombstoned section the fold holds live, and the tail's end it
    /// ended at.
    Drop { section: SectionId, end: Lsn },
    /// A cataloged durable namespace with no section in the fold.
    Create { section: SectionId, namespace: NsId, partition: u32 },
}

/// A commit's descriptor: the image the gate covered, its end, the clock
/// floor of its sections and its walk's watermark. The image's begin is the
/// start its `ckpt`s state.
#[derive(Debug)]
pub(crate) struct RootCommit {
    image: CoveredImage,
    /// The last durable seq staged when the image's footer was pushed.
    end: ImageEnd,
    floor_unix_ms: u64,
    /// The tier address below which the walk's refs lie: a sealed file
    /// whose base is below it is the commit's to add.
    watermark: u64,
}

const _: () = assert!(size_of::<RootCommit>() == 48, "a commit's descriptor is 48 B");

impl RootCommit {
    /// The descriptor of the commit of `image`.
    pub(crate) fn new(
        image: CoveredImage,
        end: ImageEnd,
        floor_unix_ms: u64,
        watermark: u64,
    ) -> RootCommit {
        RootCommit { image, end, floor_unix_ms, watermark }
    }

    /// The image, for the landing and for a command the lane did not take.
    pub(crate) fn image(&self) -> &CoveredImage {
        &self.image
    }

    pub(crate) fn end(&self) -> ImageEnd {
        self.end
    }

    pub(crate) fn watermark(&self) -> u64 {
        self.watermark
    }
}

/// The cell's descriptor of a commanded batch: what the lane's ring holds
/// from the command to the landing. A list is in none: the fix reads it.
#[derive(Debug)]
pub(crate) enum RootCommand {
    /// The life's `own`: the epoch it states is its frame's.
    Own {
        epoch: RootEpoch,
        nonce: [u8; 16],
        key_hash: KeyHashId,
    },
    /// The open's `counted`, with the first run of its owed edits.
    Counted {
        epoch: RootEpoch,
        end: Lsn,
        run: OwedRun,
    },
    /// A further run of the open's owed edits, behind `counted`'s.
    Owed(OwedRun),
    /// The tail's segments are named below `upto`.
    Segment {
        upto: Lsn,
    },
    Commit(RootCommit),
}

impl RootCommand {
    /// How the batch is commanded: an `own` and each batch of an open are
    /// a frame alone (ADR-0225 D4), and the rest share theirs.
    pub(crate) fn framing(&self) -> RootFraming {
        match self {
            RootCommand::Own { .. } | RootCommand::Counted { .. } | RootCommand::Owed(_) => {
                RootFraming::Alone
            }
            RootCommand::Segment { .. } | RootCommand::Commit(_) => RootFraming::Joins,
        }
    }

    /// The edits the descriptor itself counts; `None` for a commit, whose
    /// count is its commander's: the sections its walk held that the
    /// commanded prefix holds live.
    pub(crate) fn edits(&self) -> Option<u32> {
        match self {
            RootCommand::Own { .. } | RootCommand::Segment { .. } => Some(1),
            RootCommand::Counted { run, .. } => run.edits.checked_add(1),
            RootCommand::Owed(run) => Some(run.edits),
            RootCommand::Commit(_) => None,
        }
    }
}

/// The cell's facts a batch is stated from. The fix reads them when a
/// frame's content is fixed and at no slice of its build, so an
/// implementation answers as the cell stands at the call.
pub(crate) trait RootSources {
    /// The first tail position past the tail's durable end: the start a
    /// `create` states (ADR-0220 D2).
    fn create_start(&self) -> Lsn;
    /// The open's owed edit at `index` of its order, each `drop` and then
    /// each `create`; `None` at the count and past it.
    fn owed(&self, index: u32) -> Option<OwedEdit>;
    /// Hands `take` each sealed object of `section` that no edit named, the
    /// oldest first.
    fn sealed_unnamed(&self, section: SectionId, take: &mut dyn FnMut(ObjectRef));
    /// Hands `take` each section the committing walk held whole.
    fn walked(&self, take: &mut dyn FnMut(SectionId));
}

/// A list's place among its batch's objects.
#[derive(Copy, Clone, Debug)]
struct Span {
    begin: usize,
    end: usize,
}

impl Span {
    fn of(self, objects: &[ObjectRef]) -> &[ObjectRef] {
        objects.get(self.begin..self.end).unwrap_or(&[])
    }
}

/// One edit as it was stated: its scalars, and its lists as spans of its
/// batch's objects.
#[derive(Clone, Debug)]
enum Stated {
    /// `own`, `counted` and `segment`: no list, and nothing a batch behind
    /// it reads.
    Plain(RootEdit<'static>),
    Create {
        section: SectionId,
        start: Lsn,
        namespace: NsId,
        partition: u32,
    },
    Ckpt {
        section: SectionId,
        start: Lsn,
        floor_unix_ms: u64,
        adds: Span,
        drops: Span,
    },
    Drop {
        section: SectionId,
        end: Lsn,
        drops: Span,
    },
}

/// Why a stated value is no batch.
#[derive(Copy, Clone, Debug)]
enum Unstated {
    List(ListRefused),
    Frame(PastFrame),
}

impl Stated {
    fn edit<'a>(&self, objects: &'a [ObjectRef]) -> Result<RootEdit<'a>, Unstated> {
        let list = |span: Span| ObjectList::new(span.of(objects)).map_err(Unstated::List);
        Ok(match *self {
            Stated::Plain(edit) => edit,
            Stated::Create { section, start, namespace, partition } => {
                RootEdit::Create { section, start, namespace, partition }
            }
            Stated::Ckpt { section, start, floor_unix_ms, adds, drops } => RootEdit::Ckpt {
                section,
                start,
                floor_unix_ms,
                adds: list(adds)?,
                drops: list(drops)?,
            },
            Stated::Drop { section, end, drops } => {
                RootEdit::Drop { section, end, drops: list(drops)? }
            }
        })
    }
}

/// The commanded prefix a batch is stated against: the fold, and the
/// batches stated ahead of it at the same fix.
struct Prefix<'a> {
    fold: &'a RootFold,
    ahead: &'a [Kept],
}

impl Prefix<'_> {
    /// A section's start where the prefix holds it live.
    fn start(&self, section: SectionId) -> Option<Lsn> {
        let mut start = self.fold.section(section).map(RootSection::start);
        for stated in self.ahead.iter().flat_map(|kept| &kept.edits) {
            match *stated {
                Stated::Create { section: made, start: at, .. } if made == section => {
                    start = Some(at);
                }
                Stated::Ckpt { section: moved, start: at, .. } if moved == section => {
                    start = start.map(|_| at);
                }
                Stated::Drop { section: ended, .. } if ended == section => start = None,
                Stated::Plain(_)
                | Stated::Create { .. }
                | Stated::Ckpt { .. }
                | Stated::Drop { .. } => {}
            }
        }
        start
    }

    /// Whether a `ckpt` of `section` ahead adds `object`: a file a commit
    /// took is named from its command.
    fn adds(&self, section: SectionId, object: ObjectRef) -> bool {
        let mut ahead = self.ahead.iter().filter_map(|kept| kept.adds_to(section));
        ahead.any(|adds| adds.binary_search(&object).is_ok())
    }

    /// The images the prefix's `section` names, ascending: the one the last
    /// commit ahead adds, which drops every other, or the fold's. Read of
    /// the fold alone, a second commit in one frame would leave the first
    /// one's image named beside its own, and no later open takes two.
    fn images(&self, section: SectionId) -> impl Iterator<Item = ObjectRef> + '_ {
        let ahead = self.ahead.iter().rev().find_map(|kept| kept.adds_to(section));
        let landed = self.fold.section(section).filter(|_| ahead.is_none());
        let landed = landed.into_iter().flat_map(RootSection::objects);
        let named = ahead.into_iter().flatten().copied().chain(landed);
        named.take_while(|object| object.kind == ObjectKind::Image)
    }
}

/// A batch as it was stated: owned, so nothing it holds moves with the
/// cell between the fix and the batch's last slice.
#[derive(Debug, Default)]
struct Kept {
    edits: Vec<Stated>,
    /// Every list of the batch's edits, one behind another.
    objects: Vec<ObjectRef>,
}

impl Kept {
    /// States the batch `command` commands, as the prefix and the cell's
    /// facts stand at this call.
    fn stated(
        command: &RootCommand,
        prefix: &Prefix<'_>,
        sources: &impl RootSources,
        stats: &mut RootFixStats,
    ) -> Kept {
        let mut kept = Kept::default();
        match *command {
            RootCommand::Own { epoch, nonce, key_hash } => {
                let format = ROOT_FORMAT_EPOCH;
                kept.edits.push(Stated::Plain(RootEdit::Own { epoch, nonce, format, key_hash }));
            }
            RootCommand::Counted { epoch, end, run } => {
                kept.edits.push(Stated::Plain(RootEdit::Counted { epoch, end }));
                kept.owed(run, prefix, sources, stats);
            }
            RootCommand::Owed(run) => kept.owed(run, prefix, sources, stats),
            RootCommand::Segment { upto } => {
                kept.edits.push(Stated::Plain(RootEdit::Segment { upto }));
            }
            RootCommand::Commit(ref commit) => kept.commit(commit, prefix, sources),
        }
        kept
    }

    /// A run of owed edits. Every `create` of the batch states one start.
    fn owed(
        &mut self,
        run: OwedRun,
        prefix: &Prefix<'_>,
        sources: &impl RootSources,
        stats: &mut RootFixStats,
    ) {
        let start = sources.create_start();
        for index in run.from..run.from.saturating_add(run.edits) {
            let Some(owed) = sources.owed(index) else { break };
            match owed {
                OwedEdit::Drop { section, end } => {
                    let drops = self.unnamed(section, prefix, sources, stats);
                    self.edits.push(Stated::Drop { section, end, drops });
                }
                OwedEdit::Create { section, namespace, partition } => {
                    self.edits.push(Stated::Create { section, start, namespace, partition });
                }
            }
        }
    }

    /// A `drop`'s list: the section's sealed objects that no edit named,
    /// the oldest that fit the list row, less each one a `ckpt` ahead adds.
    /// The rest are counted, and are their deleter's to remove by the
    /// directory.
    fn unnamed(
        &mut self,
        section: SectionId,
        prefix: &Prefix<'_>,
        sources: &impl RootSources,
        stats: &mut RootFixStats,
    ) -> Span {
        let begin = self.objects.len();
        let mut list = Vec::new();
        let mut unlisted = 0u64;
        sources.sealed_unnamed(section, &mut |object| {
            if prefix.adds(section, object) {
                return;
            }
            if list.len() < ROOT_LIST_ITEMS_MAX as usize {
                list.push(object);
            } else {
                unlisted = unlisted.saturating_add(1);
            }
        });
        // A list ascends strictly by kind, then name.
        list.sort_unstable();
        list.dedup();
        self.objects.append(&mut list);
        stats.drops_unlisted = stats.drops_unlisted.saturating_add(unlisted);
        Span { begin, end: self.objects.len() }
    }

    /// A commit's `ckpt`s: one a walked section the prefix holds live.
    fn commit(&mut self, commit: &RootCommit, prefix: &Prefix<'_>, sources: &impl RootSources) {
        let image = commit.image.root_add().object();
        let begin = commit.image.begin();
        sources.walked(&mut |section| {
            // A section whose `drop` is ahead is not live: no edit for it.
            let Some(own) = prefix.start(section) else { return };
            // A section created inside the walk states a later start than
            // the image's begin, and its records below that start are no
            // section's. The plant states the begin for every section.
            let start = if cfg!(inf_canary_ckpt_start_by_begin) { begin } else { begin.max(own) };
            let adds = self.list([image]);
            let drops = self.list(prefix.images(section).filter(|named| *named != image));
            let floor_unix_ms = commit.floor_unix_ms;
            self.edits.push(Stated::Ckpt { section, start, floor_unix_ms, adds, drops });
        });
    }

    /// What the batch's `ckpt` of `section` adds; `None` where it has none.
    fn adds_to(&self, section: SectionId) -> Option<&[ObjectRef]> {
        self.edits.iter().find_map(|stated| match *stated {
            Stated::Ckpt { section: named, adds, .. } if named == section => {
                Some(adds.of(&self.objects))
            }
            Stated::Plain(_)
            | Stated::Create { .. }
            | Stated::Ckpt { .. }
            | Stated::Drop { .. } => None,
        })
    }

    /// Keeps `objects`, which ascend strictly, as one list.
    fn list(&mut self, objects: impl IntoIterator<Item = ObjectRef>) -> Span {
        let begin = self.objects.len();
        self.objects.extend(objects);
        Span { begin, end: self.objects.len() }
    }

    /// Lends the batch to `take`. Each list is checked again here, a pass
    /// over its items a call: a stated limit of the codec's constructor.
    fn lend<R>(&self, take: impl FnOnce(&RootBatch<'_>) -> R) -> Result<R, Unstated> {
        let mut edits = Vec::with_capacity(self.edits.len());
        for stated in &self.edits {
            edits.push(stated.edit(&self.objects)?);
        }
        let batch = RootBatch::new(&edits).map_err(Unstated::Frame)?;
        Ok(take(&batch))
    }
}

/// The fix's counters, a cell.
#[derive(Copy, Clone, PartialEq, Eq, Debug, Default)]
pub(crate) struct RootFixStats {
    /// Sealed objects of dropped sections that a `drop`'s list left out at
    /// the list row.
    pub(crate) drops_unlisted: u64,
}

/// The cell's fix: the batches stated for the frame being fixed and built.
/// A cell holds one beside its lane, from one step to the next.
#[derive(Debug)]
pub(crate) struct CellFix {
    /// Each batch stated at the last fix, in command order.
    kept: Vec<Kept>,
    /// How many of them are whole in the frame.
    joined: usize,
    stats: RootFixStats,
}

impl CellFix {
    pub(crate) fn new() -> CellFix {
        CellFix {
            kept: Vec::with_capacity(ROOT_FIX_KEPT_MAX),
            joined: 0,
            stats: RootFixStats::default(),
        }
    }

    /// The fix for one step of the lane, over the fold its frames land on
    /// and the cell's facts.
    pub(crate) fn over<'a, S: RootSources>(
        &'a mut self,
        fold: &'a RefCell<RootFold>,
        sources: &'a S,
    ) -> FixStep<'a, S> {
        FixStep { fix: self, fold, sources }
    }

    pub(crate) fn stats(&self) -> RootFixStats {
        self.stats
    }

    /// A fix follows the last frame's build, whose every batch joined: what
    /// is kept then is that frame's, and the one batch stated for it that
    /// did not join, which this fix states again.
    fn begin_fix(&mut self) {
        if self.joined > 0 {
            self.kept.clear();
            self.joined = 0;
        }
    }

    /// Keeps `stated` as the `index`-th batch of the fix.
    fn keep(&mut self, index: usize, stated: Kept) {
        debug_assert!(index < ROOT_FIX_KEPT_MAX, "a fix keeps a frame's batches and one more");
        match self.kept.get_mut(index) {
            Some(kept) => *kept = stated,
            None => self.kept.push(stated),
        }
    }
}

/// One step's fix: [`CellFix`] with what it states from.
pub(crate) struct FixStep<'a, S> {
    fix: &'a mut CellFix,
    fold: &'a RefCell<RootFold>,
    sources: &'a S,
}

impl<S: RootSources> RootFix<RootCommand> for FixStep<'_, S> {
    fn batch<R>(
        &mut self,
        descriptor: &RootCommand,
        ask: RootAsk,
        take: impl FnOnce(&RootBatch<'_>) -> R,
    ) -> R {
        let kept = match ask {
            RootAsk::State => {
                self.fix.begin_fix();
                None
            }
            // The plant states a batch again at each slice of its build.
            RootAsk::Slice(_) if cfg!(inf_canary_root_fix_states_again) => None,
            RootAsk::Slice(_) => self.fix.kept.get(self.fix.joined),
        };
        let lent = if let Some(kept) = kept {
            kept.lend(take)
        } else {
            // A statement: at the fix, behind the batches stated ahead of
            // it; a slice with nothing kept states where the build stands.
            let index = match ask {
                RootAsk::State => self.fix.kept.len(),
                RootAsk::Slice(_) => self.fix.joined.min(self.fix.kept.len()),
            };
            let stated = {
                let fold = self.fold.borrow();
                let ahead = self.fix.kept.get(..index).unwrap_or(&[]);
                let prefix = Prefix { fold: &fold, ahead };
                Kept::stated(descriptor, &prefix, self.sources, &mut self.fix.stats)
            };
            let lent = stated.lend(take);
            self.fix.keep(index, stated);
            lent
        };
        lent.unwrap_or_else(|why| unstated(descriptor, why))
    }

    fn joined(&mut self, _descriptor: &RootCommand) {
        // The plant states again from the batches ahead, so it frees none.
        if !cfg!(inf_canary_root_fix_states_again)
            && let Some(kept) = self.fix.kept.get_mut(self.fix.joined)
        {
            *kept = Kept::default();
        }
        self.fix.joined = self.fix.joined.saturating_add(1);
    }
}

/// A batch was validated at its command against the frame's rows, and what
/// it is stated from does not pass them between the command and the fix: an
/// owed `drop`'s section takes no file, a commit's adds are its image's, and
/// no walk ends between a commit's command and its fix.
fn unstated(descriptor: &RootCommand, why: Unstated) -> ! {
    let why = match why {
        Unstated::List(refused) => format!("{refused:?}"),
        Unstated::Frame(past) => format!("{past:?}"),
    };
    panic!("a root batch stated at its frame's fix is no batch: {why}, of {descriptor:?}")
}

/// The plane's side of the cell's hands: the loop's queue of driver ops,
/// and the node's fail-stop.
pub(crate) trait RootPlane {
    /// Queues one driver op for the loop's next submit.
    fn push(&mut self, op: IoOp);
    /// Ends the process with the durable fail-stop's exit code, its line
    /// naming `what` and `detail`.
    fn fail_stop(&mut self, what: &str, detail: &str) -> !;
}

/// The cell's hands: the fold the lane's frames land on, and the plane.
pub(crate) struct CellHands<'a, P> {
    fold: &'a RefCell<RootFold>,
    plane: &'a mut P,
}

impl<'a, P: RootPlane> CellHands<'a, P> {
    pub(crate) fn new(fold: &'a RefCell<RootFold>, plane: &'a mut P) -> CellHands<'a, P> {
        CellHands { fold, plane }
    }
}

/// A stop's line: what failed, and the root's frame it failed at.
fn stop_line(stop: &RootStop) -> (&'static str, String) {
    match *stop {
        RootStop::Chain { offset_bytes, errno } => {
            ("root frame", format!("ROOT at offset {offset_bytes}: errno {errno}"))
        }
        RootStop::OpsSpent => ("root lane", "ROOT: its token sequence is spent".to_owned()),
        RootStop::EndPastOffset { end_bytes } => {
            ("root lane", format!("ROOT: its end {end_bytes} is past the offsets an op carries"))
        }
        RootStop::Unbuilt { offset_bytes, why } => (
            "root frame",
            format!("ROOT at offset {offset_bytes}: built with another batch than fixed, {why:?}"),
        ),
    }
}

impl<P: RootPlane> RootHands for CellHands<'_, P> {
    fn push(&mut self, op: IoOp) {
        self.plane.push(op);
    }

    fn judge(&mut self, frame: &RootFrame<'_>) -> Result<(), RootDecodeError> {
        self.fold.borrow().judge(frame)
    }

    fn landed(&mut self, frame: &RootFrame<'_>) {
        // The fold judged this frame ahead of its push and no frame landed
        // since: a name seen deleted meanwhile only leaves the dropped set,
        // which refuses for a name it holds and never for one it lacks.
        if let Err(refused) = self.fold.borrow_mut().apply(frame) {
            panic!("a root frame its fold judged is refused at its landing: {refused:?}");
        }
    }

    fn stop(&mut self, stop: &RootStop) -> ! {
        let (what, detail) = stop_line(stop);
        self.plane.fail_stop(what, &detail)
    }
}
