//! Runtime bounds owned by the server. Every crossing names its behavior here.

use core::num::NonZeroU32;

use inf_foundation::bounded::{Cap, CapError, CapFill};
use inf_foundation::time::Nanos;
use inf_wire::FixedShape;

/// Reclaim marks one tiered namespace holds on its cell: ADR-0061 D5's
/// `(seq, epoch)` marks, one per ack class (ADR-0163 D2). After MAINTAIN
/// merges each pair of adjacent marks that one barrier releases, a mark
/// stands for each class, so the marks are at most `F + C + 2`: `F` frames
/// behind the written prefix (at most the frames in flight while writes land
/// in order, the reorder window's 16 behind a late front write), `C`
/// coverage points in the unfolded fsync ledger, one trailing written ack
/// entry and the staging builder. The cap binds only behind a wedge: a late
/// front write, or a FLUSH-class front entry held while write-through frames
/// complete behind it. Owner: the namespace's `TierNs`, one deque per tiered
/// namespace per cell, sized at its construction. Crossing: coalesce — at 16
/// classes the back mark takes the later pair whole, so its extent deaths
/// wait for the later class's barrier: reclaim is delayed by at most one
/// barrier, never early, and each such merge counts as the row's crossing in
/// `INFO caps`.
pub const EPOCH_MARKS_MAX: u32 = 16;

/// The reclaim marks' cap: `EPOCH_MARKS_MAX` entries under the census name
/// `epoch-marks`, filled while the cell serves.
pub const EPOCH_MARKS: Cap = Cap::entries::<EPOCH_MARKS_MAX>("epoch-marks", CapFill::Serving);

/// Ack points one cell's durable plane holds: a frame's exclusive end, the
/// last durable seq it carries and the mark of its oldest `everysec` record,
/// for every frame queued and not yet covered by the fsync watermark.
/// Coalescing keeps a written point only where an unfolded ledger entry
/// covers up to it, so the map holds at most the frames behind the written
/// prefix, one point per unfolded ledger entry and one more:
/// `REORDER_WINDOW_FRAMES + FSYNC_LEDGER_ENTRIES + 1`. Owner: the cell's
/// `DurableCell`, one map built with it. Crossing: pacing — the LOG step asks
/// the map's admission before the frame's plan and holds the frame while it
/// is full (derived never to occur; `frame_waits_ack_map` counts it once per
/// held frame).
#[cfg(not(inf_canary_ack_map_window_only))]
pub const ACK_MAP_ENTRIES: u32 =
    inf_log::limits::REORDER_WINDOW_FRAMES + inf_log::limits::FSYNC_LEDGER_ENTRIES + 1;
/// Canary: the ack map sized as the frame queue alone, so it fills while
/// unfolded ledger entries keep their points.
#[cfg(inf_canary_ack_map_window_only)]
pub const ACK_MAP_ENTRIES: u32 = inf_log::limits::REORDER_WINDOW_FRAMES;

/// The ack map's cap: `ACK_MAP_ENTRIES` entries under the census name
/// `ack-map`, filled while the cell serves.
pub const ACK_MAP: Cap = Cap::entries::<ACK_MAP_ENTRIES>("ack-map", CapFill::Serving);

/// Watermark waits one cell's durable plane wakes between two of its LOG steps (ADR-0177
/// A2.1): the first batch at a sync's completion, each later one at the head of the LOG step,
/// one call of the ack gate's `wake_covered` each, drawn from one count the LOG step refills.
/// Its reason is a batch's time, a sift a wake: 1,024 woken read 0.13 to 0.41 ms with up to
/// 50,000 waits queued. At least one by its type, as a zero budget would strand every
/// acknowledgment; at most the loop's default `exec_budget`, as waking more than one EXECUTE
/// pass polls runs no task sooner, at one pass a turn (a test holds both). The durable config
/// carries it, so a test may lower it. Unit: waits between two LOG steps of a cell. Owner: the
/// cell's `DurableCell`. Crossing: pacing, the later LOG steps waking the rest in LSN order.
// 1,024 built from the least non-zero count: a construction with no refusal to handle.
pub const ACK_WAKES_PER_TURN: NonZeroU32 = NonZeroU32::MIN.saturating_add(1_024 - 1);

/// Timer owner positions one server cell holds (ADR-0154 D1, D4): its roles'
/// count, `TimerRole::COUNT` (one listener's accept retry, everysec, fill
/// hold, group hold, the tier retirement's retry, the scan pace), so the cap is derived
/// from the producers and a role added is a position added. Owner:
/// `ServerTimers::build`, the cell's one constructor of its set and its
/// owners, inside `ServerPlane::new`.
/// `CapFill::Assembly`: the build reserves every position before the cell's
/// loop exists, and no role closes its owner, so the `timer-owners` row is
/// full at the serve mark and takes no publish after it (the census counts
/// any in `cap_assembly_violations`). Crossing: a reserve refused at the
/// assembly fails it before anything serves (`TimerAssemblyError`); derived
/// never, as the cap is the role count.
#[cfg(not(inf_canary_timer_owners_short))]
pub const SERVER_TIMER_OWNERS: Cap =
    Cap::entries::<{ crate::TimerRole::COUNT }>("timer-owners", CapFill::Assembly);
/// Canary: a cap one short of the roles, so every assembly's last reserve
/// is refused.
#[cfg(inf_canary_timer_owners_short)]
pub const SERVER_TIMER_OWNERS: Cap =
    Cap::entries::<{ crate::TimerRole::COUNT - 1 }>("timer-owners", CapFill::Assembly);

/// Checkpoint-board slots one cell's sweep visits per MAINTAIN turn
/// (ADR-0159 D4, A1.4). Owner: the cell's `BoardSweep`, charged as one
/// Maintenance unit per turn as MAINTAIN's first budgeted step. Crossing:
/// pacing — the sweep resumes at its cursor next turn, so a board of `N`
/// cells completes in `ceil(N / 64)` turns (256 at 16,384 cells) and a
/// publication is observed within two completed sweeps.
pub const CKPT_BOARD_VISITS_PER_TURN: usize = 64;

/// Tiered namespace lifetimes a node holds at once (ADR-0148 D1, A1.1), the
/// one value `inf_foundation::limits` declares with its unit and crossing:
/// the catalog writer's grant book refuses a tiered `CREATE` past it, and a
/// boot whose catalog names more live tiered definitions is refused before
/// any cell.
pub use inf_foundation::limits::TIERED_NAMESPACE_LIFETIMES_PER_NODE_MAX;

/// The namespace-id counter's spent value (ADR-0148 D4). Unit: namespace
/// ids per data directory, issued from `FIRST_NAMED_NS_ID` up to
/// `u32::MAX − 1`, once each (ADR-0015 D2). Owner: the catalog writer, the
/// counter's one mover. Crossing: a counter at this value issues none, so
/// every `INF.NS CREATE` answers `IdentityExhausted(Namespace)` before any
/// effect, for the data directory's life.
pub const NS_IDS_EXHAUSTED: u32 = u32::MAX;

/// Readiness deltas one catalog swap covers (ADR-0182 D2, ADR-0216 D20).
/// Unit: index pairs per batch, node scope: what cell 0 sends in one
/// MAINTAIN tick, at most one an index. Owner: the catalog writer. Crossing:
/// the batch ends and the next delta opens the next one.
pub const READINESS_PAIRS_PER_SWAP_MAX: usize = inf_store::INDEXES_PER_NODE_MAX;

/// The recovery step budget's price of one byte a tiered boot replay
/// machine wrote to a tier file (ADR-0174 R10; D6's gauge reads the
/// largest step's charge): one budget byte, the device bytes the step
/// moved. Owner: the recovery driver (`RecoverConfig::step_bytes` is the
/// budget it charges). Crossing: a step whose charge — the bytes its cursor
/// passed and its priced boot work — reaches the budget yields at the next
/// record or entry, inside a log frame or a checkpoint section (ADR-0174
/// A1), after an index-sidecar section, after the settle step that reached
/// it, or at the hand-over's next unit. The bytes a demote step's seal walk
/// and the end settle pass, and their reads, are priced by the store, whose
/// walks yield on them
/// ([`ReplayWork::settle_charge_bytes`](inf_store::ReplayWork::settle_charge_bytes)).
pub const REPLAY_TIER_BYTE_CHARGE: u64 = 1;

/// The recovery step budget's price (ADR-0174 R10) of one boot barrier
/// (a demote step's flush, a gap or capacity seal, the hand-over's
/// drain): 4 MiB, about 4 ms of the flush barrier a device that moves
/// 1 GiB/s pays. Owner and crossing: as [`REPLAY_TIER_BYTE_CHARGE`].
pub const REPLAY_BARRIER_CHARGE_BYTES: u64 = 4 << 20;

/// The recovery step budget's price of one charge of the index
/// reconciliation (ADR-0250 D9), beside the rows it reads at their bytes.
/// Owner and crossing: as [`REPLAY_TIER_BYTE_CHARGE`].
pub const RECONCILE_CHARGE_BYTES: u64 = 64;

/// Bytes read by the process supervisor for one CPU sample. An oversized
/// procfs record is refused and the read board retains its preceding sample.
pub const PROCESS_STAT_BYTES_MAX: u64 = 16 * 1024;

/// Flush rounds one cell plans per MAINTAIN turn, whatever the number of
/// its tiered namespaces (ADR-0178 D3's tier row, ADR-0155 D1): one span
/// of at most `max(MAINTAIN-SLICE, the largest inline record)` bytes, a
/// gap, or a refusal. Owner: the cell's tier turn, which mints one plan
/// permit per turn and spends it on the first namespace after the last
/// planned one, in id order, that is idle with work at its cursor;
/// charged to Maintenance. Crossing: pacing — every other namespace with
/// work stays idle and plans in a later turn, in id order, so one plans
/// within `n − 1` further turns; `tier_plan_waits` counts each one passed
/// over.
pub const TIER_PLANS_PER_TURN: usize = 1;

/// Round-op descriptors the cell's issue pass visits per MAINTAIN turn
/// (ADR-0155 D4): the ops of every group it builds, and the first op of
/// the group that did not fit. Owner: the cell's tier turn; charged to
/// Maintenance. Crossing: pacing — the pass ends, and the next turn's
/// visit starts at the namespace whose group was refused, else after the
/// one served last.
pub const TIER_ISSUE_OPS_PER_TURN: usize = 64;

/// Bytes of the longest reply root `JSON.SET` and `JSON.MERGE`'s root
/// create write after their store call: `+OK\r\n`, or the NX/XX null
/// (`$-1\r\n`; RESP3 `_\r\n`). A command whose reply budget has fewer
/// bytes left answers `ERR reply too large` before the store call
/// (ADR-0099 A1). Every other `+OK` row's longest reply too.
pub const STATUS_REPLY_BYTES_MAX: usize = 5;

/// Bytes of the reply a root `JSON.DEL`/`JSON.FORGET` writes after its
/// delete: `:0\r\n` or `:1\r\n`. Below it the command refuses before the
/// delete (ADR-0099 A1). Every other row's that answers whether it acted
/// too.
pub const COUNT_REPLY_BYTES_MAX: usize = 4;

/// Bytes of the longest reply the in-place `JSON.TOGGLE` writes after its
/// patch: legacy `$5\r\nfalse\r\n`; `$` mode `*1\r\n$-1\r\n`, `*1\r\n:1\r\n`
/// or `*0\r\n`. Below it the command refuses before the probe, and so does
/// its general path, which the probe decides (ADR-0099 A1).
pub const JSON_TOGGLE_REPLY_BYTES_MAX: usize = 11;

/// The fixed-shape column's maximum, and the `Number` row: the in-place
/// `JSON.NUMINCRBY`/`JSON.NUMMULTBY` reply, a RESP3 `*1\r\n` and one
/// double (the RESP2 bulk is at most 41 B); `INCRBYFLOAT`'s bulk is
/// shorter. Two crossings (ADR-0099 A1):
/// a fixed-shape command whose reply budget has fewer bytes left than its
/// shape's maximum answers `ERR reply too large` before its effect; and a
/// `doc-max-reply-bytes` setter, when one exists, refuses a value below
/// this constant, because below it a numeric patch can never be served.
pub const JSON_FIXED_REPLY_BYTES_MAX: usize = 4 + inf_wire::limits::DOUBLE_REPLY_BYTES_MAX;

/// Bytes of the longest integer reply, `:-9223372036854775808\r\n`; a missing
/// key's null fits it.
pub const INTEGER_REPLY_BYTES_MAX: usize = 23;

/// Bytes of the longest text a fixed-shape command states: `HELLO`'s map in
/// RESP2 with the longest client id. `OBJECT HELP`, `LOLWUT`, `BGSAVE` and
/// `TYPE` answer less.
pub const NOTICE_REPLY_BYTES_MAX: usize = 179;

/// M(shape): the most bytes a reply of `shape` has, an error line apart. The
/// one table of these bounds: a shape without its arm does not build
/// (ADR-0143 A1.2).
pub const fn fixed_reply_bytes_max(shape: FixedShape) -> usize {
    match shape {
        FixedShape::Status => STATUS_REPLY_BYTES_MAX,
        FixedShape::Count => COUNT_REPLY_BYTES_MAX,
        FixedShape::Toggle => JSON_TOGGLE_REPLY_BYTES_MAX,
        FixedShape::Number => JSON_FIXED_REPLY_BYTES_MAX,
        FixedShape::Integer => INTEGER_REPLY_BYTES_MAX,
        FixedShape::Notice => NOTICE_REPLY_BYTES_MAX,
    }
}

const _: () = {
    let mut row = 0;
    while row < FixedShape::ALL.len() {
        let fits = fixed_reply_bytes_max(FixedShape::ALL[row]) <= JSON_FIXED_REPLY_BYTES_MAX;
        assert!(fits, "every fixed shape fits the column's maximum");
        row += 1;
    }
    assert!(JSON_FIXED_REPLY_BYTES_MAX == 348, "the fixed column's maximum is 348 bytes");
};

/// Legs of one cross-cell `JSON.MGET` gather in flight at once (ADR-0173
/// D4): 3, the owner's value, which keeps a gather over every cell of a
/// four-cell node at one round trip. Owner: the gather's FIFO of leg
/// waiters, built per gather on the cell's census; every gather of the cell
/// shares the `json-gather-legs` row. Crossing: pacing — with this many legs
/// in flight the next leg waits for the oldest leg's reply (the
/// connection's pump with it), and the row counts a crossing in `INFO caps`.
/// A larger value needs a decision record that first accounts for the
/// memory a connection's queued requests hold: one refused gather can hold
/// (this value + 1) × `doc-max-reply-bytes`.
#[cfg(feature = "doc")]
pub const JSON_GATHER_LEGS_IN_FLIGHT_MAX: u32 = 3;

/// The gather window's cap: `JSON_GATHER_LEGS_IN_FLIGHT_MAX` entries under
/// the census name `json-gather-legs`, filled while the cell serves.
#[cfg(feature = "doc")]
pub const JSON_GATHER_LEGS: Cap =
    Cap::entries::<JSON_GATHER_LEGS_IN_FLIGHT_MAX>("json-gather-legs", CapFill::Serving);

/// Bytes of the longest frame header a `JSON.MGET` leg's reply carries: a
/// type byte, the decimal of a `u64` length (20 digits at most), CRLF — the
/// most the reply writer emits for one element. Owner: the gather's leg
/// decoder, which looks for a header's CRLF within it. Crossing: a header
/// longer than this is a malformed success, answered
/// `ERR cross-cell program reply malformed`.
#[cfg(feature = "doc")]
pub const JSON_LEG_FRAME_HEADER_BYTES_MAX: usize = 1 + decimal_digits(u64::MAX) + 2;

#[cfg(feature = "doc")]
const _: () = assert!(JSON_LEG_FRAME_HEADER_BYTES_MAX == 23, "`$`, 20 digits and CRLF");

/// Decimal digits of `value`.
#[cfg(feature = "doc")]
pub(crate) const fn decimal_digits(mut value: u64) -> usize {
    let mut digits = 1;
    while value >= 10 {
        value /= 10;
        digits += 1;
    }
    digits
}

/// Bytes of an `INF.QL` leg's reply before its items: its end and
/// frontier tags, the frontier at its longest (an index key of
/// `ORDERED_KEY_MAX` and a primary key of `MAX_KEY_LEN`, each behind a
/// two-byte length) and the item count's varint at its widest. Owner: the
/// leg, which sizes its items' allowance by it. Crossing: none; a term of
/// [`QL_LEG_BYTES_MAX`].
#[cfg(feature = "query")]
pub const QL_LEG_HEADER_BYTES_MAX: usize =
    1 + 1 + (2 + inf_store::ORDERED_KEY_MAX) + (2 + inf_store::MAX_KEY_LEN) + 10;

/// Items' bytes one `INF.QL` leg's reply carries (ADR-0241 D2.1): a reply
/// travels inline at most one chunk, so the leg's allowance is that chunk
/// less its header. Owner: the leg on its cell. Crossing: a match that
/// does not fit ends the leg `Budget` before it; the leg's first over it is
/// a stub, its position and stored length, fetched alone.
#[cfg(feature = "query")]
pub const QL_LEG_BYTES_MAX: usize =
    inf_fabric::limits::REPLY_CHUNK_BYTES_MAX - QL_LEG_HEADER_BYTES_MAX;

/// Items' bytes a fetch run on its coordinator's own cell carries (ADR-0237
/// D8.4): its one item at its widest, as the leg writer charges it
/// (`page_item_len`): a position of `ORDERED_KEY_MAX` and `MAX_KEY_LEN`,
/// its tag, and a stored document of `DOC_BYTES_MAX` behind its length's
/// varint. The fetch travels no fabric, so a document past one leg's bytes
/// that the reply limit admits is held as its receiver and written as a
/// local `JSON.GET` writes it. Owner: the coordinator's fetch. Crossing:
/// none; no item of a stored document passes it (a stored document's
/// canonical bytes are at most `DOC_IDOC_BYTES_MAX`, const-asserted under
/// `DOC_BYTES_MAX`).
#[cfg(feature = "query")]
pub const QL_FETCH_HERE_BYTES_MAX: usize = inf_fabric::page_item_len(
    inf_store::ORDERED_KEY_MAX,
    inf_store::MAX_KEY_LEN,
    Some(inf_doc::limits::DOC_BYTES_MAX),
);
#[cfg(feature = "query")]
const _: () = assert!(
    inf_store::limits::DOC_IDOC_BYTES_MAX <= inf_doc::limits::DOC_BYTES_MAX,
    "a stored document is within a fetched item's document term"
);
#[cfg(feature = "query")]
const _: () = assert!(
    QL_FETCH_HERE_BYTES_MAX == 16_778_503,
    "a position at its longest, a tag, a whole document behind its length"
);

#[cfg(feature = "query")]
const _: () = assert!(QL_LEG_HEADER_BYTES_MAX == 1_295, "the longest frontier, two tags, a count");
#[cfg(feature = "query")]
const _: () = assert!(
    QL_LEG_HEADER_BYTES_MAX <= inf_fabric::limits::PAGE_HEAD_BYTES_MAX,
    "a leg's head is inside one chunk"
);
// Each length of a position is a two-byte varint (under 2^14) in the
// header's and the stub's terms.
#[cfg(feature = "query")]
const _: () =
    assert!(inf_store::ORDERED_KEY_MAX < 1 << 14, "an ordered key's length is a two-byte varint");
#[cfg(feature = "query")]
const _: () = assert!(inf_store::MAX_KEY_LEN < 1 << 14, "a key's length is a two-byte varint");

/// Bytes of the longest stub a leg's reply carries: its position at its
/// longest, its tag and its 8-byte stored length. A leg's first match over
/// its allowance is a stub, so the allowance holds it: a leg never meets a
/// match no reply can carry.
#[cfg(feature = "query")]
const QL_LEG_STUB_BYTES_MAX: usize =
    (2 + inf_store::ORDERED_KEY_MAX) + (2 + inf_store::MAX_KEY_LEN) + 1 + 8;
#[cfg(feature = "query")]
const _: () = assert!(QL_LEG_STUB_BYTES_MAX <= QL_LEG_BYTES_MAX, "a leg's first match fits a stub");
// The count reply's reader bounds what a leg matched by the records its
// examined entries denote, an alias group's view each.
const _: () = assert!(
    inf_fabric::limits::COUNT_ENTRY_MEMBERS_MAX as usize == inf_store::limits::IDX_ALIAS_GROUP_MAX,
    "an entry denotes at most an alias group's records"
);

/// Bytes of a cell's `INF.QL` leg frame: the head's gap, the items under
/// [`QL_LEG_BYTES_MAX`], and one head written at the tail before it is
/// copied into the gap, the frame's peak. Owner: the plane, one frame a
/// cell, reserved at this when the plane is built and reused leg after
/// leg. Crossing: none; the step writer refuses an item past the
/// allowance, so no leg grows the frame.
#[cfg(feature = "query")]
pub const QL_LEG_FRAME_BYTES_MAX: usize =
    inf_fabric::limits::REPLY_CHUNK_BYTES_MAX + QL_LEG_HEADER_BYTES_MAX;
#[cfg(feature = "query")]
const _: () = assert!(QL_LEG_FRAME_BYTES_MAX == 66_831, "one chunk and one head");

/// Bytes of an `INF.QL` page's frame: `*2`, the cursor's bulk at its
/// longest (`QL_CURSOR_TEXT_MAX` characters) and the body's array header
/// for `QL_PAGE_ITEMS_MAX` pairs. Outside `B`, which bounds what items add.
/// Owner: the page writer. Crossing: none; const-asserted.
#[cfg(feature = "query")]
pub const QL_PAGE_FRAME_BYTES_MAX: usize = 4
    + (1 + decimal_digits(inf_query::limits::QL_CURSOR_TEXT_MAX as u64)
        + 2
        + inf_query::limits::QL_CURSOR_TEXT_MAX
        + 2)
    + (1 + decimal_digits(2 * inf_query::limits::QL_PAGE_ITEMS_MAX as u64) + 2);

#[cfg(feature = "query")]
const _: () = assert!(QL_PAGE_FRAME_BYTES_MAX == 1_788, "`*2`, a 1,768-character bulk, `*2000`");

/// The records a `$key` point's count leg examines, its one (ADR-0237
/// D8.6): the coordinator sends this bound and the peer refuses any other,
/// a protocol refusal; the count reply's reader holds `examined` to it.
#[cfg(feature = "query")]
pub const QL_POINT_COUNT_BOUND: NonZeroU32 = NonZeroU32::MIN;

/// Bytes of a count leg's reply (ADR-0237 D7.2): its end, its position's
/// tag, the position at its longest, then `matched` and `examined`, each a
/// `u32`. Owner: the coordinator, which refuses a longer reply as no leg's.
#[cfg(feature = "query")]
pub const QL_COUNT_LEG_REPLY_BYTES_MAX: usize =
    1 + 1 + (2 + inf_store::ORDERED_KEY_MAX) + (2 + inf_store::MAX_KEY_LEN) + 4 + 4;
#[cfg(feature = "query")]
const _: () = assert!(QL_COUNT_LEG_REPLY_BYTES_MAX == 1_293, "a position, two tags, two counts");

/// Bytes of an `INF.QL` count page: `*2`, the cursor's bulk at its longest,
/// then `*2` and two integers of a `u32`'s ten digits. A fixed shape, under
/// one chunk. Owner: the page writer. Crossing: none; const-asserted.
#[cfg(feature = "query")]
pub const QL_COUNT_PAGE_BYTES_MAX: usize = 4
    + (1 + decimal_digits(inf_query::limits::QL_CURSOR_TEXT_MAX as u64)
        + 2
        + inf_query::limits::QL_CURSOR_TEXT_MAX
        + 2)
    + 4
    + 2 * (1 + decimal_digits(u32::MAX as u64) + 2);
#[cfg(feature = "query")]
const _: () = assert!(QL_COUNT_PAGE_BYTES_MAX == 1_811, "`*2`, the cursor, `*2`, two `u32`s");
#[cfg(feature = "query")]
const _: () = assert!(
    QL_COUNT_PAGE_BYTES_MAX <= inf_fabric::limits::REPLY_CHUNK_BYTES_MAX,
    "a count page is under one chunk"
);

/// Receivers a connection's statement may hold (ADR-0241 D2.3): its reply
/// account's capacity term, one receiver a gate unit its connection task
/// holds (ADR-0229 D8). A page holds one a cell for its legs and one a
/// refill round, [`ql_page_receivers`]: cells + rounds, rounds =
/// min(`QL_REFILL_ROUNDS_MAX`, this − cells) and none below zero, so this
/// from 30 cells to 32 and cells past them: a leg a cell is the page's
/// floor. A fetched stub's reply takes its leg's receiver, which holds
/// nothing the page reads once its position is in the merge. Each holds one
/// leg's reply, at most one chunk, and is on `query_gather_held_bytes`; the
/// fetch read whole on the coordinator's own cell is no receiver of the
/// page but its own, billed beside them for the one synchronous step from
/// its read to the page's write (D2.4). Owner: the page's assembly.
/// Crossing: with none left for a refill the page ends short, with a
/// cursor.
#[cfg(feature = "query")]
pub const QL_RECEIVERS: u32 = GATE_UNITS_PER_CONN_TASK;

// A one-cell page runs every refill round its receivers allow.
#[cfg(feature = "query")]
const _: () = assert!(QL_RECEIVERS > QL_REFILL_ROUNDS_MAX, "a cell's leg and every round");

/// `.SCAN` legs one cell starts a second at most (ADR-0241 D6, A1.2): the
/// rate of the cell's one token bucket, a token paying for one leg's
/// `QL_SCAN_QUOTA` work units. Owner: the cell's scan pace, which alone
/// reads it. Crossing: paced: a leg that finds no token parks until the
/// next, never refused for the rate; a leg that spent u units, more than
/// `QL_SCAN_QUOTA`, moves the next token ⌈u ÷ quota⌉ − 1 intervals later,
/// and one that spent fewer is refunded nothing (ADR-0241 A2.1).
#[cfg(feature = "query")]
pub const QL_SCAN_LEGS_PER_SEC: NonZeroU32 = NonZeroU32::MIN.saturating_add(500 - 1);

/// Tokens the scan pace's bucket holds: one, no burst, so two scan legs
/// never start in one loop iteration. Owner: the cell's scan pace.
/// Crossing: none; it bounds the legs an iteration starts.
#[cfg(feature = "query")]
pub const QL_SCAN_BURST: NonZeroU32 = NonZeroU32::MIN;

/// `.SCAN` legs parked on one cell at most (ADR-0241 D6, A1.2), each
/// holding its frame until it walks. Owner: the cell's scan pace, whose
/// parked set is an array of this many. Crossing: a leg that finds the set
/// full is answered `Busy`, nothing walked, and its statement
/// `TRYAGAIN scan capacity in use`, its cursor unchanged.
#[cfg(feature = "query")]
pub const QL_SCAN_PARKED_MAX: usize = 64;

/// The waits of this cell's own parked `.SCAN` legs (ADR-0241 D6): a
/// coordinator's leg that parks on its own cell waits on a keyed route its
/// pace's fire completes with the leg's reply, held until its task reads
/// it. Owner: the cell's scan pace. Crossing: refuse; with every route
/// held, by parked legs and walked ones not yet read, an own leg answers
/// `Busy`, counted with the parked set's refusals.
#[cfg(feature = "query")]
pub const QL_SCAN_HERE_WAITS: Cap =
    Cap::entries::<{ QL_SCAN_PARKED_MAX as u32 }>("scan-here-waits", CapFill::Serving);

/// The scan pace's token interval, one second over the rate: 2 ms.
#[cfg(feature = "query")]
pub const QL_SCAN_TOKEN_INTERVAL: Nanos = Nanos(1_000_000_000 / QL_SCAN_LEGS_PER_SEC.get() as u64);
#[cfg(feature = "query")]
const _: () = assert!(QL_SCAN_TOKEN_INTERVAL.0 == 2_000_000, "500 legs a second");
#[cfg(feature = "query")]
const _: () = assert!(QL_SCAN_BURST.get() == 1, "the pace's bucket holds one token");

// A scan reply's head is inside a leg reply's header bound, so a scan
// reply whose items the leg writer holds to `QL_LEG_BYTES_MAX` is one
// chunk (ADR-0237 A2.3).
#[cfg(feature = "query")]
const _: () = assert!(
    inf_fabric::limits::SCAN_REPLY_HEAD_BYTES_MAX <= QL_LEG_HEADER_BYTES_MAX,
    "a scan reply's head is a leg reply's"
);

/// Refill rounds a page may run at most (ADR-0241 D2.3,
/// `REFILL_ROUNDS_MAX`); a page runs min(this, `QL_RECEIVERS` − cells),
/// [`ql_page_receivers`]'s. Owner: the page's assembly. Crossing: the page
/// ends short, with a cursor.
#[cfg(feature = "query")]
pub const QL_REFILL_ROUNDS_MAX: u32 = 2;

/// A page's refill rounds and the receivers it may hold at once, the one
/// count its gather, its merge and its test read (ADR-0241 D2.3).
#[cfg(feature = "query")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QlPageReceivers {
    rounds: u32,
    receivers: u32,
}

#[cfg(feature = "query")]
impl QlPageReceivers {
    /// Refill rounds the page may run.
    #[must_use]
    pub const fn rounds(self) -> u32 {
        self.rounds
    }

    /// Receivers the page holds at once: a leg a cell, one a round.
    #[must_use]
    pub const fn receivers(self) -> u32 {
        self.receivers
    }
}

/// Receivers of an `INF.QL` page that sends one leg at a time, a `$key`
/// point's and a `.SCAN` statement's, and of any page once its one document
/// streams (ADR-0241 D2.1; ADR-0249 D8): one for its leg's reply, then for the
/// stream's chunks, and one for the page's head, which enters the output with
/// the first of them. Unit: receivers per connection. Owner: the page's
/// grant. Crossing: pace; a page whose two do not fit waits, undispatched.
#[cfg(feature = "query")]
pub const QL_STREAM_RECEIVERS: u32 = 2;

/// A page's receivers at `cells` cells (ADR-0241 D2.3): a leg a cell, then
/// min(`QL_REFILL_ROUNDS_MAX`, `QL_RECEIVERS` − cells) refill rounds, none
/// below zero: 3 at 1 cell, `QL_RECEIVERS` from 30 cells to 32, cells
/// past them, so never past max(`QL_RECEIVERS`, cells). A fetched stub
/// takes its leg's receiver, so it adds none. Owner: the page's assembly.
/// Crossing: with no round left the page ends short, with a cursor.
#[cfg(feature = "query")]
#[must_use]
pub const fn ql_page_receivers(cells: u16) -> QlPageReceivers {
    let cells = cells as u32;
    // The plant: the count as it stood before the reuse arm, one receiver
    // kept for a fetched stub, so a round fewer at 30 and 31 cells and
    // cells + 1 from 32.
    let (kept, spare) = if cfg!(inf_canary_ql_rounds_reserve_fetch) { (1, 1) } else { (0, 0) };
    let left = QL_RECEIVERS.saturating_sub(cells + kept);
    let rounds = if left < QL_REFILL_ROUNDS_MAX { left } else { QL_REFILL_ROUNDS_MAX };
    QlPageReceivers { rounds, receivers: cells + rounds + spare }
}

/// The recovery step budget's price (ADR-0174 A1) of one boot file
/// operation outside replay — in the start step's tier map, an open of an
/// existing tier file, a truncate, a removal, a directory listing's open
/// and each batch it reads (at most 256 names and 8 KiB, ADR-0202 D2); at
/// the hand-over, the rename that brings a quarantined extent the replayed
/// map references back under its name (ADR-0096 D3): 128 KiB, about 100 µs
/// of a device that moves 1 GiB/s, as a settle read is priced; a cold
/// listing batch reads a few directory blocks. An estimate the
/// reference-box run calibrates, never a measurement. Owner: the recovery
/// driver, which charges it per operation and, at the hand-over, runs as
/// many a turn as its budget left buys, at least one. Crossing: the step
/// yields once its charge reaches the budget, at the next unit, and the
/// next step resumes at its phase's cursor.
pub const BOOT_FILE_OP_CHARGE_BYTES: u64 = 128 << 10;

/// The accept retry's window, in injected time: after the driver parks a
/// listener's accept arm on an exhaustion or a broken-listener failure, the
/// plane's accept-retry timer owner re-arms it this long after the failure.
/// Descriptors freed outside the driver (segment files, checkpoint handles),
/// and a listener parked as broken, which no `Close` resumes, let queued
/// clients in by this retry alone. Owner: the plane's accept-retry owner,
/// armed from Idle by a window's first failure. Crossing: pacing. Failures
/// inside a window coalesce into its one arm, which falls due at most one
/// window and the deadline's rounding millisecond after the window's first
/// failure (ADR-0154 D3). While the failure persists, each retry fails
/// again, counts one error and arms one more window: one `accept(2)` a
/// window, never a spin (ADR-0118 D2), and a queued client waits one more
/// window for each failed retry.
pub const ACCEPT_RETRY: Nanos = Nanos::from_millis(100);

/// Names one `PUBSUB NUMSUB` leg asks, and one poll of its names' sort places, at most (ADR-0248
/// D4). Unit: names. Owner: the plane's `program_numsub`. Crossing: none a client sees; the next
/// leg, or the next poll, takes the rest.
// Canary: one leg asks a whole command's names.
pub const NUMSUB_LEG_NAMES: usize =
    if cfg!(inf_canary_numsub_leg_whole_command) { 1_022 } else { 64 };

/// Name bytes one `PUBSUB NUMSUB` leg of several names holds, and one poll of its names' sort
/// compares, at most: a leg, or a poll, of one name holds that name whole. Unit: bytes. Owner: the
/// plane's `program_numsub`. Crossing: pacing; a leg that is one larger name is asked of one peer
/// at a time, so one command holds in the fabric this many bytes a peer, or one name's frame.
// Canary: a leg takes its names' bytes whole.
pub const NUMSUB_LEG_BYTES: usize =
    if cfg!(inf_canary_numsub_leg_any_bytes) { 64 * 1024 * 1024 } else { 64 * 1024 };

/// Names one page of a cell's `PUBSUB CHANNELS` or `NUMPAT` walk visits, listed or not, and one
/// poll of the asker's merge takes, at most (ADR-0248 D14). Unit: names. Owner: the registry's
/// `live_page`. Crossing: none a client sees; the next page, or the next poll, takes the rest.
pub const LIVE_PAGE_NAMES: usize = 256;

/// Bytes of the names one such page visits past its first, listed or not, at most: the pattern of a
/// `CHANNELS` is matched against each. With `LIVE_PAGE_NAMES` names' frames they fit one 64 KiB
/// chunk of a reply. Unit: bytes. Owner: the registry's `live_page`. Crossing: none a client sees;
/// the next page goes on.
pub const LIVE_PAGE_BYTES: usize = 32 * 1024;

/// Bytes of a `CHANNELS` pattern that a page's leg carries, at most (ADR-0248 D14): the leg of
/// every page of every peer carries it again. Unit: bytes. Owner: the asker's `program_live`.
/// Crossing: none a client sees; the peers answer every live name, and the asker matches each as
/// it merges.
pub const LIVE_LEG_PATTERN_BYTES: usize = LIVE_PAGE_BYTES;

/// `--maxclients`'s default, the boot capacity `B` of a node assembled
/// without one (ADR-0123 A1): connections per node. Owner: the assembly,
/// which checks it with every boot value through `BootCapacity::new`.
/// Crossing: none of its own; `CONFIG SET maxclients` above the node's `B`
/// is refused whole with `BOOT_CAPACITY_REFUSAL`.
pub const MAXCLIENTS_BOOT_DEFAULT: u32 = 10_000;

/// `--shutdown-timeout-ms`'s default, in milliseconds: how long a graceful
/// stop may drain, per node. Owner: the binary, which parses the flag and
/// applies the default; it is here so the simulator holds a quiet node's
/// drain under it on injected time (`m2-clean-stop`). Crossing: a cell still
/// draining past it ends the process, exit 1, naming what holds the drain; a
/// node none of whose cells can is ended [`STOP_GRACE_MS`] later.
pub const SHUTDOWN_TIMEOUT_MS_DEFAULT: u64 = 10_000;

/// Connection slots one cell holds at most (ADR-0123 A1): the ceiling of
/// `C = max(1, B / cells)`, the connection token's slot range (2^24 − 1).
/// Unit: connection slots, and from ADR-0177 D2 `conn` tasks, per cell.
/// Owner: `BootCapacity::new`. Crossing: a boot value whose `C` passes it
/// is refused before any cell is built.
pub const CONN_TASKS_MAX: u32 = inf_runtime::MAX_SLOT;

/// Data credits the plane keeps free toward each peer for the owner pump's
/// publish fan (ADR-0192 D2): a general send stages only while more than
/// this many credits toward its peer are free, so at least one stays free
/// after it, and a fan leg, one in flight toward each peer, may take it.
/// Unit: data credits per directed cell pair. Owner: the plane's
/// `PlaneFabric`. Crossing: a general send with this many or fewer free
/// gets `NoCredit` and parks for a returned credit, as at the window's end:
/// the client sees latency, never a refusal.
pub const FAN_RESERVE_PER_PEER: u32 = 1;

/// Data credits per directed cell pair of the shipped binary's mesh; the
/// general window is this less [`FAN_RESERVE_PER_PEER`]. Unit: data
/// credits. Owner: `infinityd`'s mesh constant, built through
/// `checked_mesh_config`. Crossing: a send past the window parks for a
/// returned credit.
pub const FABRIC_CREDITS_PER_PEER: u32 = 1024;

/// Progress credits per directed cell pair of the shipped binary's mesh
/// (ADR-0229 D3, OD-2): 16, at most 16 chunks of a pair's streams in
/// flight at once. Unit: progress requests in flight. Owner: `infinityd`'s
/// mesh constant, built through `checked_mesh_config`. Crossing: a stream's
/// Next or Cancel waits for a credit in the fair cursor's turn; a data op
/// never spends one. The shipped ring holds it beside its data credits
/// (4,096 ≥ 2 × (1,024 + 16)).
pub const FABRIC_PROGRESS_CREDITS_PER_PEER: u32 = 16;

/// Data credits per directed cell pair at most (ADR-0177 D6): the ceiling
/// of `d`, the credits a mesh gives each peer, which bounds the work one
/// cell parks for one peer. Unit: data credits per directed cell pair.
/// Owner: `checked_mesh_config`, the one check of a mesh, and the three
/// per-origin deques' caps below. Crossing: a mesh with more is refused when
/// it is checked (a `const` mesh fails the build), and a plane built over
/// one refuses its assembly.
pub const FABRIC_CREDITS_PER_PEER_MAX: u32 = 1_536;

/// Frames of `Fmax` one origin's general data ops toward one peer hold in
/// bytes at most, `k` (ADR-0229 D7): a pair's account admits a general op
/// while its general bytes in flight and the op's encoded frame fit
/// `k × Fmax`, or while its general lane holds none. Unit: frames of
/// [`frame_bytes_max`] per directed cell pair. Owner: the plane's
/// `PairBytes`. Crossing: pacing; a send that does not fit waits, oldest
/// first, where a send waits for a credit, and the client sees latency,
/// never a refusal.
pub const PAIR_BYTES_FRAMES: u64 = 2;

/// Argument bytes of the largest frame a plane program builds from a stored
/// value (ADR-0229 D7), whatever `proto-max-bulk-len` says: a move's put or
/// conditional delete carries a value of `MAX_VAL_LEN` and a key of
/// `MAX_KEY_LEN`, beside fixed arguments (`INF.PUT`, a deadline, `NX`) and
/// each argument's length varint, 128 B at most. Unit: encoded argument
/// bytes. Owner: [`frame_bytes_max`]. Crossing: none; it is the floor of a
/// pair's `Fmax`, so a lowered key never shrinks a pair below `k` program
/// frames.
pub const PROGRAM_FRAME_BYTES_MAX: usize =
    inf_store::MAX_VAL_LEN + inf_store::MAX_KEY_LEN + PROGRAM_FRAME_FIXED_BYTES_MAX;

/// The fixed arguments and length varints of a program frame, at most: the
/// verb, a 20-digit deadline, `NX` and five varints fit in it.
const PROGRAM_FRAME_FIXED_BYTES_MAX: usize = 128;

/// `Fmax` (ADR-0229 D7): the encoded bytes of the largest data op this cell
/// sends, the larger of the parser's frame bound `max_frame_bytes` and
/// [`PROGRAM_FRAME_BYTES_MAX`], plus the codec's per-op overhead. A client
/// frame's arguments encode in no more bytes than its RESP frame (a length
/// varint is never wider than its decimal digits and RESP's `\r\n`s). Read
/// at the MAINTAIN that pushes the parser limits. Unit: bytes. Owner: the
/// plane's `PlaneFabric`. Crossing: a pair's capacity is `k` times it.
#[must_use]
pub const fn frame_bytes_max(max_frame_bytes: usize) -> u64 {
    // Canary: the program frame's floor dropped, so a lowered key shrinks
    // a pair below two program frames.
    let floor = if cfg!(inf_canary_pair_fmax_configured) { 0 } else { PROGRAM_FRAME_BYTES_MAX };
    let largest = if max_frame_bytes > floor { max_frame_bytes } else { floor };
    largest.saturating_add(inf_fabric::limits::APPLY_FRAME_OVERHEAD_BYTES_MAX) as u64
}

/// Data ops one cell has in flight toward its peers whose pair charge lies
/// under a token no gate minted, the accept hand-offs (ADR-0249 D7); every
/// other op's lies at its holder's index, within [`gate_holders`]. Each holds
/// one data credit from its stage to its reply's drain, so a node of `cells`
/// cells holds at most `(cells − 1) × d`. The ceiling, census name
/// `pair-charges`, filled while serving. Unit: in-flight ops per cell. Owner:
/// the plane's `PlaneFabric`, which releases each op's charge at its reply's
/// drain by its token. Crossing: derived never, as the credits bound the ops
/// in flight.
pub const PAIR_CHARGES: Cap = Cap::entries::<{ (CELLS_MAX - 1) * FABRIC_CREDITS_PER_PEER_MAX }>(
    "pair-charges",
    CapFill::Serving,
);

/// The pair-charge map's cap on a node of `cells` cells and `d` credits a
/// peer: `(cells − 1) × d`, `None` at one cell, which sends no data op.
///
/// # Errors
/// `CapError::Layout` when the cells are 0 or the product passes
/// [`PAIR_CHARGES`].
pub(crate) const fn pair_charges(cells: u16, data_credits: u32) -> Result<Option<Cap>, CapError> {
    match cells {
        0 => Err(CapError::Layout),
        1 => Ok(None),
        cells => match (cells as u32 - 1).checked_mul(data_credits) {
            Some(entries) => match Cap::derived(&PAIR_CHARGES, entries) {
                Ok(cap) => Ok(Some(cap)),
                Err(refused) => Err(refused),
            },
            None => Err(CapError::Layout),
        },
    }
}

/// Routes one consumer cell keeps for its streams' steps out (ADR-0229 D3, D4): one a step staged,
/// keyed by its peer and progress token and naming the connection its result reaches, so a node of
/// `cells` cells holds at most `(cells − 1) × progress_credits` a cell. The ceiling, census name
/// `reply-step-routes`, filled while serving. Unit: routes per consumer cell. Owner:
/// the plane's `PlaneFabric`. Crossing: a peer's count, tested before a step stages: the pump waits
/// for a slot; the map's `Full` is derived never, and a mesh past
/// [`FABRIC_PROGRESS_CREDITS_PER_PEER`] is refused at the build.
pub const REPLY_STEP_ROUTES: Cap = Cap::entries::<
    { (CELLS_MAX - 1) * FABRIC_PROGRESS_CREDITS_PER_PEER },
>("reply-step-routes", CapFill::Serving);

/// The step-route map's cap on a node of `cells` cells and `progress_credits` a peer: `(cells −
/// 1) × progress_credits`, `None` at one cell, which stages no step.
///
/// # Errors
/// `CapError::Layout` when the cells are 0, the credits pass
/// [`FABRIC_PROGRESS_CREDITS_PER_PEER`] or the product passes [`REPLY_STEP_ROUTES`].
pub(crate) const fn step_routes(
    cells: u16,
    progress_credits: u32,
) -> Result<Option<Cap>, CapError> {
    if progress_credits > FABRIC_PROGRESS_CREDITS_PER_PEER {
        return Err(CapError::Layout);
    }
    match cells {
        0 => Err(CapError::Layout),
        1 => Ok(None),
        cells => match Cap::derived(&REPLY_STEP_ROUTES, (cells as u32 - 1) * progress_credits) {
            Ok(cap) => Ok(Some(cap)),
            Err(refused) => Err(refused),
        },
    }
}

/// A connection's reply account in receivers of one reply chunk (ADR-0229
/// D8), times [`inf_fabric::limits::REPLY_CHUNK_BYTES_MAX`] its bytes: 2 MiB
/// on a node of up to 32 cells. One receiver a gate unit of its task, or one
/// for every cell where there are more, so a gather with a leg at every cell
/// fits an empty account. Unit: receivers per connection. Owner: the
/// connection's `ConnReplyBytes`. Crossing: pace. A command whose receivers
/// do not fit waits unexecuted with every command behind it until the client
/// reads; past [`CONN_QUEUE_BYTES_HIGH_WATER`] its receive stops, so a client
/// that writes on without reading blocks in its write. A subscribe-family
/// command whose confirmations pass it runs as many names a step as it holds,
/// and waits for the client's read between two. A message a publish
/// delivers is no part of it, whatever its subscriber has not read; a reply
/// over a chunk rendered whole passes it.
///
/// Private: an account's bound is read from the account, for a want sized by
/// this formula beside one admitted otherwise waits for ever.
fn conn_reply_receivers(cells: u16) -> u32 {
    // Canary: an account of eight receivers.
    if cfg!(inf_canary_reply_account_short) {
        return 8;
    }
    // Canary: one receiver short of its cells.
    let short = u32::from(cfg!(inf_canary_reply_capacity_short_one));
    GATE_UNITS_PER_CONN_TASK.max(u32::from(cells)) - short
}

/// The most receivers one command wants whole on a node of `cells` cells
/// (ADR-0249 D8): a gather's, one a cell, or an `INF.QL` page's over an index.
/// A fan takes what fits, so no other want is as wide. Unit: receivers per
/// command. Owner: the assembly, which holds it to the account's bound.
#[must_use]
pub fn widest_wants(cells: u16) -> u32 {
    #[cfg(feature = "query")]
    let page = ql_page_receivers(cells).receivers();
    #[cfg(not(feature = "query"))]
    let page = 0;
    page.max(u32::from(cells))
}

/// A connection's receivers on a node of `cells` cells, as the plane takes
/// them at assembly.
///
/// # Errors
/// `CapError::Layout` where [`widest_wants`] passes them: that command would
/// wait at an empty account for room no read makes.
pub fn reply_receivers(cells: u16) -> Result<u32, CapError> {
    let receivers = conn_reply_receivers(cells);
    if widest_wants(cells) > receivers { Err(CapError::Layout) } else { Ok(receivers) }
}

/// The streams one connection of a node of `cells` cells may have open, its
/// budget's entries (ADR-0249 D5): the replies its pump may have before it,
/// and a gather's leg a cell. Unit: entries per connection. Owner: the
/// connection's `StreamBudget`. Crossing: pace. With none free the pump
/// dispatches nothing more until a stream ends, and keeps emitting.
#[must_use]
pub fn conn_streams(cells: u16) -> u32 {
    GATE_UNITS_PER_CONN_TASK.max(u32::from(cells))
}

/// The most a subscriber may leave unread under a `pubsub` class that sets
/// neither a hard nor a soft limit, so none of its own could close it
/// (ADR-0249 D10). Unit: bytes of unsent output per connection. Owner: the
/// judge of the output limit. Crossing: the connection closes, as at an
/// output limit, and counts as one.
pub const PUSH_BYTES_MAX: u64 = 32 << 20;

/// The largest empty output block a connection keeps for its next reply
/// (ADR-0249 D8). Unit: bytes of one buffer's capacity per connection.
/// Owner: the connection's `ConnReplyBytes`. Crossing: none a client sees;
/// a larger one is freed with its last byte, and a kept one when a
/// reservation needs its room.
pub const CONN_OUT_KEEP_BYTES: usize = 65_536;

/// The most one connection's subscriptions make its node hold (ADR-0248 D8):
/// a channel's copies on its connection, in its cell's list and at its owner,
/// a pattern's first two and one on every cell, each with its overhead. Unit:
/// bytes a connection, by the charge of `pubsub::Subscriptions`; the node's
/// sum over its connections has no bound. Owner: the connection's
/// `Subscriptions`. Crossing: refuse. A `SUBSCRIBE` or `PSUBSCRIBE` that
/// would pass it answers `-ERR subscription limit reached` whole, before any
/// name changes; one of names held already is served.
pub const CONN_SUBSCRIPTION_BYTES_MAX: u32 = 64 << 20;

/// The names one step of a bare `UNSUBSCRIBE` or `PUNSUBSCRIBE`, or of a
/// closing connection's removal from its cell's registries, ends (ADR-0248
/// D1). Unit: names a step, a close's of both kinds together. Owner:
/// `plane::publish`, its `unsubscribe` and `unsubscribe_closed_conn`.
/// Crossing: a continuation. The names left wait for the cell's next turn,
/// one connection a turn and one more for each step's worth of names the
/// cell's clients gained in it, so the cell serves its other clients between
/// two steps. A bare form's step is narrower where its connection's reply
/// account confirms fewer names ([`reply_receivers`]). The client of one
/// past it may read a message between two confirmations, for a name not yet
/// ended. A closing connection receives nothing; its slot stands until its
/// last name's end, so a cell at its boot share refuses an accept until then
/// (ADR-0123 A1).
pub const SUBSCRIPTION_SLICE_NAMES: usize = 1_024;

/// The names whose connections stop counting as receivers in one turn of a
/// cell (ADR-0196 A2). Unit: names a turn, a connection's all together, since
/// `NUMSUB` and `PUBLISH` read its slot. Owner: `plane::conn`'s `Falls`,
/// which a slot's step and MAINTAIN's lap both ask. Crossing: pace. The first
/// connection of a turn that owes nothing falls whole, whatever its names,
/// and the turns after pay for them; any past the budget counts on, in
/// `PUBLISH`'s reply and in what `PUBSUB` answers, until a later turn's lap.
/// Its descriptor stays open and its share of `maxclients` taken until then,
/// so a cell at its share refuses an accept for as long.
pub const CLOSE_NAMES_TURN: usize = 16_384;

/// The time in which MAINTAIN's lap visits every connection slot once (ADR-0256 D3): 100 ms. Unit:
/// a duration a lap. Owner: the cell's connection slab. A slot waits this long for its visit, and
/// the turns that its lap's slices take: with parks of 100 ms, 200 ms in all on a cell of at most
/// [`CONN_LAP_SLICE_MIN`] slots and 900 on a larger one. `conn_state_bytes`, the sum of one whole
/// lap, is two such waits old at most. Crossing: a turn longer than this, or a clock that jumps,
/// pays for one lap and no more.
pub const CONN_LAP_PERIOD: Nanos = Nanos::from_millis(100);

/// Connection slots one turn's lap visits at most (ADR-0256 D3): 1,024, or an eighth of the slab
/// where that is more. Unit: slots a turn. Owner: the cell's connection slab. Crossing: pace, the
/// lap goes on with the next turn, so a lap that a long turn has paid for whole ends in eight turns
/// at most.
pub const CONN_LAP_SLICE_MIN: usize = 1_024;

/// Command bytes at which a connection's queue admits no further frame
/// (ADR-0229 D7), beside [`CONN_QUEUE_ENTRIES_HIGH_WATER`]: the bytes of the
/// commands PARSE queued and of the one its pump holds until it executes or
/// stages its last op. Unit: flat command bytes per connection. Owner: the
/// connection's `QueueBytes`. Crossing: pace. The reader tests it before
/// each frame, stops there and disarms the receive, so TCP pushes back; the
/// frame admitted last may pass it by its own size, so the queue holds at
/// most this less one and one frame.
pub const CONN_QUEUE_BYTES_HIGH_WATER: u64 = 1 << 20;

/// The queue's bytes at or under which a stopped reader resumes, the count
/// being at or under its own low water too (ADR-0229 D7). Unit, owner and
/// crossing: as [`CONN_QUEUE_BYTES_HIGH_WATER`].
pub const CONN_QUEUE_BYTES_LOW_WATER: u64 = 64 << 10;

/// Entries at which a connection's queue admits no further frame: commands
/// PARSE deferred and the replies it queued behind them. Unit: queued
/// entries per connection. Owner: the connection's queue. Crossing: as
/// [`CONN_QUEUE_BYTES_HIGH_WATER`], and the queue never holds more.
pub const CONN_QUEUE_ENTRIES_HIGH_WATER: usize = 1024;

/// The queue's cap, the count's mark as its deque's: its `reserve()` is the
/// count's test before each frame, and a stop on the count is one crossing.
pub const CONN_QUEUE: Cap =
    Cap::entries::<{ CONN_QUEUE_ENTRIES_HIGH_WATER as u32 }>("conn-queue", CapFill::Serving);

/// Slots a connection's queue reserves at its admission, more than its cap. musl, the released
/// binaries' libc, writes a word where a request ends and one where the slot it gave ends. At the
/// cap's 1,024 slots of 32 B those lie 4,668 B apart, on two pages an idle connection keeps
/// resident; at 1,169 the request fills the slot, and both lie beside the next slot's header, on
/// one. Unit: slots per connection. Owner: the connection's queue, whose const assertion ties the
/// count to a slot's bytes. Crossing: none; [`CONN_QUEUE_ENTRIES_HIGH_WATER`] stops the reader
/// first, and the slots past it are never filled at once. The figure is musl's alone: a release
/// of another libc or allocator reads it again, or takes the cap's count.
pub const CONN_QUEUE_BACKING_ENTRIES: usize = 1169;

/// The queued entries at or under which a stopped reader resumes, the bytes
/// being at or under [`CONN_QUEUE_BYTES_LOW_WATER`] too. Unit, owner and
/// crossing: as [`CONN_QUEUE_ENTRIES_HIGH_WATER`].
pub const CONN_QUEUE_ENTRIES_LOW_WATER: usize = 64;

/// Bytes one resume pass feeds to its cell's readers before it stops for the
/// iteration (ADR-0229 D7): a queue's refill from its low water and more, so
/// a pass resumes one connection whole at small frames. Unit: bytes per pass,
/// a slice of a stash by its length, a carry by its length up to a receive
/// buffer. Owner: PARSE's pass. Crossing: pace. The pass tests it before each
/// feed but its first slice, the reader keeps its bytes and stays Resuming,
/// and the next iteration's pass goes on there; so a pass feeds at most this,
/// one frame and two receive buffers.
pub const CONN_RESUME_PASS_BYTES: u64 = 1 << 20;

/// Bytes one entry of a per-origin deque takes at most (ADR-0177 D6): the
/// request or reply bytes sit behind one pointer, so `d` entries of a peer
/// fit one deque's backing at the ceiling of credits. Unit: bytes per
/// entry. Owner: the three entry types, each held to it by a const
/// assertion. Crossing: none at run time; a wider entry fails the build.
pub const PARKED_ENTRY_BYTES_MAX: usize = 40;

const _: () = assert!(
    FABRIC_CREDITS_PER_PEER_MAX as usize * PARKED_ENTRY_BYTES_MAX
        <= inf_foundation::limits::DEQUE_BACKING_BYTES_MAX,
    "a peer's entries at the ceiling of credits fit one deque's backing"
);

/// Namespace applies one cell parks for one origin (ADR-0177 D6): FABRIC-IN
/// diverts or parks an apply to its origin's pump. The ceiling of the
/// per-origin cap `d` (`per_origin`), under the census name `ns-applies`,
/// filled while serving. Unit: entries per origin. Owner: the plane's
/// `ns_applies`, where the origin's queue and its lanes share them (ADR-0255
/// D3). Crossing: before any effect the op is answered `Refused`
/// (`ERR cross-cell execution failed` to its client) and
/// `fabric_parked_refused` counts it; derived never, as an origin holds at
/// most `d` un-replied ops.
pub const NS_APPLIES: Cap =
    Cap::entries::<FABRIC_CREDITS_PER_PEER_MAX>("ns-applies", CapFill::Serving);

/// `INF.PUB`s one cell parks for one origin's publishers (ADR-0177 D6),
/// fanned out by the owner pump in rotation over the origins: the ceiling of
/// `d`, census name `owner-pubs`. Unit, owner (`owner_pubs`) and crossing:
/// as [`NS_APPLIES`].
pub const OWNER_PUBS: Cap =
    Cap::entries::<FABRIC_CREDITS_PER_PEER_MAX>("owner-pubs", CapFill::Serving);

/// `always` verdicts one cell holds for one origin until its fsync
/// watermark covers them (ADR-0177 D3): each enters in the step that
/// settles its apply, after its last effect (ADR-0255 D6), and leaves by
/// the `gated` task. The ceiling of `d`, census name `gated`. Unit: entries
/// per origin. Owner: the plane's `gated`. Crossing: the cell stops
/// (`gated-verdict-unheld`), as the effect is staged and would have no
/// reply; derived never, as an origin holds at most `d` un-replied ops.
pub const GATED_VERDICTS: Cap =
    Cap::entries::<FABRIC_CREDITS_PER_PEER_MAX>("gated", CapFill::Serving);

/// One per-origin deque's cap over a mesh's `data_credits` (ADR-0177 D1,
/// D6): `ceiling`'s name, `data_credits` entries.
///
/// # Errors
/// `CapError::Layout` when `data_credits` is 0 or above the ceiling.
pub(crate) const fn per_origin(ceiling: &Cap, data_credits: u32) -> Result<Cap, CapError> {
    #[cfg(not(any(
        inf_canary_parked_deque_of_one,
        inf_canary_parked_op_deque_of_one,
        inf_canary_parked_cap_short
    )))]
    let entries = data_credits;
    // Canary: one entry an origin, under the credits a peer may have
    // un-replied, so the second verdict that waits has no room.
    #[cfg(inf_canary_parked_deque_of_one)]
    let entries = {
        let _ = data_credits;
        1
    };
    // Canary: one entry an origin for the ops that wait, so the second is
    // refused. A verdict's deque keeps its credits: short, it stops the cell
    // before a parked op is refused.
    #[cfg(inf_canary_parked_op_deque_of_one)]
    let entries = match ceiling.name().as_bytes() {
        b"gated" => data_credits,
        _ => 1,
    };
    // Canary: two entries short of the credits, one under the general
    // window an origin may fill, a verdict's deque spared as above.
    #[cfg(inf_canary_parked_cap_short)]
    let entries = match ceiling.name().as_bytes() {
        b"gated" => data_credits,
        _ => data_credits.saturating_sub(2),
    };
    Cap::derived(ceiling, entries)
}

/// `conn` tasks one cell holds (ADR-0177 D2): one per connection slot that
/// is not vacant, made in the step that admits its connection and ending
/// when that slot retires. The ceiling of the class's cap `C`, the cell's
/// connection share (`conn_tasks`), census name `conn-tasks`, filled while
/// serving. Unit: tasks per cell. Owner: the cell's executor, through the
/// plane's task table (`plane/tasks.rs`). Crossing: the accept is refused
/// with Redis's `maxclients` frame and a close, before anything ran.
pub const CONN_TASKS: Cap = Cap::entries::<CONN_TASKS_MAX>("conn-tasks", CapFill::Serving);

/// The doubled-`conn` canary's plant: the class over `(1 + k) C` slots,
/// `k = ⌈512 KiB ÷ (C × s)⌉` from the class's stride `s`, so its rise passes
/// the idle-resident tool's 256 KiB control a cell whatever the stride.
#[cfg(inf_canary_conn_slots_doubled)]
pub(crate) fn conn_slots_doubled(cap: Cap, stride: usize) -> Result<Cap, CapError> {
    let share = u64::from(cap.entries_max());
    let bytes = share * u64::try_from(stride).map_err(|_| CapError::Layout)?;
    let k = (512 * 1024u64).div_ceil(bytes.max(1));
    let entries = u32::try_from(share * (1 + k)).map_err(|_| CapError::Layout)?;
    Cap::derived(&CONN_TASKS, entries)
}

/// Cells one node runs at most: the key slots one cell owns at least one
/// of. Unit: cells per node. Owner: `CellCount::new`, which refuses more.
/// A node of more cells than a producer's stream slots does not assemble
/// a plane ([`reply_stream_limits`]).
pub const CELLS_MAX: u32 = inf_foundation::SLOT_COUNT as u32;

/// `ns-apply` tasks one cell holds (ADR-0177 D2): one long-lived pump per
/// peer, made at plane start, before the cell serves, and never ending. The
/// ceiling of `N − 1`, census name `ns-apply-tasks`, filled whole at
/// assembly. Unit: tasks per cell. Owner: the plane's task table. Crossing:
/// none while serving; a plane start that asks past it ends the assembly
/// with `ns-apply-tasks-full-at-assembly`.
pub const NS_APPLY_TASKS: Cap =
    Cap::entries::<{ CELLS_MAX - 1 }>("ns-apply-tasks", CapFill::Assembly);

/// `owner-pub` tasks one cell holds (ADR-0177 D2): the one long-lived owner
/// publish pump of a cell with peers, made at plane start. Census name
/// `owner-pub-tasks`, filled whole at assembly. Unit, owner and crossing:
/// as [`NS_APPLY_TASKS`].
pub const OWNER_PUB_TASKS: Cap = Cap::entries::<1>("owner-pub-tasks", CapFill::Assembly);

/// `blob-lane` tasks one cell holds (ADR-0255 D3): each runs lanes, one at a
/// time, and ends when none waits. As many as the extents a cell has in
/// flight, so a lane that writes one finds a unit when it finds a task but
/// for the cell's own connections. Census name `blob-lane-tasks`. Unit: tasks
/// per cell of a node of more than one. Owner: the plane's task table.
/// Crossing: pace; a lane waits in line, holding nothing but its commands.
pub const BLOB_LANE_TASKS: Cap = Cap::entries::<16>("blob-lane-tasks", CapFill::Serving);

/// Lanes a cell has open at once that a plain `SET` opened to read the cold
/// record it displaces (ADR-0278 D9): half of [`BLOB_LANE_TASKS`], so extents
/// keep the other half. Fewer where the cell's cold queue has fewer reads in
/// flight (`COLD-READ-QD`). Unit: lanes per cell. Owner: the plane's
/// `ns_applies`. Crossing: pace; the write reads on its pump, and
/// `read_lanes_full` counts it.
pub const READ_LANES_MAX: u32 = 8;
const _: () = assert!(READ_LANES_MAX * 2 <= BLOB_LANE_TASKS.entries_max(), "half of the tasks");

/// Lanes of one origin that an `APPEND` or a `SETRANGE` opened, a write only
/// its owner can judge (ADR-0255 D3). Unit: lanes per origin. Owner: the
/// plane's `ns_applies`. Crossing: the next such write is answered
/// `-TRYAGAIN` before any effect and `blob_writes_refused` counts it.
pub const BLOB_WRITES_JUDGED_MAX: u32 = 128;

/// Blob writes one origin has in flight toward one peer, of those its own
/// arguments show it (ADR-0255 D3): each holds a data credit until its reply,
/// which waits for the device. They hold one [`frame_bytes_max`] of the pair's
/// [`PAIR_BYTES_FRAMES`] at most, or one frame of any size. Unit: data ops per
/// directed cell pair. Owner: the plane's `PairBytes`. Crossing: pacing; the
/// next waits in the pair's list of blob writes, oldest first, and the client
/// sees latency, never a refusal.
pub const BLOB_WRITES_SENT_MAX: u32 = 128;

/// Free general credits a pair keeps when a command goes that stands behind
/// its connection's own un-replied one in a tiered namespace (ADR-0255 D3):
/// more than half of the general window of a mesh of `data_credits`. Such a
/// command may wait in a lane, and one that reads a value for an extent's
/// bytes, with its credit held; the two together are half of the window at
/// most, a first read's place counted and not asked of the free credits, which
/// other commands may hold for good. Unit: data credits per directed cell pair.
/// Owner: the plane's `PairBytes`. Crossing: pacing; the first waits for its
/// connection's next reply, a read in the pair's line of reads.
pub const fn pipeline_credits_free_min(data_credits: u32) -> u32 {
    data_credits.saturating_sub(FAN_RESERVE_PER_PEER) / 2 + 1
}

/// [`pipeline_credits_free_min`] of the shipped mesh.
pub const PIPELINE_CREDITS_FREE_MIN: u32 = pipeline_credits_free_min(FABRIC_CREDITS_PER_PEER);

/// What of a pair's general window may wait for the device at most, on the
/// shipped mesh: half for followers and first reads together, as
/// [`PIPELINE_CREDITS_FREE_MIN`] leaves it; the blob writes the origin sees;
/// and the lanes that only the owner could judge. A connection with nothing
/// un-replied at that owner finds a credit among the rest.
const CREDITS_THAT_WAIT_MAX: u32 =
    FABRIC_CREDITS_PER_PEER - FAN_RESERVE_PER_PEER - (PIPELINE_CREDITS_FREE_MIN - 1)
        + BLOB_WRITES_SENT_MAX
        + BLOB_WRITES_JUDGED_MAX;
const _: () = assert!(
    CREDITS_THAT_WAIT_MAX < FABRIC_CREDITS_PER_PEER - FAN_RESERVE_PER_PEER,
    "what may wait for the device leaves a credit to a first command"
);

/// Bytes one `blob-lane` task's slot takes at most: 16 of them are resident
/// at a cell that has peers. Unit: bytes per task slot. Owner: `lane_task`,
/// whose stride the task table's test reads. Crossing: none at run time; a
/// wider future fails that test.
pub const BLOB_LANE_FUTURE_BYTES_MAX: usize = 8 << 10;

/// `gated` tasks one cell holds (ADR-0177 D2, D3): the one long-lived task
/// that publishes the cell's `always` verdicts, made at plane start. Census
/// name `gated-tasks`, filled whole at assembly. Unit, owner and crossing:
/// as [`NS_APPLY_TASKS`].
pub const GATED_TASKS: Cap = Cap::entries::<1>("gated-tasks", CapFill::Assembly);

/// Restarts of one key's loop inside one tiered command: a cold read, or a
/// wait, during which another command or MAINTAIN moved or deleted the very
/// record the command had chosen, so it begins again. Three loops count their
/// own: the resolve's reads, a write's attempts, a delete's. The resolve runs
/// whole, its own bound with it, inside each turn of the other two. A wait for
/// staging room is no restart. Unit: restarts of one loop for one key. Owner:
/// the command. Crossing: refuse — `BUSY`, with nothing of that key staged,
/// for the client to retry. A write's and a delete's restarts are counted in
/// `tiering_write_replans`; the resolve's are not, and its refusal is one of
/// `tiering_cold_read_errors`.
pub const KEY_RESTARTS_MAX: u8 = 32;

/// Tiered namespaces whose compaction one cell runs at once (ADR-0177 D2's
/// `K`, ADR-0148 D1's lifetimes): 64. Unit: compaction chains per cell.
/// Owner: MAINTAIN, which takes a namespace's compaction read only while
/// the class has room. Crossing: pace — the read is not taken, nothing is
/// marked in flight, `tier_maint_task_waits` counts it, and the next
/// MAINTAIN starts at the first namespace it paced.
pub const TIER_MAINT_NAMESPACES: u32 = 64;

/// `compact` tasks one cell holds (ADR-0177 D2): one read chain per tiered
/// namespace, made by MAINTAIN under a permit and ending at the chain's end.
/// Census name `compact-tasks`, filled while serving. Unit: tasks per cell.
/// Owner and crossing: [`TIER_MAINT_NAMESPACES`]'s.
pub const COMPACT_TASKS: Cap =
    Cap::entries::<TIER_MAINT_NAMESPACES>("compact-tasks", CapFill::Serving);

/// `shadow` tasks one cell holds (ADR-0177 D2): four shadow reads in flight
/// per tiered namespace (`inf_store::SHADOW_READS_IN_FLIGHT`), each made by
/// MAINTAIN under a permit and ending at its read's end. Census name
/// `shadow-tasks`, filled while serving. Unit: tasks per cell. Owner and
/// crossing: [`TIER_MAINT_NAMESPACES`]'s.
pub const SHADOW_TASKS: Cap =
    Cap::entries::<{ 4 * TIER_MAINT_NAMESPACES }>("shadow-tasks", CapFill::Serving);

const _: () = assert!(
    inf_store::SHADOW_READS_IN_FLIGHT as u32 * TIER_MAINT_NAMESPACES == SHADOW_TASKS.entries_max(),
    "the shadow class holds every tiered namespace's reads in flight"
);

/// `idx-rebuild` tasks one cell holds (ADR-0233 D1, D2): one, a const, not
/// derived. Each runs the cell's own `REBUILD` program for a request its
/// MAINTAIN found asked, made under a permit and ending with its program;
/// every index DDL program holds the node's one DDL ticket, so a second slot
/// would only park a second program on it. Census name `idx-rebuild-tasks`,
/// filled while serving. Unit: tasks per cell. Owner: MAINTAIN's step (2).
/// Crossing: pace — step (2) starts nothing, the request stays asked and
/// answers `CapacityBusy(Index)`, counted in `idx_rebuild_requests_waiting`.
pub const IDX_REBUILD_TASKS: Cap = Cap::entries::<1>("idx-rebuild-tasks", CapFill::Serving);

/// Gate units one `idx-rebuild` task holds (ADR-0233 D4): one, taken with
/// its permit in the same step and returned when its program ends; each fan
/// of the program awaits a leg's reply before it sends the next. Unit: gate
/// units per task. Owner: the fabric gate. Crossing: pace — a fan sends one
/// leg at a time.
pub const GATE_UNITS_PER_IDX_REBUILD_TASK: u32 = 1;

/// The floor of [`IDX_REBUILD_RETRY`]: 100 ms of the loop's injected clock.
/// No build or test passes a delay below it (a const assertion).
pub const IDX_REBUILD_RETRY_MIN: Nanos = Nanos::from_millis(100);

/// A cell's retry delay after its own rebuild program was refused (ADR-0216
/// D6): 1 s of the loop's injected monotonic clock, from the refusal to the
/// cell's next program, whichever request is next. Unit: nanoseconds per
/// cell. Owner: MAINTAIN's step (2), which starts no program before it
/// passes (inclusive). Crossing: pace — the cell's requests wait asked and
/// answer `CapacityBusy(Index)`; a refusal no retry clears (a spent
/// generation counter) is `Stuck`, `LimitReached(Index)`.
pub const IDX_REBUILD_RETRY: Nanos = Nanos::from_millis(1_000);

const _: () = assert!(
    IDX_REBUILD_RETRY.0 >= IDX_REBUILD_RETRY_MIN.0,
    "the rebuild retry delay is at least its floor"
);

/// The plane's task classes' caps on one cell (ADR-0233 D2): `conn` at the
/// cell's connection share; the three peer pumps' at `cells − 1`, 1 and 1,
/// none at one cell; `compact`, `shadow` and `idx-rebuild` at their consts.
pub(crate) struct PlaneTaskCaps {
    pub(crate) conn: Cap,
    pub(crate) peers: Option<PeerTaskCaps>,
    pub(crate) compact: Cap,
    pub(crate) shadow: Cap,
    pub(crate) idx_rebuild: Cap,
}

/// The peer pumps' caps of a cell with peers.
pub(crate) struct PeerTaskCaps {
    pub(crate) ns_apply: Cap,
    pub(crate) owner_pub: Cap,
    pub(crate) gated: Cap,
    pub(crate) blob_lane: Cap,
}

/// The caps of a cell holding `conn_share` connection slots of a node of
/// `cells` cells (ADR-0177 D1: each a derived `Cap` under its ceiling).
///
/// # Errors
/// `CapError::Layout` when the share is 0 or above `CONN_TASKS_MAX`, or the
/// cells are 0 or above `CELLS_MAX`.
pub(crate) const fn plane_task_caps(
    conn_share: u32,
    cells: u16,
) -> Result<PlaneTaskCaps, CapError> {
    let conn = match Cap::derived(&CONN_TASKS, conn_share) {
        Ok(conn) => conn,
        Err(refused) => return Err(refused),
    };
    let peers = match cells {
        0 => return Err(CapError::Layout),
        1 => None,
        cells => {
            let ns_apply = match Cap::derived(&NS_APPLY_TASKS, cells as u32 - 1) {
                Ok(cap) => cap,
                Err(refused) => return Err(refused),
            };
            Some(PeerTaskCaps {
                ns_apply,
                owner_pub: OWNER_PUB_TASKS,
                gated: GATED_TASKS,
                blob_lane: BLOB_LANE_TASKS,
            })
        }
    };
    Ok(PlaneTaskCaps {
        conn,
        peers,
        compact: COMPACT_TASKS,
        shadow: SHADOW_TASKS,
        idx_rebuild: IDX_REBUILD_TASKS,
    })
}

/// Every task class's ceiling, as one cell of the most cells and the largest share holds them:
/// the caps [`WAIT_NODES_MAX`] sums.
const TASK_CEILINGS: PlaneTaskCaps = PlaneTaskCaps {
    conn: CONN_TASKS,
    peers: Some(PeerTaskCaps {
        ns_apply: NS_APPLY_TASKS,
        owner_pub: OWNER_PUB_TASKS,
        gated: GATED_TASKS,
        blob_lane: BLOB_LANE_TASKS,
    }),
    compact: COMPACT_TASKS,
    shadow: SHADOW_TASKS,
    idx_rebuild: IDX_REBUILD_TASKS,
};

/// The task slots of a cell of `caps`: every class's cap, each named, so a class the struct
/// gains is a compile error here and in [`TASK_CEILINGS`] until it is counted. Each cap is at
/// most its ceiling, so the sum is at most [`WAIT_NODES_MAX`]'s, which the compiler evaluates.
const fn task_slots(caps: &PlaneTaskCaps) -> u32 {
    let PlaneTaskCaps { conn, peers, compact, shadow, idx_rebuild } = caps;
    let mut slots = conn.entries_max()
        + compact.entries_max()
        + shadow.entries_max()
        + idx_rebuild.entries_max();
    if let Some(PeerTaskCaps { ns_apply, owner_pub, gated, blob_lane }) = peers {
        slots += ns_apply.entries_max()
            + owner_pub.entries_max()
            + gated.entries_max()
            + blob_lane.entries_max();
    }
    slots
}

/// Wait nodes one cell holds at most (ADR-0177 D5): one for each live task's one parked wait, so
/// the task slots of every class at its ceiling. Unit: nodes per cell.
pub const WAIT_NODES_MAX: u32 = task_slots(&TASK_CEILINGS);

/// The cell's pool of wait nodes (ADR-0177 D5): `T`, one node for each task slot of the cell's
/// classes, which every wait list of the cell takes. The ceiling of the derived cap
/// ([`wait_nodes`]), census name `wait-nodes`, filled while serving. Unit: nodes per cell.
/// Owner: the plane, which builds the pool before the cell serves. Crossing: derived never, as
/// a task holds at most one parked wait.
pub const WAIT_NODES: Cap = Cap::entries::<WAIT_NODES_MAX>("wait-nodes", CapFill::Serving);

/// The pool of a cell of `caps` (ADR-0177 D5): its task slots, `T`.
///
/// # Errors
/// `CapError::Layout` when `T` passes [`WAIT_NODES_MAX`]; derived never.
pub(crate) const fn wait_nodes(caps: &PlaneTaskCaps) -> Result<Cap, CapError> {
    let nodes = task_slots(caps);
    // Canary: the pool is built over (1 + k) T nodes, and the gate's entry array with it, k
    // the fewest whose nodes' and entries' bytes pass ten times the idle-resident tool's
    // 256 KiB control a cell, so the idle node's resident rise is one the tool gives a verdict
    // on.
    #[cfg(inf_canary_wait_nodes_oversized)]
    let nodes = nodes * (1 + wait_nodes_oversized_k(nodes));
    Cap::derived(&WAIT_NODES, nodes)
}

/// The oversized-pool canary's `k` at `nodes`: the fewest counts of `nodes` whose bytes, a
/// node's slot and the watermark gate's entry each, pass ten times the idle-resident tool's
/// 256 KiB control a cell, 2,621,440 B, at the strides the build reads. The entry array is
/// built at the pool's cap (ADR-0177 D5), so the plant grows both.
#[cfg(any(all(test, feature = "doc"), inf_canary_wait_nodes_oversized))]
pub(crate) const fn wait_nodes_oversized_k(nodes: u32) -> u32 {
    let stride =
        (inf_runtime::WaitNodes::NODE_SLOT_BYTES + inf_runtime::WatermarkGate::ENTRY_BYTES) as u64;
    let per_count = nodes as u64 * stride;
    (WAIT_NODES_PLANT_FLOOR_BYTES / per_count + 1) as u32
}

/// The bytes a cell the oversized-pool canary must pass: ten times the idle-resident tool's
/// 256 KiB control a cell, the least resident rise the tool separates from its control.
#[cfg(any(all(test, feature = "doc"), inf_canary_wait_nodes_oversized))]
pub(crate) const WAIT_NODES_PLANT_FLOOR_BYTES: u64 = 10 * 262_144;

/// Lines where a directed pair's sends wait at their origin (ADR-0255 D3): its FIFO, its first
/// reads of a value and its blob writes. Unit: lines per pair. Owner: the plane's `PairBytes`.
/// Crossing: none, a send has one line by its pace.
pub const LINES_PER_PAIR: u32 = 3;

/// Keys one cell's credit wait list holds (ADR-0177 D5): one a line of each peer's pair, each held
/// from the list's build, before the cell serves; a cell of a node of one cell holds none and
/// builds no map. The ceiling of `3 (cells − 1)`, census name `credit-waiter-keys`, filled whole
/// at assembly. Unit: keys per cell. Owner: the plane's credit list. Crossing: none while serving;
/// a build past it ends the assembly with `credit-waiter-keys-full-at-assembly`.
pub const CREDIT_WAITER_KEYS: Cap =
    Cap::entries::<{ LINES_PER_PAIR * (CELLS_MAX - 1) }>("credit-waiter-keys", CapFill::Assembly);

/// Keys one cell's pair-head wait list holds (ADR-0229 D7): one a line of each peer's pair, the
/// head of each line waiting there for its pair's next wake. The ceiling of `3 (cells − 1)`,
/// census name `pair-head-keys`, filled whole at assembly. Unit, owner and crossing: as
/// [`CREDIT_WAITER_KEYS`], the plane's pair-head list.
pub const PAIR_HEAD_KEYS: Cap =
    Cap::entries::<{ LINES_PER_PAIR * (CELLS_MAX - 1) }>("pair-head-keys", CapFill::Assembly);

/// The pair-head list's keys of a node of `cells` cells: as [`credit_waiter_keys`].
///
/// # Errors
/// `CapError::Layout` when the cells are 0 or above `CELLS_MAX`.
pub(crate) const fn pair_head_keys(cells: u16) -> Result<Option<Cap>, CapError> {
    match cells {
        0 => Err(CapError::Layout),
        1 => Ok(None),
        cells => match Cap::derived(&PAIR_HEAD_KEYS, LINES_PER_PAIR * (cells as u32 - 1)) {
            Ok(cap) => Ok(Some(cap)),
            Err(refused) => Err(refused),
        },
    }
}

/// Keys the DDL wait list holds (ADR-0177 D5): the one key its pumps wait on, held from the
/// list's build. Census name `ddl-waiter-keys`, filled whole at assembly. Unit, owner and
/// crossing: as [`CREDIT_WAITER_KEYS`], the plane's DDL list.
pub const DDL_WAITER_KEYS: Cap = Cap::entries::<1>("ddl-waiter-keys", CapFill::Assembly);

/// Keys the checkpoint wait list holds (ADR-0177 D5): the one key its pumps wait on, held from
/// the list's build. Census name `ckpt-waiter-keys`, filled whole at assembly. Unit, owner and
/// crossing: as [`CREDIT_WAITER_KEYS`], the plane's checkpoint list.
pub const CKPT_WAITER_KEYS: Cap = Cap::entries::<1>("ckpt-waiter-keys", CapFill::Assembly);

/// The credit list's keys of a node of `cells` cells: `3 (cells − 1)`, `None` at one cell.
///
/// # Errors
/// `CapError::Layout` when the cells are 0 or above `CELLS_MAX`.
pub(crate) const fn credit_waiter_keys(cells: u16) -> Result<Option<Cap>, CapError> {
    match cells {
        0 => Err(CapError::Layout),
        1 => Ok(None),
        cells => match Cap::derived(&CREDIT_WAITER_KEYS, LINES_PER_PAIR * (cells as u32 - 1)) {
            Ok(cap) => Ok(Some(cap)),
            Err(refused) => Err(refused),
        },
    }
}

/// Lane visits one pass of the control thread's retirement worker makes
/// (ADR-0156 D3, D4), an empty lane's visit included. Owner: the worker.
/// Crossing: the pass ends, and the next resumes at the lane after the last
/// one visited, so every lane is visited within `⌈cells / 64⌉` passes.
pub const RETIRE_WORKER_VISITS_PER_PASS: usize = 64;

/// Jobs one pass of the retirement worker runs: a file's final close and
/// its unlink each. Owner: the worker. Crossing: the pass ends, the rest of
/// a ready lane's jobs waiting in its ring for the next pass, so a message
/// behind it waits at most one pass of 8 unlinks.
pub const RETIRE_WORKER_JOBS_PER_PASS: usize = 8;

/// Injected time a tier file whose close or unlink failed waits before its
/// next offer, from the consumption of that failure (ADR-0156 D3: no sooner
/// than one injected millisecond). Owner: the file's position on its cell.
/// Crossing: the walk passes the file until then, moving it behind its
/// position's other owners; the retirement timer role wakes the cell at
/// its due, and that iteration's walk offers it.
pub const TIER_RETIRE_RETRY_NS: Nanos = Nanos(1_000_000);

/// The least pause between two checkpoints that disk pressure begins while a
/// write stands refused (ADR-0236 A2.2), from the end of the one: 1 s, twice
/// that after one since which no byte left the disk, doubled by each more in a
/// row up to [`PRESSURE_CHECKPOINT_MIN_NS`]. Unit: injected nanoseconds, a cell.
/// Owner: the cell's `PressurePace`. Crossing: pacing, the next one waits; one
/// that an operator or the log's growth begins waits for none.
pub const PRESSURE_CHECKPOINT_REFUSED_MIN_NS: Nanos = Nanos::from_secs(1);

/// The same pause where no write stands refused, and the longest of those where
/// one does. Unit, owner and crossing: as
/// [`PRESSURE_CHECKPOINT_REFUSED_MIN_NS`].
pub const PRESSURE_CHECKPOINT_MIN_NS: Nanos = Nanos::from_secs(30);

/// A pressure checkpoint is thin where the room it made is under one part in
/// this many of the bytes written for it: its file and the copies compaction
/// made before it (ADR-0236 A2.2). Owner: the cell's `PressurePace`. Crossing:
/// the next one waits as long as those bytes take at
/// [`PRESSURE_THIN_BYTES_PER_S`], or until emptied files hold that part of them.
pub const PRESSURE_THIN_RATIO: u64 = 8;

/// The rate at which a thin pressure checkpoint is paid off. Unit: bytes a
/// second, a cell. Owner and crossing: as [`PRESSURE_THIN_RATIO`].
pub const PRESSURE_THIN_BYTES_PER_S: u64 = 8 << 20;

/// Sealed tier files of one table past which its cell's pressure checkpoints
/// keep [`PRESSURE_CHECKPOINT_MIN_NS`] whatever is refused: each landing seals
/// the open file of every tiered table that took a write, and no compaction
/// takes back a neighbour's that are all live (ADR-0236 A2.2). Unit: files, a
/// table. Owner: the cell's `PressurePace`. Crossing: pacing.
pub const PRESSURE_TIER_FILES: usize = 1_024;

/// Owner visits one cell's retirement walk makes a turn (ADR-0156 D4), its
/// consumed results included: a pinned or not-yet-due owner's visit counts
/// as an offered one's, each one Maintenance unit. Owner: the cell's walk.
/// Crossing: the turn ends, and the next starts at the position after the
/// turn's first, so every pending position is a turn's first within 64
/// turns.
pub const TIER_RETIRE_VISITS_PER_TURN: u32 = 64;

/// Job offers one cell's retirement walk makes a turn, an offer deferred
/// for want of a free job position included (ADR-0156 D2, D4). Owner: the
/// cell's walk. Crossing: the turn ends; the owner stays where it is, at
/// its catalog's end or its list's pass, for the next turn.
pub const TIER_RETIRE_OFFERS_PER_TURN: u32 = 8;

/// A pool of wait nodes for a test's own gates and lists.
#[cfg(test)]
pub(crate) const TEST_WAIT_NODES: Cap = Cap::entries::<64>("test-wait-nodes", CapFill::Serving);

/// Live holders one connection task may have on its cell's fabric gate
/// (ADR-0177 D2, D4): its remote ops in flight. Replies that land out of
/// order park in their holders until emitted, so this also bounds a
/// connection's parked replies. Unit: gate units per `conn` task. Owner:
/// the fabric gate, which issues them with the task at its admission.
/// Crossing: pace — a pump dispatches a command only while a unit is free,
/// and a fan with every unit out settles its oldest leg before it sends
/// the next, so a fan wider than this runs in windows.
pub const GATE_UNITS_PER_CONN_TASK: u32 = 32;

/// The units a cell's fabric gate issues to its tasks (ADR-0233 D2, D4):
/// `Σ T_j × W_j`, 32 a `conn` slot, `cells − 1` for the `owner-pub` pump and
/// one an `idx-rebuild` slot, at every cell count, one cell too, so a granted
/// permit always finds its unit; the other classes send nothing. Every class
/// is named, so a class the caps gain is a compile error here until its
/// units are counted.
pub(crate) const fn gate_units(caps: &PlaneTaskCaps) -> u32 {
    let PlaneTaskCaps { conn, peers, compact: _, shadow: _, idx_rebuild } = caps;
    let own = conn.entries_max() * GATE_UNITS_PER_CONN_TASK
        + idx_rebuild.entries_max() * GATE_UNITS_PER_IDX_REBUILD_TASK;
    match peers {
        None => own,
        // The `owner-pub` pump's one unit per peer, its own slots aside: the
        // `ns-apply` class's `cells − 1` slots. `gated` and `blob-lane` send
        // nothing.
        Some(PeerTaskCaps { ns_apply, owner_pub: _, gated: _, blob_lane: _ }) => {
            own + ns_apply.entries_max()
        }
    }
}

/// A cell's fabric gate holders (ADR-0177 D4): `H = Σ T_j × W_j + (cells − 1)
/// × d`, the units its tasks hold and one orphan for each op a peer may leave
/// unanswered; `None` at one cell, which sends no request. The plane's column
/// of pair charges is reserved at the same cap, one place a holder index: the
/// gate refuses first, and a key past it charges the map.
///
/// # Errors
/// `CapError::Layout` when `H` passes `GATE_HOLDERS_MAX`, before the cell
/// serves.
pub(crate) const fn gate_holders(
    caps: &PlaneTaskCaps,
    cells: u16,
    data_credits: u32,
) -> Result<Option<Cap>, CapError> {
    if cells <= 1 {
        return Ok(None);
    }
    let holders = gate_units(caps) as u64 + (cells as u64 - 1) * data_credits as u64;
    // Canary: the gate is built over twice its holders, which the idle
    // node's resident set must show.
    #[cfg(inf_canary_gate_holders_doubled)]
    let holders = 2 * holders;
    if holders > u32::MAX as u64 {
        return Err(CapError::Layout);
    }
    match Cap::derived(&inf_runtime::limits::GATE_HOLDERS, holders as u32) {
        Ok(cap) => Ok(Some(cap)),
        Err(refused) => Err(refused),
    }
}

/// Verdicts the `gated` task publishes in one poll (ADR-0177 D3). Unit:
/// replies per poll. Owner: the `gated` task, inside a poll, so charged to
/// Foreground. Crossing: the task yields and is polled again in ready
/// order, so an origin's verdicts never hold the loop past one poll.
pub const GATED_REPLIES_PER_POLL: usize = 1_024;

/// Ring slots per directed cell pair of the shipped binary's mesh: a power
/// of two with reply headroom over [`FABRIC_CREDITS_PER_PEER`]. Unit: ring
/// slots. Owner: `infinityd`'s mesh constant, built through
/// `checked_mesh_config`. Crossing: none at run time; a pair the check
/// refuses fails the build.
pub const FABRIC_RING_SLOTS_PER_PEER: usize = 4096;

/// The longest a boot waits for the data directory's own lock, milliseconds
/// from its first try (ADR-0222 D2). Owner: the assembly's wait, before any
/// cell. Past it the boot is refused, exit 1, with nothing read or changed; a
/// later boot tries again.
pub const OWNER_WRITES_WAIT_MS_MAX: u64 = 60_000;

/// Milliseconds between two tries for the data directory's own lock: the
/// resolution of the wait, and how late a stop request in it is served
/// (ADR-0222 D2). Owner: the assembly's wait. Nothing crosses it.
pub const OWNER_WRITES_POLL_MS: u64 = 2;

/// Milliseconds past `--shutdown-timeout-ms` a stop may still take, per node,
/// counted with it from the supervisor's own read of the signal (ADR-0231 D3).
/// It keeps the better line first: a cell that still runs, and read the signal
/// within the grace of the supervisor's read, ends the node at its own deadline
/// with the wait that holds its drain. Owner: the binary's supervisor.
/// Crossing: the process ends at once, exit 1, running no handler and no
/// destructor, with a line naming each cell not ended and its last report.
pub const STOP_GRACE_MS: u64 = 5_000;

/// Bytes read of `/proc/locks`, over every pass, to name who holds the data
/// directory's lock (ADR-0222 D2). Owner: the wait's lines. A holder past
/// them is not named.
pub const PROC_LOCKS_READ_BYTES_MAX: u64 = 1 << 20;

/// Passes over `/proc/locks` to name that holder: one pass can miss a lock
/// that is held throughout. Owner: the wait's lines. Crossing: a holder none
/// of them shows is not named; the refusal, which is the lock's own answer,
/// stands.
pub const PROC_LOCKS_PASSES_MAX: u32 = 8;

/// S: a producer cell's stream slots and its hold table's owner records,
/// one of each a stream over one chunk, over every connection of the node,
/// resident from boot (ADR-0229 D9). Owner: the producer cell. Crossing: an
/// open at S ends the stalest read stream if it is stalled, else it is
/// refused `-TRYAGAIN reply capacity in use` before any effect.
pub const REPLY_STREAMS_PER_CELL_MAX: u32 = 1_024;

/// A read stream whose consumer has owed its `Next` this long on its
/// producer's stall clock is stalled: a cap an open meets may end it
/// (ADR-0229 D9). Owner: the producer cell.
pub const REPLY_STREAM_STALLED_MS: u64 = 10_000;

/// The most one pass adds to a producer's stall clock, ten park ceilings:
/// a running cell's passes are its park and its work apart, so its stall
/// clock is its clock, and a whole-process pause adds this alone
/// (ADR-0229 D9). Owner: the producer cell.
pub const REPLY_STREAM_PAUSE_MS: u64 = 1_000;

/// How long after a stream's last answer its consumer cell asks its producer
/// to keep it, while the stream waits its turn or its chunk stands in `out`,
/// a `Next` out of the question (ADR-0249 D9, *The Keep*). Unit:
/// milliseconds of the consumer cell's stall clock. Owner: the consumer's
/// stream entry. Crossing: a Keep is wanted while the client takes what it
/// is offered ([`REPLY_STREAM_LIVE_MS`]).
pub const REPLY_STREAM_KEEP_MS: u64 = 2_000;

/// How long a connection's send may stand untaken before its client reads as
/// silent and its waiting streams are kept no more, three periods (ADR-0249
/// D9). Unit: milliseconds of the consumer cell's stall clock. Owner: the
/// connection. Crossing: no Keep, so 10 s later an open at a full producer
/// may end the stream.
pub const REPLY_STREAM_LIVE_MS: u64 = 3 * REPLY_STREAM_KEEP_MS;

/// The three, as the store's hold table takes them at assembly.
const REPLY_STREAM_LIMITS: inf_store::StreamLimits = inf_store::StreamLimits {
    streams_max: REPLY_STREAMS_PER_CELL_MAX,
    stalled_ms: REPLY_STREAM_STALLED_MS,
    pause_ms: REPLY_STREAM_PAUSE_MS,
};

/// The stream limits a cell of a node of `cells` cells takes at assembly:
/// the one place the plane, and every test or sim that builds a producer
/// cell without one, takes the server's values from (ADR-0229 D9).
///
/// # Errors
/// `CapError::Layout` for a node of more cells than S: one connection's
/// stream budget is the cell count past 32 cells, and it must fit an empty
/// table at one cell.
pub fn reply_stream_limits(cells: u16) -> Result<inf_store::StreamLimits, CapError> {
    if u32::from(cells) > REPLY_STREAMS_PER_CELL_MAX {
        return Err(CapError::Layout);
    }
    Ok(REPLY_STREAM_LIMITS)
}

const _: () = assert!(REPLY_STREAMS_PER_CELL_MAX <= inf_store::REPLY_STREAM_OWNERS_MAX);
const PAUSE_NS: u128 = core::time::Duration::from_millis(REPLY_STREAM_PAUSE_MS).as_nanos();
const _: () = assert!(PAUSE_NS == 10 * inf_runtime::limits::PARK_CEILING_MAX.as_nanos());
// A Keep's period and a pause at each of its four steps (due, staged, read,
// answered) are under the threshold, so a pause loses no stream (ADR-0249 D9).
const _: () = assert!(
    REPLY_STREAM_KEEP_MS + 4 * REPLY_STREAM_PAUSE_MS < REPLY_STREAM_STALLED_MS,
    "a pause at each step of a Keep loses no stream"
);

/// Edits a root frame of more than one batch holds (ADR-0220 D9's 64, read as nothing sent
/// ahead of a barrier). A batch above it is a frame alone. Unit: edits in a frame. Owner: the
/// root lane's content rule, a cell. Crossing: pacing, the next batch waits for the next frame.
pub const ROOT_EDITS_IN_FLIGHT: u32 = 64;

/// Batches a cell's fix keeps as it stated them, from a frame's fix to each one's last slice: a
/// frame of several batches holds at most `ROOT_EDITS_IN_FLIGHT` edits, so as many batches, and
/// the fix states one more, the batch that did not join. Each is inside the codec's rows, so the
/// bytes kept are a frame's content and one batch more. Unit: batches. Owner: the cell's fix.
/// Crossing: none, the lane's content rule ends a fix at the batch that does not join.
pub const ROOT_FIX_KEPT_MAX: usize = ROOT_EDITS_IN_FLIGHT as usize + 1;

/// Bytes of a root frame's edits encoded and summed in one MAINTAIN slice: a build is bounded
/// work a slice, 30 to 60 µs at 1 to 2 GB/s. No slice passes it: a batch is cut at a cursor,
/// between two edits or between two items of a list, and the frame's header is apart. Unit:
/// bytes a slice. Owner: the root lane, a cell. Crossing: a continuation, the build goes on in
/// the next slice with no park between two.
pub const ROOT_BUILD_BYTES_SLICE: u32 = 64 * 1024;

/// MAINTAIN slices a failed root chain waits before its frame is pushed again: the swap's
/// back-off, one const for both. Unit: slices. Owner: the root lane, a cell. Crossing: the
/// lane is held, and its resend waits the hold's pace besides (`ROOT_HOLD_PROBE_MS`).
pub const ROOT_BACKOFF_SLICES: u32 = crate::ckpt::RETRY_BACKOFF_SLICES;

/// The least time between two pushes of a held root frame. The pace is the greater of this
/// and twice the probe's charge at `Checkpoint`'s rate on each budgeted axis, so a held lane
/// takes at most half the class's rate. Unit: milliseconds by the loop clock. Owner: the root
/// lane, a cell. Crossing: pacing, the probe waits for the first slice past it; a hold
/// outlasts the return of space by one pace and one park at most.
pub const ROOT_HOLD_PROBE_MS: u64 = 1_000;

/// Driver ops one root lane issues in a life: its token sequence, 56 bits of a completion
/// token. Unit: ops a life of a cell. Owner: the root lane. Crossing: a fail-stop at the last
/// value, never a reused token; 10⁵ years away at 3,300 ops a second.
pub const ROOT_LANE_OPS_MAX: u64 = (1 << 56) - 1;

/// The ring's shares, each bound its commander's own: the checkpoint's commit; the rotor's
/// `segment`, one prealloc ahead and a rotation that catches it; a DDL's `create` under the
/// node's one ticket; a `drop` for each tombstone this life applied, a boot's being the open's
/// batches; the open's `own` and one batch at a time; a `yield`. The ring holds their sum and
/// reads no commander's name: each share is its commander's to hold.
const ROOT_COMMANDED_SHARES: [usize; 6] = [1, 2, 1, crate::control::DROPPED_NS_MAX, 2, 1];

/// Batches commanded to a cell's root lane and not durable. Under the shares the ring is
/// never full. Unit: batches a cell. Owner: the root lane's ring, built with it. Crossing: a
/// typed refusal, `RootRefused::Full`, to the commander: nothing is queued and no ordinal is
/// spent; `root_commanded_full` counts it.
pub const ROOT_COMMANDED_MAX: u32 = 263;

/// The ring's cap: `ROOT_COMMANDED_MAX` entries under the census name `root-commanded`,
/// filled while the cell serves.
pub const ROOT_COMMANDED: Cap =
    Cap::entries::<ROOT_COMMANDED_MAX>("root-commanded", CapFill::Serving);

const _: () = {
    let mut sum = 0;
    let mut index = 0;
    while index < ROOT_COMMANDED_SHARES.len() {
        sum += ROOT_COMMANDED_SHARES[index];
        index += 1;
    }
    assert!(sum == ROOT_COMMANDED_MAX as usize, "the ring holds every commander's share");
};
// A frame of more than one batch is inside the edits' row, and a build slice inside a frame.
const _: () = assert!(
    ROOT_EDITS_IN_FLIGHT <= inf_log::limits::ROOT_FRAME_EDITS_MAX,
    "a frame of several batches is inside the edits' row"
);
const _: () = assert!(
    ROOT_BUILD_BYTES_SLICE <= inf_log::limits::ROOT_FRAME_BYTES_MAX,
    "a build slice is inside a frame"
);
const _: () = assert!(
    ROOT_BUILD_BYTES_SLICE >= inf_log::limits::ROOT_BUILD_UNIT_BYTES_MAX,
    "a build slice holds the largest unit, so every slice moves its build"
);

#[cfg(test)]
mod tests {
    use super::ACK_WAKES_PER_TURN;

    /// The two figures of the shipped mesh that the limits' docs reason from (ADR-0255 D3).
    #[test]
    fn a_pair_keeps_a_quarter_of_its_credits_from_what_may_wait_for_the_device() {
        assert_eq!(super::PIPELINE_CREDITS_FREE_MIN, 512);
        assert_eq!(super::CREDITS_THAT_WAIT_MAX, 768);
    }

    /// The wake budget's two bounds (ADR-0177 A2.1): at most the loop's default EXECUTE budget,
    /// which polls that many tasks a pass, so at one pass a turn waking more runs nothing sooner;
    /// and the value the limit's doc reasons from.
    #[test]
    fn the_wake_budget_is_at_most_one_execute_pass() {
        let exec_budget = inf_runtime::LoopConfig::default().exec_budget;
        let budget = usize::try_from(ACK_WAKES_PER_TURN.get()).expect("a u32 fits a usize here");
        assert!(
            budget <= exec_budget,
            "{budget} wakes a turn past an EXECUTE pass's {exec_budget}"
        );
        assert_eq!(budget, 1_024, "the budget the limit's doc reads its batch time at");
    }

    /// Every copy of the wake budget in the workspace: the crates below this one cannot reach
    /// the limit, so a source of theirs keeps its own `WAKE_BUDGET`. Every `.rs` file of each
    /// workspace member's tree, as the root manifest's `members` name them, is read (a build's
    /// output, by Cargo's `CACHEDIR.TAG`, and this file, whose planted strings name it, aside),
    /// and one that names `WAKE_BUDGET` declares it once, as a literal equal to the limit: a
    /// copy joins the tie by its name wherever it sits, a test module under `src/` among them,
    /// with no list of files to extend. A copy that drifts, is declared twice, `pub`, commented
    /// out or not a literal is red here, and so is a walk that finds no copy.
    #[test]
    #[allow(clippy::disallowed_methods, reason = "test-only: reads the workspace members' sources")]
    fn every_copy_of_the_wake_budget_in_the_workspace_is_the_limit() {
        let limit = u64::from(ACK_WAKES_PER_TURN.get());
        let sources = member_sources();
        let mut copies = 0_usize;
        for path in &sources {
            let source = std::fs::read_to_string(path)
                .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
            if let Some(copy) = wake_budget_copy(&source) {
                let file = path.display();
                assert_eq!(copy, Ok(limit), "{file}'s wake budget is not ACK_WAKES_PER_TURN");
                copies += 1;
            }
        }
        let scanned = sources.len();
        assert!(copies > 0, "VACUOUS no-copy: {scanned} sources name no WAKE_BUDGET");
    }

    /// The tie's planted reds: a copy one past the limit, a copy declared twice, a source with
    /// no copy, a copy not a literal, and a source that names `WAKE_BUDGET` with its one
    /// declaration `pub` or commented out are each refused, so the tie above can go red; a
    /// source that never names it is no copy.
    #[test]
    fn the_wake_budget_tie_refuses_a_drifted_doubled_hidden_or_missing_copy() {
        let limit = u64::from(ACK_WAKES_PER_TURN.get());
        let drifted = format!("const WAKE_BUDGET: usize = {};\n", limit + 1);
        assert_eq!(declared_wake_budget(&drifted), Ok(limit + 1), "the drifted value is read");
        assert_ne!(declared_wake_budget(&drifted), Ok(limit), "a drifted copy is refused");
        let doubled = "const WAKE_BUDGET: u64 = 1_024;\nconst WAKE_BUDGET: u64 = 1_024;\n";
        assert_eq!(declared_wake_budget(doubled), Err("declared twice"));
        assert_eq!(declared_wake_budget("const OTHER: u64 = 1;\n"), Err("not declared"));
        assert_eq!(declared_wake_budget("const WAKE_BUDGET: u64 = x;\n"), Err("not a number"));
        let public = "pub const WAKE_BUDGET: u64 = 1_024;\n";
        assert_eq!(wake_budget_copy(public), Some(Err("not declared")), "a pub copy is refused");
        let hidden = "// const WAKE_BUDGET: u64 = 1_024;\nfn f() { g(WAKE_BUDGET) }\n";
        assert_eq!(wake_budget_copy(hidden), Some(Err("not declared")), "a hidden copy");
        assert_eq!(wake_budget_copy("const BUDGET: u64 = 1_024;\n"), None, "no name, no copy");
    }

    /// A source's copy of the wake budget: none when it never names `WAKE_BUDGET`, else its
    /// one declaration's value, or why it has none.
    fn wake_budget_copy(source: &str) -> Option<Result<u64, &'static str>> {
        source.contains("WAKE_BUDGET").then(|| declared_wake_budget(source))
    }

    /// The workspace members the root manifest's one `members = [...]` line names: a literal
    /// path, or a `dir/*` glob for each directory under `dir` that holds a `Cargo.toml`. Any
    /// other glob, or no such line, fails the test, so the walk never reads less than the
    /// workspace without saying so.
    #[allow(
        clippy::disallowed_methods,
        reason = "test-only: reads the workspace's root manifest and lists its member globs"
    )]
    fn workspace_members(root: &std::path::Path) -> Vec<std::path::PathBuf> {
        let manifest = std::fs::read_to_string(root.join("Cargo.toml"))
            .unwrap_or_else(|error| panic!("the root manifest: {error}"));
        let line = manifest
            .lines()
            .find_map(|line| line.trim().strip_prefix("members = ["))
            .expect("the root manifest's one-line `members = [...]`");
        let globs = line.strip_suffix(']').expect("the members on one line");
        let mut members = Vec::new();
        for glob in globs.split(',').map(str::trim).filter(|glob| !glob.is_empty()) {
            let glob = glob.trim_matches('"');
            let Some(parent) = glob.strip_suffix("/*") else {
                assert!(!glob.contains('*'), "a members glob the walk does not read: {glob}");
                members.push(root.join(glob));
                continue;
            };
            for (path, is_dir) in listed(&root.join(parent)) {
                if is_dir && path.join("Cargo.toml").is_file() {
                    members.push(path);
                }
            }
        }
        assert!(!members.is_empty(), "the root manifest names no member");
        members
    }

    /// Each entry of `dir` and whether it is a directory; a directory that cannot be listed
    /// fails the test.
    #[allow(
        clippy::disallowed_methods,
        clippy::disallowed_types,
        reason = "test-only: lists the workspace members' directories"
    )]
    fn listed(dir: &std::path::Path) -> Vec<(std::path::PathBuf, bool)> {
        let entries =
            std::fs::read_dir(dir).unwrap_or_else(|error| panic!("{}: {error}", dir.display()));
        entries
            .map(|entry| {
                let entry = entry.unwrap_or_else(|error| panic!("{}: {error}", dir.display()));
                let kind = entry.file_type().unwrap_or_else(|error| panic!("{error}"));
                (entry.path(), kind.is_dir())
            })
            .collect()
    }

    /// Every `.rs` file of each workspace member's whole tree but this file, whose planted
    /// strings name the budget, and which the walk must meet exactly once.
    fn member_sources() -> Vec<std::path::PathBuf> {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let this_file = root.join(file!());
        let (files, met) = rust_sources(workspace_members(&root), &this_file);
        assert_eq!(met, 1, "the walk met {} {met} times, where once", this_file.display());
        files
    }

    /// The `.rs` files under `trees` but `aside`, sorted, walked with a stack of directories,
    /// and how many times the walk met `aside`. A directory is a build's output, and skipped,
    /// only when it holds `CACHEDIR.TAG`, the cache-directory tag Cargo writes at the root of
    /// each target directory it makes, as a regular file: a link of that name tags nothing, as
    /// `find -type f` reads it in `scripts/source-files.sh`, whose rule this walk keeps itself
    /// because the test has no shell in its path. A name never skips a directory, so a source
    /// directory named `target` at any depth is read.
    #[allow(clippy::disallowed_methods, reason = "test-only: reads each directory's cache tag")]
    fn rust_sources(
        mut trees: Vec<std::path::PathBuf>,
        aside: &std::path::Path,
    ) -> (Vec<std::path::PathBuf>, usize) {
        let (mut files, mut met) = (Vec::new(), 0);
        while let Some(dir) = trees.pop() {
            for (path, is_dir) in listed(&dir) {
                if is_dir {
                    let tag = std::fs::symlink_metadata(path.join("CACHEDIR.TAG"));
                    if !tag.is_ok_and(|tag| tag.file_type().is_file()) {
                        trees.push(path);
                    }
                } else if path == aside {
                    met += 1;
                } else if path.extension().is_some_and(|extension| extension == "rs") {
                    files.push(path);
                }
            }
        }
        files.sort();
        (files, met)
    }

    /// The walk's build-output rule, on a scratch tree: a directory named `target` that holds
    /// no `CACHEDIR.TAG` is read, so its source is met; one named `target` that holds the tag,
    /// and one under another name that holds it, are skipped, so neither's source is; one whose
    /// `CACHEDIR.TAG` is a link to a tag is read, since a link tags nothing; the `aside` file is
    /// met once and left out. A rule that skips by the name `target` leaves the untagged
    /// directory's source unread, and one that follows the link leaves the linked one's.
    #[test]
    #[allow(clippy::disallowed_methods, reason = "test-only: builds the walk's scratch tree")]
    fn the_tie_walk_skips_a_tagged_directory_and_reads_an_untagged_target() {
        let root = std::env::temp_dir().join(format!("inf-limits-tie-walk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let member = root.join("member");
        let untagged = member.join("target");
        let (tagged, tagged_other) = (member.join("nested/target"), member.join("out"));
        let linked = member.join("linked");
        for dir in [&untagged, &tagged, &tagged_other, &linked] {
            std::fs::create_dir_all(dir)
                .unwrap_or_else(|error| panic!("{}: {error}", dir.display()));
        }
        let tag = "Signature: 8a477f597d28d172789f06886806bc55\n";
        let (read, read_linked) = (untagged.join("read.rs"), linked.join("read.rs"));
        let aside = member.join("aside.rs");
        let files = [
            (tagged.join("CACHEDIR.TAG"), tag),
            (tagged_other.join("CACHEDIR.TAG"), tag),
            (read.clone(), ""),
            (read_linked.clone(), ""),
            (tagged.join("skipped.rs"), ""),
            (tagged_other.join("skipped.rs"), ""),
            (aside.clone(), ""),
        ];
        for (file, contents) in &files {
            std::fs::write(file, contents)
                .unwrap_or_else(|error| panic!("{}: {error}", file.display()));
        }
        std::os::unix::fs::symlink(tagged.join("CACHEDIR.TAG"), linked.join("CACHEDIR.TAG"))
            .unwrap_or_else(|error| panic!("the linked tag: {error}"));
        let (sources, met) = rust_sources(vec![member], &aside);
        let _ = std::fs::remove_dir_all(&root);
        let want = [read_linked, read];
        assert_eq!(sources, want, "the walk's sources, where the untagged and the linked ones");
        assert_eq!(met, 1, "the walk met the aside file {met} times, where once");
    }

    /// The value of the one `const WAKE_BUDGET: <type> = <digits>;` line of `source`.
    fn declared_wake_budget(source: &str) -> Result<u64, &'static str> {
        let mut lines = source.lines().filter_map(|line| {
            let rest = line.trim_start().strip_prefix("const WAKE_BUDGET:")?;
            let (_, value) = rest.split_once('=')?;
            Some(value.trim().trim_end_matches(';').replace('_', ""))
        });
        let value = lines.next().ok_or("not declared")?;
        if lines.next().is_some() {
            return Err("declared twice");
        }
        value.parse().map_err(|_| "not a number")
    }

    /// A connection's receivers follow its node's cells (ADR-0249 D8): one a gate unit of its task,
    /// and one for every cell past those, so the widest gather, a leg at every cell, fits an empty
    /// account at any cell count.
    #[test]
    fn a_connections_receivers_follow_the_cell_count() {
        for (cells, receivers) in
            [(1, 32), (4, 32), (32, 32), (33, 33), (64, 64), (1_024, 1_024), (u16::MAX, 65_535)]
        {
            assert_eq!(super::conn_reply_receivers(cells), receivers, "receivers at {cells} cells");
        }
    }

    /// Every command's receivers fit an empty account at every cell count a node is built with
    /// (ADR-0249 D8), so none is held for room no read makes: the widest gather, and the widest
    /// page of an index, whose want is the account's whole bound from 30 cells.
    #[test]
    fn the_widest_command_fits_an_empty_account_at_every_cell_count() {
        for cells in 1..=1_024 {
            let checked = super::reply_receivers(cells);
            assert!(checked.is_ok(), "account-short: {cells} cells are refused, {checked:?}");
            assert!(super::widest_wants(cells) >= u32::from(cells), "a gather at {cells} cells");
        }
        #[cfg(feature = "query")]
        for cells in 30..=1_024 {
            let (widest, bound) = (super::widest_wants(cells), super::conn_reply_receivers(cells));
            assert_eq!(widest, bound, "the bound's equality at {cells} cells");
        }
    }

    /// A page's receivers (ADR-0241 D2.3), read from the one count the
    /// gather and the merge read, against the decision's own table: a leg a
    /// cell and min(2, 32 − cells) rounds, never past max(32, cells). The
    /// plant `inf_canary_ql_rounds_reserve_fetch` keeps a receiver for a
    /// fetched stub: four at one cell, the first row.
    #[cfg(feature = "query")]
    #[test]
    fn a_pages_receivers_are_a_leg_a_cell_and_its_rounds() {
        // (cells, rounds, receivers), ADR-0241 D2.3's table and its edges.
        let table: [(u16, u32, u32); 8] = [
            (1, 2, 3),
            (8, 2, 10),
            (29, 2, 31),
            (30, 2, 32),
            (31, 1, 32),
            (32, 0, 32),
            (33, 0, 33),
            (64, 0, 64),
        ];
        for (cells, rounds, receivers) in table {
            let at = super::ql_page_receivers(cells);
            let read = (at.rounds(), at.receivers());
            assert_eq!(read, (rounds, receivers), "cells {cells}: D2.3's rounds and receivers");
            let most = 32.max(u32::from(cells));
            assert!(at.receivers() <= most, "cells {cells}: past max(32, cells)");
        }
    }

    /// The plane takes the server's stream limits through one helper, which
    /// refuses a node of more cells than S: one connection's stream budget
    /// at one cell must fit an empty table.
    #[test]
    fn a_node_of_more_cells_than_stream_slots_takes_no_stream_limits() {
        let cells = u16::try_from(super::REPLY_STREAMS_PER_CELL_MAX).expect("S fits a cell count");
        let at = super::reply_stream_limits(cells).expect("S cells assemble");
        assert_eq!(at.streams_max, super::REPLY_STREAMS_PER_CELL_MAX);
        assert_eq!(at.stalled_ms, super::REPLY_STREAM_STALLED_MS);
        assert_eq!(at.pause_ms, super::REPLY_STREAM_PAUSE_MS);
        let past = super::reply_stream_limits(cells + 1);
        assert_eq!(past, Err(inf_foundation::bounded::CapError::Layout), "S + 1 cells");
    }
}
