//! `inf-store` limits: one `const` per bound, with its unit, its owner
//! and what a client observes when it is crossed (INFINITY_STYLE "Put a
//! limit on everything"). Bounds older than this module still live
//! beside their code; a new one lands here.

use core::num::NonZeroU32;

use inf_foundation::bounded::{Cap, CapError, CapFill};

/// The document entries one `JSON.*` command, or one `INF.QL` leg, may pass
/// on one cell, at most (ADR-0244 D1): the ceiling a namespace's
/// `PATH-ENTRIES-MAX` lowers and never raises, and the range its parse, the
/// `CREATE` leg and the catalog decode hold it to through
/// [`PathEntriesMax::new`]. Owner: this module; the document engine's meter
/// refuses. Crossing: at set, `ERR invalid PATH-ENTRIES-MAX value (1 to
/// 4194304)` and nothing changed, or a boot's typed fail-stop; at use, the
/// command's `ERR path examined too many entries`. Mirrored here because a
/// slim build names no document engine and still decodes the catalog.
pub const NS_PATH_ENTRIES_MAX: u32 = 1 << 22;

#[cfg(feature = "doc")]
const _: () = assert!(NS_PATH_ENTRIES_MAX as u64 == inf_doc::limits::PATH_WALK_ENTRIES_MAX);

/// A namespace's path entry limit, 1 to [`NS_PATH_ENTRIES_MAX`] (ADR-0244
/// D1): wherever it is held (a draft, a spec, a leg, the catalog, a store)
/// it is in range, since [`PathEntriesMax::new`] is its one constructor.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct PathEntriesMax(NonZeroU32);

impl PathEntriesMax {
    /// The ceiling: what a namespace that sets no limit, and every numbered
    /// database, meters under.
    pub const CEILING: PathEntriesMax = match PathEntriesMax::new(NS_PATH_ENTRIES_MAX as u64) {
        Some(ceiling) => ceiling,
        None => panic!("the ceiling is in its own range"),
    };

    /// `Some` iff `1 <= value <= NS_PATH_ENTRIES_MAX`: the one range check
    /// of the operator's text, the `CREATE` leg's and the catalog's bytes.
    #[must_use]
    pub const fn new(value: u64) -> Option<PathEntriesMax> {
        // The planted canary passes any non-zero `u32`, so a limit above
        // the ceiling is held wherever it is set.
        let ceiling = if cfg!(inf_canary_ns_limit_above_b) {
            u32::MAX as u64
        } else {
            NS_PATH_ENTRIES_MAX as u64
        };
        if value > ceiling {
            return None;
        }
        // In range, so it fits a `u32`.
        match NonZeroU32::new(value as u32) {
            Some(entries) => Some(PathEntriesMax(entries)),
            None => None,
        }
    }

    /// The limit's entries.
    #[must_use]
    pub const fn get(self) -> u32 {
        self.0.get()
    }
}

/// The index-id counter's value once the last id, `u32::MAX - 1`, is
/// declared (ADR-0216 D4): no id follows it for the data directory's life.
/// Owner: the catalog writer's index book. Crossing: a reservation answers
/// `IdentityExhausted(Index)`, and a delta that names an id is `NotNext`.
pub const INDEX_IDS_EXHAUSTED: u32 = u32::MAX;

/// The index-generation counter's value once the last generation,
/// `u64::MAX - 1`, is declared (ADR-0216 D4). Owner and crossing as
/// [`INDEX_IDS_EXHAUSTED`]'s.
pub const INDEX_GENERATIONS_EXHAUSTED: u64 = u64::MAX;

/// Control groups (16 slots each) one alias enumeration may **load**
/// (ADR-0227 D9). Charged by the traversal when it reads a group's
/// control bytes, fragment match or not: a chain that ends in its 32nd
/// group is complete, one that needs a 33rd is over. Crossing ⇒
/// `AliasWalk::Over`: the question is unanswered, the indexes it touches
/// degrade on the cell (`idx_alias_walk_over`), and a client sees the
/// typed degraded veto on statements — never a refused write.
pub const IDX_ALIAS_WALK_GROUPS_MAX: usize = 32;

/// Fragment matches one alias enumeration may **fetch** — one record
/// read and at most one keyed hash of ≤ 255 B each (ADR-0227 D9). Every
/// record the walk reads is charged before it is read, a write-set key
/// the bracket excludes by full key included; the walk stops **before**
/// the 17th. Crossing ⇒ `AliasWalk::Over`.
pub const IDX_ALIAS_REHASH_MAX: usize = 16;

/// Confirmed members of one alias group `G(h)` a **view** may hold —
/// the group minus whoever the caller excluded (ADR-0227 D9); the view
/// is a fixed array of this many addresses, so the common `|G| = 1` path
/// allocates nothing. Crossing (a 9th view member) ⇒ `AliasWalk::Over`.
pub const IDX_ALIAS_GROUP_MAX: usize = 8;

/// Expired records one read lists to reap after its call, an index read's
/// ([`Keyspace::with_index`](crate::Keyspace::with_index)) or a `.SCAN`
/// leg's ([`Keyspace::with_scan`](crate::Keyspace::with_scan)): a read
/// passes a record whose deadline passed as absent, and the first this many
/// it meets are reaped by the store's expiry path once the read returns, so
/// one step's reap stays an eighth of the walk it follows (ADR-0241 D7).
/// Crossing: the record is not listed, and the expiry wheel or a later read
/// reaps it; no reply moves.
pub const IDX_READ_REAPS_MAX: usize = 256;

/// Slots in one control group of the record table: the unit a probe loads
/// and a `.SCAN` position's `slot` indexes (ADR-0241 D4.1). Owner: the
/// record table. Crossing: a cursor whose `slot` is at or past it is
/// refused by its decoder; a scan leg's least work is one group's load and
/// its slots.
pub const INDEX_GROUP_SLOTS: usize = 16;

/// The least time between two log lines for one (index, limit) on a cell
/// when a read's alias walk passes that limit (ADR-0215 D5): a read inside
/// the interval writes no line, and its counters still move. Owner: the
/// index's attach entry's stamp, by the caller's injected clock.
pub const QL_ALIAS_LOG_INTERVAL_MS: u64 = 60_000;

/// Entries one bracket phase may hold, the holders', the kept and the
/// building index's summed (ADR-0227 D5, D15). Owner: the bracket's sums.
/// Crossing: step 4 refuses the write typed, `ERR index limit reached`,
/// before anything changes; a building index that is not kept stops alone
/// and the write succeeds; a walk parks its index.
pub const BRACKET_ENTRY_CAP: usize = 65_536;

/// Keys one bracket's write set may hold (ADR-0227 D10). Owner: the bracket's
/// begin, which notes each key. Crossing: the begin refuses the write typed,
/// `WriteSetKeys` (`ERR index limit reached`), before anything changes. No
/// client reaches it: a request carries at most 1024 argv entries, its
/// command's name one of them, and the server asserts its parser's and its
/// fabric's argv caps within this one. It keeps every write-set slot below an
/// admit's `u32` sentinel and every noted key's byte offset within a `u32`.
pub const WRITE_SET_KEYS_MAX: usize = 1024;

/// Documents one MAINTAIN tick of the index walk measures, at most
/// (ADR-0216 D16): the plane scales a tick's dial by its deficit up to this.
/// Owner: the plane's backfill slice. Crossing: the tick ends; a client
/// observes pacing.
pub const BACKFILL_TICK_DOCS_MAX: u32 = 1024;

/// Home groups one MAINTAIN tick of the index walk visits, at most
/// (ADR-0216 D16), so a large sparse table is walked in bounded slices.
/// Owner and crossing as [`BACKFILL_TICK_DOCS_MAX`]'s.
pub const BACKFILL_TICK_STEPS_MAX: u32 = 8192;

/// Encoded index-key bytes one bracket phase may hold (ADR-0227 D10;
/// **Proposed** value). Without it a ≈ 1 MiB document under 64 indexes
/// reaches 65,536 × 1,024 B = 64 MiB per phase. Crossing: a pre-image ⇒
/// the typed `EntryFlood` refusal, nothing changed; a post-image ⇒ the
/// participating indexes degrade (until the pre-apply admit refuses
/// it); a death hook ⇒ the index degrades (a death cannot refuse).
pub const BRACKET_KEY_BYTES_MAX: usize = 32 << 20;

/// T at the shipped limits (ADR-0227 D15): tape bytes × indexes an insert
/// half may measure before it owes a count of its pruned indexes. An
/// evaluation of b bytes charges ≤ 2b, yields ≤ b entries and ≤ 8b key
/// bytes, so under this product no total can pass the meter or a cap.
/// Crossing: the state is walked under every pruned index for its count;
/// a client observes nothing.
pub const PRUNE_COUNT_BYTES_MAX: u64 = 65_536;

/// Walk units one MAINTAIN tick of the index walk spends (ADR-0227 D20 rule
/// 1): a charge of a document its walk measures, an entry offered to a tree
/// and a record reaped. Read after each unit the walk passes and before the
/// tick picks another job: crossing it ends the tick, so a tick is under
/// this and one unit's (`idx_walk_ticks_cut`); a client observes pacing.
pub const WALK_TICK_CHARGES_MAX: u64 = 1 << 22;

/// The bits of a boot's filter of dead refs, 8 MiB a cell (ADR-0250 D9),
/// taken at the first document that dies in a boot and dropped at the commit
/// of its trees. No crossing: noting twice is noting once.
pub const IDX_RECONCILE_FILTER_BITS: u32 = 26;

/// The refs a store's walk takes before it serves (ADR-0250 D9; INF): twice
/// as many 8-byte slots, 16 MiB. Crossing: that store's loaded trees are
/// rebuilt after the cell serves, their statements refused meanwhile.
pub const IDX_RECONCILE_REFS_MAX: u64 = 1 << 20;

/// The charges a cell's walk spends before it serves, evaluations, refs asked
/// and rows moved (ADR-0250 D9; INF 0.4 to 0.9 s). Crossing: the same, for
/// the store under the walk and each later one that takes a row.
pub const IDX_RECONCILE_CHARGES_MAX: u64 = 1 << 25;

/// The rows one unit of that walk reads.
pub const IDX_RECONCILE_RUN_ROWS: u32 = 256;

/// The units an entry offered to a tree weighs, and a record reaped
/// (ADR-0227 D20 rule 1; INF: S05's walked document, 578 ns, over a charge's
/// 29 ns).
pub const WALK_ENTRY_CHARGES: u64 = 20;

/// The key bytes each further unit of an offered entry covers (ADR-0227 D20
/// rule 1; INF, rejected by the utf8 walk row past 31 ns a unit).
pub const WALK_KEY_BYTES_PER_CHARGE: u64 = 16;

/// Charges of death hooks one run of deaths spends (ADR-0227 D15): one run a
/// command's OOM gate, one a MAINTAIN tick, whose wheel fires, expiry sweep and
/// eviction passes share it. Read after each death, so a run spends under
/// twice this, an alias group's members apart. Crossing: the gate stops and
/// answers `-OOM` where the limit it frees for is still passed, the dead gone
/// and nothing else changed; a tick's expiry and eviction stop, and the next
/// tick goes on (`idx_death_runs_cut`).
pub const DEATH_RUN_CHARGES_MAX: u64 = 1 << 22;

/// Asks of `AddressSpace::room` one replayed record may make (ADR-0174 D2
/// rule 1: `Demote`, `Pad`, `Demote`, `Fits`). Owner: boot replay's room
/// loop. Crossing: a fifth ask is the typed boot refusal `RoomAsks`,
/// naming the length — by the room arithmetic's proof a defect, never
/// input.
pub const REPLAY_ROOM_ASKS_MAX: u32 = 4;

/// The recovery step budget's price (ADR-0174 R10) of one boot settle
/// read (a cold record's key window, D3): 128 KiB, about 100 µs of a device
/// that moves 1 GiB/s, so a read is charged as the bytes the step could
/// have moved meanwhile. Owner: the end-of-replay settle walk, which adds
/// it per read to the bytes it walked (`ReplayWork::settle_charge_bytes`,
/// the one function the walk's yield and the recovery driver's charge
/// both price by). Crossing: the walk yields after the record whose
/// combined charge reaches the step's budget, and the next step resumes
/// at its cursor.
pub const SETTLE_READ_CHARGE_BYTES: u64 = 128 << 10;

/// The recovery step budget's price of one byte the end-of-replay settle
/// walks (ADR-0174 R10): one budget byte, a byte of the RAM window
/// the walk passes. Owner and crossing: as [`SETTLE_READ_CHARGE_BYTES`].
pub const SETTLE_WALK_BYTE_CHARGE: u64 = 1;

/// The recovery step budget's price (ADR-0174 A1) of one RAM unit of boot
/// work outside the record walk: one checkpoint entry's apply beside its
/// bytes (a ref's pair probe, insert and live-set probe), one listed
/// address the end of the checkpoint releases (a probe and a death), one
/// parked death the hand-over stamps or extent id it seeds, one listed name
/// the start step's tier map handles (its manifest search, an append), or
/// one catalog file its build adds to the table and the pipeline — at
/// most five ordered-map or index operations and no scan. 64 budget bytes,
/// a few cache misses' worth beside the byte prices: an estimate the
/// reference-box run calibrates, never a measurement. Owner: the recovery
/// driver, which charges it per unit and hands a unit's handler the number
/// its budget left buys, at least one. Crossing: the step yields once its
/// charge reaches the budget, at the next unit, and the next step resumes
/// at its cursor.
pub const RECOVER_PROBE_CHARGE_BYTES: u64 = 64;

/// The recovery step budget's price (ADR-0174 A1) of one probe group the
/// boot's ticket rebuild scans (ADR-0093 A4′): the group's bytes — sixteen
/// control bytes, sixteen 8-byte slots and their 8-byte hashes, 272 — at the
/// walked-byte price, beside the classification of its cold slots, a probe
/// chain each and no scan. Owner: the recovery driver, which charges it per
/// group and hands the rebuild the number its budget left buys, at least
/// one. Crossing: the step yields once its charge reaches the budget, at the
/// next group or returned slot, and the next step resumes at the rebuild's
/// own cursor.
pub const REBUILD_GROUP_CHARGE_BYTES: u64 =
    crate::index::Index::<crate::index::TieredMode>::GROUP_BYTES as u64 * SETTLE_WALK_BYTE_CHARGE;

const _: () = assert!(REBUILD_GROUP_CHARGE_BYTES == 272, "a tiered probe group is 272 bytes");

/// Wheel nodes one store may hold (ADR-0008 A1 rule 7): the node's
/// `next` link is 24 bits and `NIL` (2²⁴ − 1) is reserved, so node indices
/// are `0..NIL` — a count of 2²⁴ − 1. This is the width bound, not a byte
/// budget: each node's 16 B is charged with its record to the namespace
/// budget that admitted the record. Crossing ⇒ the placement is
/// `Refused`: the record is swept instead of scheduled (`wheel_fallback`
/// + 1), never left to lazy expiry alone and never a client error.
pub const WHEEL_NODES_MAX: usize = (1 << 24) - 1;

/// Shards of the wheel's membership table (key hash → node), selected
/// by the hash's top byte (ADR-0008 A1 rule 7). Each shard doubles at
/// 7/8 load, so one growth rehashes at most ⌈`WHEEL_NODES_MAX` / 256⌉ ×
/// 8/7 ≈ 75 k entries. Crossing: none — the count is structural.
pub const WHEEL_MEMBER_SHARDS: usize = 256;

/// Index slots one keyspace expiry slice may sweep, shared by every store
/// the slice serves (ADR-0008 A1 rule 6) — the default of
/// `ExpiryBudget::max_sweep_slots`. Crossing ⇒ continuation: the pass
/// resumes at its next slot on a later slice, a spent budget withholds
/// the sweep from the stores after it (their wheels still tick), and the
/// rotation's hand parks at the first store left unserved.
pub const EXPIRY_SWEEP_SLOTS_PER_SLICE: u32 = 256;

/// Unbounded expiry slices one frozen-time drain may take (ADR-0008 A1
/// O3; the accounting oracles' drain, never a serving path). Owner: the
/// callers of `expiry_settled` — the plane's `drain_expiry`, the
/// simulator's model drain and the store tests. An unbounded slice catches
/// every wheel up and ends at most one sweep pass per store; settling
/// takes the pass under way and one begun at the frozen instant, plus one
/// more for each `Over` that owes the sweep meanwhile. Crossing: the drain
/// returns unsettled and the oracle reading the records reports what it
/// retained.
pub const EXPIRY_DRAIN_SLICES_MAX: usize = 64;

/// Index slots one sweep chunk walks before the slice's fire budget is
/// checked again (ADR-0008 A1 rule 6). Crossing ⇒ a slice overshoots its
/// fire budget by at most this many reaps.
pub const EXPIRY_SWEEP_CHUNK_SLOTS: usize = 16;

/// Tombstone nodes one store's wheel may hold (ADR-0008 A1 rule 4),
/// derived: a removal with no successor leaves one tombstone at its
/// list's tail, at most one per slot list per list epoch — 4 tiers × 2 ×
/// 512 slots, plus one per overflow horizon walk over the u40 deadline
/// range (2⁴⁰ / 2²⁷). ≤ 197 KiB of nodes. Crossing: unreachable — a debug
/// assertion at creation and the `wheel_tombstones` gauge.
pub const WHEEL_TOMBSTONES_MAX: u64 = 4 * 2 * 512 + (1 << 40) / (1 << 27);

/// Idoc bytes, header and body, one stored document may hold (ADR-0169
/// D2): the record value cap less the document value prefix, so every
/// document a sink writes fits one `DocFull` and one inline record. Owner:
/// inf-store, which alone knows the record layout. Crossing: a live
/// mutation refuses in the parser or at the head of the apply plan, both
/// clamped through `record_doc_limits` (`ERR document too large`); at the
/// sink (COPY, a replayed `DocFull`) it is `OpError::TooLarge`. Nothing
/// changes.
#[cfg(feature = "doc")]
pub const DOC_IDOC_BYTES_MAX: usize = crate::record::MAX_VAL_LEN - crate::doc::VALUE_PREFIX_LEN;

/// Body bytes one stored document may hold: [`DOC_IDOC_BYTES_MAX`] less
/// the idoc header, named by the crate that owns it (ADR-0169 D2). The
/// body axis `DocLimits` carries; same owner and crossing.
#[cfg(feature = "doc")]
pub const DOC_BODY_BYTES_MAX: usize = DOC_IDOC_BYTES_MAX - inf_doc::HEADER_LEN;

// A `DocDelta` carries the stored idoc length in its 3-byte `post_len`
// field. That field has no owner const of its own: the encoder's width
// check reuses the version mask, so the relation rides it (ADR-0169 I4).
#[cfg(feature = "doc")]
const _: () = assert!(DOC_IDOC_BYTES_MAX <= inf_log::DOC_VERSION_MASK as usize);
// The record clamp only ever lowers the format ceiling.
#[cfg(feature = "doc")]
const _: () = assert!(DOC_BODY_BYTES_MAX <= inf_doc::limits::DOC_BYTES_MAX);

/// Ids one chunk of a boot id list holds (ADR-0174 A1): the tier map's two
/// extent-id lists, the hand-over's revive list and the end of the
/// checkpoint's release list, 32 KiB a chunk. Owner: `IdChunks`, whose
/// chunk table grows by doubling at 24 B a chunk. Crossing: a full chunk
/// ends and the next push starts a new one, so no push copies the ids
/// already listed (INF: the table is 59 KiB at 10⁷ ids).
pub const ID_CHUNK_IDS: usize = 4096;

/// Seal marks one tiered table holds: the record starts its ro-boundary may
/// seal to (ADR-0053 D2), the first record placed in each stride bucket of
/// commit pages between the boundary and the tail. The stride is fixed at the
/// table's construction so that the ring's buckets are at most half this cap
/// (a ring past 4,096 pages strides by pages), so the window holds at most
/// half the cap and one more. Owner: the table's seal marks, one deque per
/// tiered table per cell, built with the table. Crossing: coalesce — at the
/// cap the back mark takes the new start, so a seal step's landing points
/// coarsen; each such merge counts as the row's crossing in `INFO caps`, and
/// none occurs while the stride holds.
pub const SEAL_MARKS_MAX: u32 = 8192;

/// The seal marks' cap: `SEAL_MARKS_MAX` record starts under the census name
/// `seal-marks`, filled while the cell serves.
pub const SEAL_MARKS: Cap = Cap::entries::<SEAL_MARKS_MAX>("seal-marks", CapFill::Serving);

/// Sealed-dead intervals one address space holds before `flushed` passes
/// them (ADR-0052 D2, ADR-0174 D2 rule 6): ring-top holes and tail pads. The
/// window crosses at most one interior ring multiple, plus one in transition,
/// plus one page pad, which `flushed` passes before its record applies; two
/// are reached. Owner: the table's address space, one deque built with it.
/// Crossing: pace — a placement that would push a mark while the deque is
/// full is refused before any mutation, and its wait target is the front
/// hole's end, the `flushed` value that pops it: a live writer parks on the
/// tail stall, and boot replay demotes to that address. Each refused ask
/// counts as the row's crossing in `INFO caps`.
pub const HOLE_MARKS_MAX: u32 = 3;

/// The hole marks' cap: `HOLE_MARKS_MAX` intervals under the census name
/// `hole-marks`, filled while the cell serves.
pub const HOLE_MARKS: Cap = Cap::entries::<HOLE_MARKS_MAX>("hole-marks", CapFill::Serving);

/// Nodes in the first chunk of an ordered map's node pool: a small tree
/// holds 16 nodes of a kind, where the next chunk holds 64. Owner: the
/// pool's table. Crossing: none; the 17th node takes the next chunk.
pub const POOL_FIRST_CHUNK_NODES: u32 = 16;

/// Nodes in the second chunk of an ordered map's flat table of chunks, the
/// chunks of a size before it doubles, and the nodes of the largest: 16 in
/// the first chunk, then eight chunks each of 64, 128, 256 and 512, then
/// 1,024 a chunk. The largest is also the slots an id's low bits name.
/// Owner: the table. Crossing: the next chunk, at the next size or at the
/// largest.
pub const POOL_CHUNK_NODES_MIN: u32 = 64;
pub const POOL_CHUNKS_A_SIZE: u32 = 8;
pub const POOL_CHUNK_NODES_MAX: u32 = 1024;

/// Chunks one such table holds: 67.1 million nodes, whose ids all lie below
/// the null one, and at most 32,768 headers for one growth to move. Owner:
/// the table's pool. Crossing: the pool's typed `NodeLimit`, before any
/// allocation.
pub const POOL_CHUNKS_MAX: u32 = 1 << 16;

/// Chunk headers the smallest such table has room for. Owner: the table.
/// Crossing: the next growth takes the next power of two.
pub const TABLE_HEADERS_MIN: u32 = 4;

/// Spare chunks a pool of an ordered map, or its suffix heap, keeps past a
/// bracket's close or a trim. Owner: the closes and trims, which pass it. Crossing: the rest are
/// returned to the allocator, and the next growth asks for them again.
pub const POOL_SPARE_CHUNKS_KEEP: u32 = 1;

/// Allocations of index trees' backing one MAINTAIN tick of a cell may free,
/// by its trim and its eviction pass together, a Maintenance unit each.
/// Owner: the tick's `TrimAllowance`. Crossing: the step yields, the eviction
/// pass ends with no key evicted while a tree it counts is marked, and a
/// later tick resumes. A write at the limit meanwhile frees what its own row
/// covers, and is refused `OOM` when that is not enough.
pub const IDX_TRIM_ALLOCATIONS_PER_TICK_MAX: u32 = 16;

/// Retired index trees a cell holds while their chunks are freed (ADR-0216
/// D9): a fixed array, never grown. Owner: the reclaim queue, which a
/// `DROP`'s validate leg reads under the DDL ticket. Crossing: the `DROP` is
/// refused `CapacityBusy(Index)` in its validate fan and nothing changes;
/// the queue drains by itself. It never parks, which would hold the ticket
/// across a reclamation.
pub const IDX_RECLAIM_QUEUE_MAX: usize = 64;

/// Allocations of index trees' backing one write at the limit may free
/// before its verdict. Keys never spend it; an allocation freed also counts
/// as one of the inline pass's evictions, a bound a const assertion holds at
/// or above this row, so this row is the one that binds the spares. Owner:
/// the gate's `TrimAllowance`. Crossing: no key is evicted while a tree the
/// gate counts is marked, and the write is refused `OOM`. A lower value
/// refuses writes this one admits.
pub const IDX_TRIM_ALLOCATIONS_PER_WRITE_MAX: u32 = 512;

/// Allocations a budget covers to be sure one trim step frees something: a
/// chunk and the table its leaving makes too large. Owner: the trim, and the
/// eviction pass, which reads its target again after each. Crossing: a
/// smaller budget may free nothing, and the step yields.
pub const IDX_TRIM_STEP_ALLOCATIONS: u32 = 2;

const _: () = assert!(
    IDX_TRIM_ALLOCATIONS_PER_TICK_MAX >= IDX_TRIM_STEP_ALLOCATIONS,
    "a whole tick covers a trim step"
);

/// The smallest and the largest block of an ordered map's suffix heap, in
/// bytes: a suffix takes its length and 4 B of tags, rounded up to 8 B, and
/// the largest holds the longest. Owner: the heap. Crossing: a suffix of 5 to
/// 12 B takes the smallest, a shorter one is in its entry; a longer suffix
/// than the largest holds does not exist (a const assertion reads
/// `ORDERED_KEY_MAX`).
pub const HEAP_BLOCK_BYTES_MIN: u32 = 16;
pub const HEAP_BLOCK_BYTES_MAX: u32 = 1024;

/// The first and the largest chunk of that heap, in bytes, and the chunks of
/// a size before it doubles. The largest passes `inf_foundation`'s 64 KiB
/// allocation constant, for the heap alone: a fill of one key length loses a
/// chunk's last partial block, up to block² ÷ chunk an entry, which at
/// 64 KiB is 11.8 B for 952 B blocks (ADR-0214's gate is 40 B of overhead).
/// Owner: the heap. Crossing: the next chunk.
pub const HEAP_CHUNK_BYTES_MIN: u32 = 4096;
pub const HEAP_CHUNK_BYTES_MAX: u32 = 1 << 20;
pub const HEAP_CHUNKS_A_SIZE: u32 = 8;

/// Chunks that heap's addresses name: 12 bits of a `u32`, over 20 of offset,
/// so about 3.94 GiB in all. Owner: the heap. Crossing: `HeapFull`, typed
/// and the tree unchanged, when every chunk is owned and none has room.
pub const HEAP_CHUNKS_MAX: u32 = 1 << 12;

/// Versions one MAINTAIN turn frees at most from the retained account, the
/// most keys one stream can name (ADR-0229 D9). Owner: the cell's hold
/// table. Crossing: the turn stops and the next turn frees the rest.
pub const REPLY_RELEASES_PER_TURN: usize = 1_024;

/// The retained account's cap a cell, at least: versions retired while a
/// read hold named them, Held or Queued (ADR-0229 D9). The cell's cap is
/// the larger of this and one maximum document reply. Owner: the cell's
/// hold table. Crossing: the step that passes it frees the oldest Queued
/// version, else revokes the least fresh Held one, until it fits; no
/// writer waits and nothing is refused.
pub const REPLY_RETAINED_BYTES_MAX: u64 = 128 * 1024 * 1024;

/// The least charge of a version in the retained account,
/// ⌈`MAX_VAL_LEN` ÷ `REPLY_RELEASES_PER_TURN`⌉ (ADR-0229 D9): a version is
/// charged the bytes its free would release and at least this, so a
/// retiring step frees at most ⌈its charge ÷ this⌉ versions. Owner: the
/// cell's hold table. Crossing: none, a floor.
pub const REPLY_RETAINED_CHARGE_BYTES_MIN: u64 =
    (crate::record::MAX_VAL_LEN as u64).div_ceil(REPLY_RELEASES_PER_TURN as u64);

const _: () = assert!(REPLY_RETAINED_CHARGE_BYTES_MIN == 16 * 1024);

/// R's most: a cell's retained cap over the least charge, plus the one
/// version a step is retiring, for a cap of at most 4 GiB (a
/// `doc-max-reply-bytes` past it is refused when the cell is assembled).
/// Owner: the cell's hold table.
pub const REPLY_HOLD_ENTRIES_MAX: u32 = (1 << 18) + 1;

const _: () = assert!(REPLY_RETAINED_BYTES_MAX < 4 << 30);
const _: () = assert!(REPLY_HOLD_ENTRIES_MAX as u64 == (4 << 30) / 16_384 + 1);

/// The bytes a cell's read holds are charged at most, `reply_holder_bytes`'s
/// cap (ADR-0229 D9, OD-5 (i)): each hold is charged
/// `REPLY_HOLD_REFERENCE_BYTES`. Owner: the cell's hold table. Crossing: a
/// capture past it returns the holds of stalled read streams, the stalest
/// first, until its own fit, else it is refused before effects,
/// `-TRYAGAIN reply capacity in use`.
pub const REPLY_HOLDER_BYTES_MAX: u64 = 2 << 20;

/// What one read hold is charged: what it occupies, one hold record, one
/// entry slot and the listing's leaf and branch slots, a sum of `size_of`
/// terms (ADR-0229 D9 rule 1). Owner: the cell's hold table. Crossing:
/// none, a charge.
pub const REPLY_HOLD_REFERENCE_BYTES: u64 = reference_charge_bytes();

/// What a hold occupies, the charge: the plant's build charges half.
const fn reference_charge_bytes() -> u64 {
    let stride = crate::store::hold_reference_bytes() as u64;
    if cfg!(inf_canary_reply_reference_below_stride) { stride / 2 } else { stride }
}

/// L: the read holds a cell's table holds at most, the holder cap over a
/// hold's charge (ADR-0229 D9). Owner: the cell's hold table. Crossing: as
/// `REPLY_HOLDER_BYTES_MAX`.
pub const REPLY_HOLD_REFERENCES_MAX: u32 =
    (REPLY_HOLDER_BYTES_MAX / REPLY_HOLD_REFERENCE_BYTES) as u32;

// A reference is charged at least what its hold occupies (I3), and one
// stream's references, one a key it names, fit the cap. The plant's build
// leaves the first to its runtime twin, which reads the charge against the
// census's resident stride (`a_reference_is_charged_its_resident_stride`).
#[cfg(not(inf_canary_reply_reference_below_stride))]
const _: () = assert!(REPLY_HOLD_REFERENCE_BYTES >= crate::store::hold_reference_bytes() as u64);
const _: () = assert!(REPLY_HOLD_REFERENCES_MAX as usize >= REPLY_RELEASES_PER_TURN);
const _: () = assert!(REPLY_HOLD_REFERENCES_MAX < u16::MAX as u32);

/// The ceiling a producer cell's S may be derived to: its stream slots and
/// owner records (ADR-0229 D9). S itself is the server's, passed at
/// assembly; it is at most `u16::MAX − L`, so that L + S hold records fit
/// a version's `Asked` count, a `u16`.
pub const REPLY_STREAM_OWNERS_MAX: u32 = u16::MAX as u32 - REPLY_HOLD_REFERENCES_MAX;

/// A producer cell's owner records, one a stream, built whole before the
/// cell serves (ADR-0229 D9, D3). Owner: the cell's hold table. Crossing:
/// an open at S ends the stalest read stream when it is stalled, else it
/// is refused before any effect; a record is never taken past S.
pub const REPLY_STREAM_OWNERS: Cap =
    Cap::entries::<REPLY_STREAM_OWNERS_MAX>("reply-stream-owners", CapFill::Serving);

/// The owner records' cap for `streams_max`, S, passed at assembly.
///
/// # Errors
/// `CapError::Layout` for an S of zero or past `REPLY_STREAM_OWNERS_MAX`.
pub(crate) const fn reply_stream_owners_cap(streams_max: u32) -> Result<Cap, CapError> {
    Cap::derived(&REPLY_STREAM_OWNERS, streams_max)
}

/// The most entries a cell's hold table is built with: L + S + R at S's
/// and R's ceilings (ADR-0229 D9 rule 2). Owner: the cell's hold table.
/// Crossing: a larger table is refused at assembly, `CapError::Layout`.
pub const REPLY_HOLD_TABLE_ENTRIES_MAX: u32 =
    REPLY_HOLD_REFERENCES_MAX + REPLY_STREAM_OWNERS_MAX + REPLY_HOLD_ENTRIES_MAX;

/// A cell's hold table's version entries, each named by its holds or its
/// own-bytes charge (ADR-0229 D9): L + S + R, derived at assembly. Owner:
/// the cell's hold table. Crossing: a capture and a charge take an entry,
/// a retirement none, so a step ends with at most L + S + R − 1; a capture
/// into a full table is a fail-stop of the cell.
pub const REPLY_HOLD_ENTRIES: Cap =
    Cap::entries::<REPLY_HOLD_TABLE_ENTRIES_MAX>("reply-hold-entries", CapFill::Serving);

/// The hold table's listing, the versions a hold names that are still
/// their key's, by exact key: as many as its entries. Owner and crossing:
/// as `REPLY_HOLD_ENTRIES`.
pub const REPLY_HOLD_LISTING: Cap =
    Cap::entries::<REPLY_HOLD_TABLE_ENTRIES_MAX>("reply-hold-listing", CapFill::Serving);

/// The hold table's hold records, one a read hold, each on its owner's
/// list (ADR-0229 D9): L + S, S of them a reserve outside L for write
/// rows' snapshots, one a stream. Owner: the cell's hold table. Crossing:
/// a capture into a full set is a fail-stop of the cell.
pub const REPLY_HOLD_RECORDS: Cap =
    Cap::entries::<{ u16::MAX as u32 }>("reply-hold-records", CapFill::Serving);

/// The hold table's caps for a cell whose retained cap is
/// `retained_cap_bytes` and whose S is `streams_max`: entries and listing
/// of L + S + R, R the cap over the least charge plus one, and hold
/// records of L + S.
///
/// # Errors
/// `CapError::Layout` for an R past `REPLY_HOLD_ENTRIES_MAX`, or an S of
/// zero or past `REPLY_STREAM_OWNERS_MAX`.
pub(crate) const fn reply_hold_caps(
    retained_cap_bytes: u64,
    streams_max: u32,
) -> Result<[Cap; 3], CapError> {
    let versions = retained_cap_bytes / REPLY_RETAINED_CHARGE_BYTES_MIN + 1;
    if versions > REPLY_HOLD_ENTRIES_MAX as u64
        || streams_max == 0
        || streams_max > REPLY_STREAM_OWNERS_MAX
    {
        return Err(CapError::Layout);
    }
    // R at most `REPLY_HOLD_ENTRIES_MAX` and S at most its ceiling, by the
    // checks above: each sum is at most its cap's ceiling, and exact.
    let records = REPLY_HOLD_REFERENCES_MAX + streams_max;
    let entries = records + versions as u32;
    match (
        Cap::derived(&REPLY_HOLD_ENTRIES, entries),
        Cap::derived(&REPLY_HOLD_LISTING, entries),
        Cap::derived(&REPLY_HOLD_RECORDS, records),
    ) {
        (Ok(entries), Ok(listing), Ok(records)) => Ok([entries, listing, records]),
        (Err(refused), _, _) | (_, Err(refused), _) | (_, _, Err(refused)) => Err(refused),
    }
}

/// Of a tier file, the part that must be dead before compaction copies the rest
/// for a write that is only remembered as refused: one in this many bytes. Unit:
/// none, a divisor. Owner: `TieredTable`'s picker. Crossing: a file with fewer
/// dead bytes stands as it is, and so do they, till more of it dies, 7/8 of
/// `DISK-BUDGET` are used or no byte more fits (ADR-0063 D3); meanwhile a write
/// that needs bytes is answered `DISKFULL`, and one in place is let in.
pub(crate) const REFUSED_COPY_PAYS_RATIO: u64 = 8;

/// Where a rewrite stops at a `DISK-BUDGET` (ADR-0266 D2): 99 % of it. The
/// hundredth above is what the frames of the bytes still to be filed take, and a
/// turn's drift. Unit: bytes. Owner: `TieredTable`'s disk admission. Crossing:
/// `DISKFULL` with the budget's text.
#[must_use]
pub(crate) const fn disk_rewrites_line_bytes(budget: u64) -> u64 {
    budget - budget / 100
}

/// Where a write that adds live bytes stops (ADR-0266 D2): 95 % of the budget, so
/// that whatever stands above it is dead or a copy, and can come back. Unit,
/// owner and crossing: [`disk_rewrites_line_bytes`]'s.
#[must_use]
pub(crate) const fn disk_adds_line_bytes(budget: u64) -> u64 {
    budget - budget / 20
}

/// The rewrite room (ADR-0266 D2): how far above the adds' line rewrites go while
/// a refused add waits, and the least that the disk may hold above its budget.
/// The mutable region's size, at most an eighth of the budget. Unit: bytes.
/// Owner: [`disk_rewrites_line_bytes`]'s. Crossing: none, it moves the lines.
#[must_use]
pub(crate) const fn disk_rewrite_room_bytes(budget: u64, mutable_target: u64) -> u64 {
    if mutable_target < budget / 8 { mutable_target } else { budget / 8 }
}
