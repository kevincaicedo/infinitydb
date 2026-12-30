//! Bounds owned by the log crate. Every crossing names its behavior here.

use inf_foundation::bounded::{Cap, CapFill};

use crate::root::{
    OBJECT_ITEM_BYTES, ROOT_EDIT_HEADER_BYTES, ROOT_FRAME_HEADER_BYTES, body_fixed_bytes,
};
use crate::staging::MAX_FRAMES_IN_FLIGHT;
use crate::tier::{ROUND_OPS_MAX, TIER_BATCH_FRAMES, TIER_BATCH_PAYLOAD_BYTES, TIER_FRAME_BYTES};

/// Frames one cell's completion ledger holds behind its written prefix: the
/// unwritten ones plus those that landed ahead of an earlier one still in
/// flight (ADR-0087 D2). Twice the ring's in-flight cap, so one late write
/// with a full pipeline landing behind it, twice over, reorders without a
/// hold. Fixed, independent of the configured pipeline depth, so the queue's
/// memory is a constant. Owner: the cell's `GroupCommit`, one frame queue
/// built with it. Crossing: pacing — the LOG step's plan asks the queue's
/// own admission and holds the next frame while it is full (≤ one write
/// latency), and staging admission parks writers behind the held frame.
pub const REORDER_WINDOW_FRAMES: u32 = 2 * MAX_FRAMES_IN_FLIGHT as u32;

/// The frame queue's cap: `REORDER_WINDOW_FRAMES` frames under the census
/// name `frame-queue`, filled while the cell serves.
pub const FRAME_QUEUE: Cap = Cap::entries::<REORDER_WINDOW_FRAMES>("frame-queue", CapFill::Serving);

/// Write-through tickets one cell's fsync ledger holds unfolded: the ledger's
/// write-through class (ADR-0087 D2). Behind a wedged FLUSH-class front entry
/// every write-through frame still completes at its write and its ticket
/// waits for the front's fold, one per frame. Owner: the ledger's
/// write-through class count. Crossing: at the budget the plan answers
/// `Plain` — the due accumulates and the first barrier after the front
/// covers it; its acks waited for the front anyway.
pub const WRITE_THROUGH_WINDOW_ENTRIES: u32 = REORDER_WINDOW_FRAMES;

/// Segment files one cell's rotor holds open: the active one and the one made
/// ahead of it. Owner: `SegmentRotor`, whose fields are these two; a sealed
/// segment keeps none. Crossing: none, a type.
pub const ROTOR_FILES: u32 = 2;

/// Directory handles one cell's boot barriers hold: the log, checkpoint and
/// shard directories and the shard's parent (when it exists), each fsynced
/// through the driver as a boot barrier. Owner: `BootDirs`, whose fields are
/// these handles, so a fifth cannot be built. Crossing: none — a type.
pub const BOOT_DIRS_MAX: u32 = 4;

/// The boot barriers that sync the segments of the replayed log no stamp
/// attests (ADR-0243 D6): one life leaves at most two, the one it wrote and
/// the one whose seal was in flight. Owner: the plane's run, whose slots
/// these are. Crossing: pacing — a further segment waits for one whose sync
/// has returned and goes under its entry, behind readiness.
pub const LEDGER_BOOT_RUN_ENTRIES: u32 = 2;

/// The fsync ledger's boot class: the boot directories' barriers, the
/// un-attested segments' and the active segment's, registered before the
/// first frame. Owner: `BootDirs` and the run's slots. Crossing: none — the
/// two types hold no more.
pub const LEDGER_BOOT_ENTRIES: u32 = BOOT_DIRS_MAX + LEDGER_BOOT_RUN_ENTRIES + 1;

/// The ledger's rotation class, its seal: a rotation registers its seal only
/// once the previous seal has folded. Owner: the ledger's plan. Crossing:
/// pacing — the frame that needs the rotation holds until the previous seal
/// folds (`FramePlan::Wait(Hold::SealUnfolded)`); its writers park on
/// staging.
pub const LEDGER_SEAL_ENTRIES: u32 = 1;

/// The ledger's rotation class, its prealloc barriers: one per next segment
/// created, at most the two generations after an unfolded seal. Owner: the
/// LOG plane's MAINTAIN, which asks the class before it creates the file.
/// Crossing: pacing — the prealloc skips the tick (counted, derived never to
/// occur).
pub const LEDGER_PREALLOC_ENTRIES: u32 = 2;

/// The ledger's rotation class, its zero-fill barriers: one per pre-zeroed
/// next segment, at most the two generations after an unfolded seal. Owner
/// and crossing as the prealloc barriers'.
pub const LEDGER_ZERO_FILL_ENTRIES: u32 = 2;

/// The ledger's discretionary class: linked, standalone and completion
/// syncs unfolded at once. At a FLUSH bound of 1 a free slot implies every
/// earlier entry folded, so one is held; at 2 a finished sync frees its slot
/// while its entry waits for the fold. Owner: the ledger's plan and its two
/// sync-due answers. Crossing: the due accumulates (`Plain`, not due), as a
/// busy FLUSH slot does.
pub const LEDGER_DISCRETIONARY_ENTRIES: u32 = 2;

/// Entries one cell's fsync ledger holds unfolded: the classes' budgets,
/// `7 + (1 + 2 + 2) + 16 + 16 + 2` — boot, rotation, extent, write-through,
/// discretionary. Each class paces at its own budget, so the ledger is never
/// full on its own. Owner: the cell's `GroupCommit`, one ledger built with
/// it. Crossing: none of its own (a class at its budget never registers).
pub const FSYNC_LEDGER_ENTRIES: u32 = 46;

/// The ledger's cap: `FSYNC_LEDGER_ENTRIES` entries under the census name
/// `fsync-ledger`, filled while the cell serves.
pub const FSYNC_LEDGER: Cap =
    Cap::entries::<FSYNC_LEDGER_ENTRIES>("fsync-ledger", CapFill::Serving);

/// Device bytes one tier-flush offer carries (ADR-0178 D3's tier row,
/// ADR-0155 D4): a group of a round's unsent writes, whole writes only,
/// is at most this, so no offer is above the tier class's cap on the
/// byte axis — the tier class's declared byte slice, which the durable
/// cell hands the device budget, is this same constant (ADR-0178 T1).
/// Owner: the group builder in the plane's tier cell, and the tier
/// class's declared slice. Crossing: the group ends before the write
/// that would pass it; a single write never does (the assertion below).
pub const TIER_GROUP_BYTES_MAX: u64 = 1 << 20;

/// Ops one tier-flush offer carries (ADR-0178 D3's tier row, ADR-0155
/// D4): a group's write descriptors, or a barrier group's fdatasyncs.
/// Owner: the group builder. Crossing: the group ends before the op that
/// would pass it.
pub const TIER_GROUP_OPS_MAX: usize = 64;

// A full batch window is the largest write a round stages (one aligned
// device write of `TIER_BATCH_FRAMES` frames), so the group builder can
// always fit the next unsent write alone: a group is never empty.
const _: () = assert!(
    (TIER_BATCH_FRAMES * TIER_FRAME_BYTES) as u64 <= TIER_GROUP_BYTES_MAX,
    "one staged write fits one tier group"
);

/// Extent barriers one cell's fsync ledger holds unfolded at once: the
/// extent-seal window (ADR-0163 D2, ADR-0061 D3). A blob `SET` reserves a
/// unit before its extent file exists and gives it back when the extent's
/// barrier folds into the ledger's durable prefix, so at most this many
/// extent files are held open awaiting their fdatasync and MAINTAIN issues
/// at most this many in a tick: one submit's batch at the batching floor
/// (`sqes_per_submit` ≥ 16), the width of the ledger's write-through
/// window. Owner: the cell's `GroupCommit`, one window sized at its
/// construction. Crossing: pacing — a writer that finds no unit parks
/// before any effect, in arrival order, and is woken by the LOG step once
/// the frame held for the barriers has sealed; it sees latency, never a
/// reply of its own. Its ceiling is 16 blob writes a turnover (one extent
/// fdatasync and the iterations around it).
pub const EXTENT_SEAL_WINDOW_ENTRIES: u32 = 16;

/// The extent-seal window's cap: `EXTENT_SEAL_WINDOW_ENTRIES` entries under
/// the census name `extent-window`, filled while the cell serves.
pub const EXTENT_SEAL_WINDOW: Cap =
    Cap::entries::<EXTENT_SEAL_WINDOW_ENTRIES>("extent-window", CapFill::Serving);

/// The largest span one tier round stages, in record bytes (ADR-0155 D1,
/// D3): `max(S, M)` at its widest, the 64 MiB `MAINTAIN-SLICE` ceiling
/// above the format's largest record (16,777,483 B). Owner: the window
/// pool, sized by a pipeline's own `max(S, M)` at its build. Crossing: a
/// pipeline whose bound passes it is not built (the pool's layout
/// refusal), so no plan can select past it.
pub const TIER_SPAN_BYTES_MAX: u64 = 64 << 20;

/// Batch windows one pipeline's pool holds at most: `⌈TIER_SPAN_BYTES_MAX
/// / Q⌉`, `Q` a batch window's 1,047,552 record bytes (ADR-0155 D3's 65
/// at 64 MiB). Owner: `TierFlush`'s window pool, whose batch windows are a
/// boxed slice built whole with the pipeline, `⌈max(S, M)/Q⌉` entries: a
/// count the owner fixes at the build is fixed storage, never a capped
/// container the build would fill to its cap. Crossing: the build refuses
/// a larger count as a layout error, which `TierSpec::validate`'s slice and
/// record bounds rule out; none at run time — the slice's length, and a
/// plan reserves its round's windows before any writer effect with one
/// round staged per pipeline, so no take finds the pool short.
pub const TIER_POOL_BATCH_WINDOWS_MAX: u32 = 65;

/// Single-block windows one pipeline's pool holds: a round writes at most
/// five blocks outside its batches — the rotated file's tail and footer,
/// the new file's header, the span's tail and a trailing gap's footer
/// (ADR-0155 D3). Owner: the window pool, a boxed slice of exactly this
/// many built with the pipeline. Crossing: none — the slice's length, and
/// a plan reserves its windows as for the batch windows.
pub const TIER_POOL_SINGLE_WINDOWS: u32 = 5;

/// Write intents one tier round stages: `⌈A/Q⌉ + 5`, 70 at the widest span
/// (ADR-0155 D3). Owner: `TierRound`, one holder per pipeline built with
/// it. Crossing: none at run time — the round plan's layout counts the writes
/// before any writer effect and the span is at most the pool's bound.
pub const TIER_ROUND_WRITES_MAX: u32 = TIER_POOL_BATCH_WINDOWS_MAX + TIER_POOL_SINGLE_WINDOWS;

/// The round's writes under the census name `tier-round-writes`.
pub const TIER_ROUND_WRITES: Cap =
    Cap::entries::<TIER_ROUND_WRITES_MAX>("tier-round-writes", CapFill::Serving);

/// Barrier intents one tier round stages: the rotated file's seal, the new
/// file's two dirent barriers, and the span's sync or its trailing gap's
/// seal (ADR-0155 D3). Owner and crossing as the writes'.
pub const TIER_ROUND_BARRIERS_MAX: u32 = 4;

/// The round's barriers under the census name `tier-round-barriers`.
pub const TIER_ROUND_BARRIERS: Cap =
    Cap::entries::<TIER_ROUND_BARRIERS_MAX>("tier-round-barriers", CapFill::Serving);

/// Deferred effects one tier round stages: a rotation's `SealCommit`, then
/// a trailing gap's `SealCommit` and `GapCross` or the span's `DurableTo`
/// (ADR-0155 D3). Owner and crossing as the writes'.
pub const TIER_ROUND_EFFECTS_MAX: u32 = 3;

/// The round's effects under the census name `tier-round-effects`.
pub const TIER_ROUND_EFFECTS: Cap =
    Cap::entries::<TIER_ROUND_EFFECTS_MAX>("tier-round-effects", CapFill::Serving);

/// Seals one tier round stages and holds until its barrier completes: one
/// capacity rotation's and one trailing gap's (ADR-0155 D3, ADR-0084 D2).
/// Owner: `TierFlush`, one holder built with the pipeline. Crossing: none
/// at run time — a plan holds at most one rotation and one gap, so a round
/// with a third seal cannot be built.
pub const TIER_PENDING_SEALS_MAX: u32 = 2;

/// The staged seals under the census name `tier-pending-seals`.
pub const TIER_PENDING_SEALS: Cap =
    Cap::entries::<TIER_PENDING_SEALS_MAX>("tier-pending-seals", CapFill::Serving);

/// Directory handles one tier round holds for its dirent barriers: the
/// namespace directory's and its `cold/` directory's, when the round
/// creates a file (ADR-0084 D2's segment-create rule). Owner: `TierFlush`,
/// an array of exactly this many held as one value from the created
/// file's stage to the round's end. Crossing: none — the array's length,
/// and a plan creates at most one file.
pub const TIER_ROUND_DIR_HOLDS_MAX: u32 = 2;

// ADR-0155 D3's envelope at the widest span: the batch windows cover it,
// and the round's ops (70 writes and 4 barriers, 74) fit the 8-bit token op
// index.
const _: () = assert!(
    TIER_SPAN_BYTES_MAX.div_ceil(TIER_BATCH_PAYLOAD_BYTES) == TIER_POOL_BATCH_WINDOWS_MAX as u64,
    "the pool's batch windows cover the widest span"
);
const _: () = assert!(
    (TIER_ROUND_WRITES_MAX + TIER_ROUND_BARRIERS_MAX) as usize <= ROUND_OPS_MAX,
    "a round's ops fit the token op index"
);

/// Names one directory listing call returns (ADR-0202 D2): a `NameBatch`
/// holds at most this many, its capacity fixed at `NameBatch::new`. Owner:
/// the batch, the one bound of every listing of the seam. Crossing: the
/// batch ends and the next `next_batch` call continues the stream, which
/// keeps its position.
pub const LISTING_BATCH_NAMES: usize = 256;

/// Name bytes one directory listing call returns (ADR-0202 D2), the batch's
/// byte capacity, fixed at `NameBatch::new`. Owner: the batch. Crossing: a
/// name that does not fit is carried whole to the next call, so a stream
/// holds at most one carried name; a name never splits.
pub const LISTING_BATCH_BYTES: usize = 8 << 10;

/// The longest directory entry name a listing accepts, in bytes (ADR-0202
/// D2). `NAME_MAX` is 255 on ext4, xfs, tmpfs and btrfs, and macOS's
/// `d_name` holds 1,024, so no supported filesystem reaches it. Owner: every
/// tier's stream. Crossing: a longer name refuses the listing with
/// `InvalidData` naming the directory; it is never skipped.
pub const LISTING_NAME_BYTES_MAX: usize = 1 << 10;

// An empty batch takes any name the listing accepts, so a carried name
// always fits the next call and `More` never answers an empty batch; a
// name's end fits the batch's 16-bit end offsets.
const _: () = assert!(LISTING_NAME_BYTES_MAX <= LISTING_BATCH_BYTES, "a name fits an empty batch");
const _: () = assert!(LISTING_BATCH_BYTES <= u16::MAX as usize, "a name end fits 16 bits");

/// Calls the simulated disk's call log holds at once: those logged and not
/// yet passed by every open cursor (`CallCursor`), since the harness
/// releases the rest once a step. Owner: the simulated disk. Crossing: a
/// call made while the log holds this many is counted
/// (`SimDisk::calls_unlogged`), not kept, so an oracle reading the log finds
/// it incomplete and refuses to judge it; a reader that never takes its
/// entries reaches it however short the run's steps.
pub const SIM_DISK_CALLS_UNREAD_MAX: usize = 1 << 16;

/// A root frame's bytes, header in: 4 MiB (ADR-0225 D2). A format bound: a
/// build that reads a smaller one fails a larger frame as torn, so it moves
/// only with the format epoch. Owner: the root's codec; the encoder and the
/// reader import it. Crossing: at the encoder a typed refusal,
/// `PastFrame::Bytes`: no batch past it exists, and what its commander then
/// does is that commander's. At the reader a failed frame, `FailedFrame::Len`.
///
/// It is also the bound of two steps that take a frame whole: the fold's
/// landing of its edits, and the judge a sender asks of its sealed frame
/// before the push. Each is one step of work in the frame's bytes, tens of
/// milliseconds at the row for a list of names: a stated limit, this row's.
/// Its owner is the build of the root's snapshot, whose fold keeps a
/// section's names as one sorted run and lands a frame a slice at a time.
pub const ROOT_FRAME_BYTES_MAX: u32 = 4 << 20;

/// The edits one root frame holds (ADR-0225 D2). Owner: the root's codec.
/// Crossing: at the encoder a typed refusal, `PastFrame::Edits`; at the
/// reader a typed refusal of the open, `PastBound` on the edits' row.
pub const ROOT_FRAME_EDITS_MAX: u32 = 4_096;

/// An edit's bytes with every list empty, by its tag: the edit table's own
/// row, so a table that moves moves the rows below with it. A tag outside
/// the closed set answers a length no row holds.
const fn root_edit_bytes(tag: u8) -> u32 {
    match body_fixed_bytes(tag) {
        Some(body_bytes) => ROOT_EDIT_HEADER_BYTES + body_bytes,
        None => u32::MAX,
    }
}

/// A birth's one frame, an `own` alone, in bytes (ADR-0225 D2). Owner: the
/// root's codec. Crossing: a root whose first frame failed and whose file is
/// longer is no torn birth, and its open is refused, `RootHeadLost`.
pub const ROOT_OWN_FRAME_BYTES: u32 = ROOT_FRAME_HEADER_BYTES + root_edit_bytes(1);

const _: () = assert!(ROOT_OWN_FRAME_BYTES == 65, "a birth's frame is the own edit's own");

/// The checksums an open sums above a root's failed frame, a count of
/// places (ADR-0225 D4): two an edit of a frame, since an engine's own torn
/// frame can spell a head an edit. Owner: the open's read. Crossing: a
/// typed refusal of the open, `RootLostBlock`, with nothing cut: a read
/// that stops there holds no proof of a tear.
pub const ROOT_BEHIND_READS_MAX: u32 = 2 * ROOT_FRAME_EDITS_MAX;

const _: () = assert!(ROOT_BEHIND_READS_MAX == 8_192, "two places an edit of a frame");

/// The places one step of an open reads above a root's failed frame, in
/// bytes (ADR-0225 D4). Owner: the open's read. Crossing: pacing, the next
/// places are the next step's.
pub const ROOT_OPEN_SCAN_BYTES_SLICE: u32 = 64 << 10;

/// A `drop` edit with no object: its header and its body's fixed part.
const ROOT_DROP_EDIT_BYTES: u32 = root_edit_bytes(9);

/// The most bytes a frame's build writes whole or not at all: an edit's
/// header with its scalars, the largest over the closed set of tags; a
/// list's count and a list's item are less. Owner: the root's codec.
/// Crossing: none, a room below it may take no byte of a build, so a
/// builder's slice is this at least.
pub const ROOT_BUILD_UNIT_BYTES_MAX: u32 = {
    let (mut most, mut tag) = (0, 1u8);
    while tag <= 16 {
        if root_edit_bytes(tag) > most {
            most = root_edit_bytes(tag);
        }
        tag += 1;
    }
    most
};

/// A `ckpt` that names one image in and one out.
const ROOT_CKPT_IMAGES_EDIT_BYTES: u32 = root_edit_bytes(4) + 2 * OBJECT_ITEM_BYTES;

/// The items one list of a root edit holds: the most a `drop` alone in a
/// frame holds, nine bytes an object. Owner: the root's codec. Crossing: at
/// the encoder a typed refusal, `ListRefused::PastBound`, so a `drop` lists
/// no more; at the reader a typed refusal of the open, `PastBound` on the
/// list's row.
pub const ROOT_LIST_ITEMS_MAX: u32 =
    (ROOT_FRAME_BYTES_MAX - ROOT_FRAME_HEADER_BYTES - ROOT_DROP_EDIT_BYTES) / OBJECT_ITEM_BYTES;

const _: () = assert!(ROOT_LIST_ITEMS_MAX == 466_027, "the list row is the drop's own");
const _: () = assert!(
    ROOT_FRAME_HEADER_BYTES + ROOT_FRAME_EDITS_MAX * ROOT_BUILD_UNIT_BYTES_MAX
        <= ROOT_FRAME_BYTES_MAX,
    "a frame of the largest fixed edit at every place is inside the byte row"
);
const _: () = assert!(
    ROOT_FRAME_HEADER_BYTES + ROOT_FRAME_EDITS_MAX * ROOT_CKPT_IMAGES_EDIT_BYTES
        <= ROOT_FRAME_BYTES_MAX,
    "a commit that names an image in and out at every section is inside the byte row"
);
