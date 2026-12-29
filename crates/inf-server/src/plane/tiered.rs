//! M4-S26 — tiered command execution: the string family against
//! [`TieredTable`] with cold-read suspension (the S08 `cold_hardened`
//! shape at the plane), WAL staging with displacement origins staged
//! first (ADR-0057 D4 + ADR-0059 D9), the ADR-0063 D2 admission gate,
//! and the tail-stall park with its typed `STALLED` timeout.
//!
//! Custody rules this module lives by (§3.3 / L6): every borrow of
//! `Shared::store` / `Shared::tier` / `Shared::durable` is scoped to a
//! synchronous block — only plain data and waiters cross an `.await`;
//! after every resume the command re-resolves through the index and
//! retries with the fetched-but-mismatched address excluded (the ≈2⁻²²
//! fingerprint false positive).
//!
//! Recorded policy decisions (S26 owns them; see the M4 ledger):
//! - **Cold `DEL`/`GETDEL` verify**: a deletion whose candidate is cold
//!   fetches + verifies first — one Foreground cold read. A blind kill
//!   by `(hash, addr)` would return wrong counts and could kill an
//!   innocent colliding key, and its unknown length would silently
//!   degrade per-file dead-byte exactness (the compaction trigger's
//!   input). The §3.3 index-only rule stays binding for the TTL wheel
//!   and eviction — neither runs on tiered namespaces in M4.
//! - **No expiry on tiered namespaces in M4**: `SET` expiry options and
//!   the `EXPIRE` family refuse typed; `TTL` answers -1 for live keys.

//! - **Values at or above `BLOB-THRESHOLD`** refuse typed until the
//!   blob leg of this story lands (behind the same D8 refusal).
//! - **Shadow-slot reconciliation (M4.5-S37, ADR-0093)**: a plain `SET`
//!   whose only exact-hash candidate is cold appends its record and
//!   registers the candidate as a shadow instead of reading it on the
//!   command's critical path (`try_shadow_write`); the MAINTAIN
//!   reconciler (`shadow_pump`) reads and verifies it later. `DEL`/
//!   `GETDEL` resolve an open ticket synchronously first (`delete_one`)
//!   — a deleted key must never resurface with its unverified twin.

use super::*;
use crate::exec::Argv;
use crate::limits::KEY_RESTARTS_MAX;
use inf_runtime::ColdRefused;
use inf_store::{
    BlobThreshold, ColdCandidate, KeySearch, LogicalAddr, Probed, Standing, TieredTable,
};
use inf_wire::{Domain, Refusal, ValueSpec};
mod seat;
#[cfg(test)]
#[path = "tiered_identity_tests.rs"]
mod tiered_identity_tests;
#[cfg(test)]
#[path = "tiered_measure_tests.rs"]
mod tiered_measure_tests;
mod write;

use seat::Terms;
pub(super) use seat::writes_blob_by_arguments;
pub(super) use seat::{LeftBy, MayWait, OnPump, Seat, TieredNs};
use write::{
    Ended, TWIN_SCRATCH_CAP, append, del, ended, error_bytes, getdel, getset, incr, incrbyfloat,
    mset, set_cmd, setnx, setrange,
};
// `pumps` reconciles shadow twins through the tiered read path.
pub(super) use write::read_cold_record;

// ---- shared data definitions (behaviour lives in the child modules) ----------

/// Fixed-capacity `(twin, encoded_len)` scratch — the walk's only state
/// besides the cursor. Never heap-allocated.
#[derive(Default)]
pub(super) struct TwinScratch {
    slots: [(Option<LogicalAddr>, usize); TWIN_SCRATCH_CAP],
    len: usize,
}

/// Typed refusals (compat register entries ride the D8 lift).
const ERR_NO_EXPIRY: &str = "ERR expiry is not supported on tiered namespaces in M4";
const ERR_UNSUPPORTED: &str =
    "ERR this command is not supported on tiered namespaces in M4 (string family only)";
const ERR_COLD_IO: &str = "ERR cold read failed (tier I/O error)";
const ERR_COLD_BUSY: &str = "BUSY cold-read queue saturated, try again";
/// The cell's cold-read host has spent its identity space (ADR-0181 R4):
/// permanent for its boot, so each read is answered once, never `BUSY`.
const ERR_COLD_IDENTITY: &str = Refusal::IdentityExhausted(Domain::ColdRead).render();
const ERR_STALLED: &str =
    "STALLED tiered write timed out waiting for flush progress (TAIL-STALL-TIMEOUT)";
const ERR_FAILED: &str = "ERR durable plane failed (fail-stop)";
const ERR_BLOB_READ: &str = "ERR blob extent read failed (tier I/O error)";
const ERR_TOO_LARGE: &str = "ERR value exceeds BLOB-MAX for this namespace";
const ERR_OOM: &str = "OOM command not allowed when used memory > 'maxmemory'.";

/// Outcome of one tiered command under its apply's gate (ADR-0015 D6).
pub(super) enum TieredReply<G> {
    Done(OwnedReply),
    /// An `always`-class write: the reply may only ship once the fsync
    /// watermark covers `seq` (§8.2 — ack after fsync).
    /// `gate` is what it waits behind.
    Gated {
        reply: OwnedReply,
        seq: u64,
        gate: G,
    },
}

/// What one tiered command did: its producers report, its gate decides.
pub(super) enum TierWrite {
    Done(OwnedReply),
    /// A write that staged its durable effect at `seq`, in any class.
    Staged {
        reply: OwnedReply,
        seq: u64,
    },
    /// Nothing: the settings in force made a record of its long while it
    /// waited, and it is judged again under them (ADR-0255 A2).
    Long,
}

/// A RAM record whose bytes are its value. A `StringExtent` record's RAM
/// bytes are its 24-byte extent reference (ADR-0061 D1), so the one
/// constructor reads the type tag first: a [`Resolved::Ram`] cannot name
/// a reference (issue #11, a promoted reference served as the value).
mod inline {
    use inf_store::{LogicalAddr, TieredTable, TypeTag};

    #[derive(Copy, Clone)]
    pub(super) struct InlineAddr(LogicalAddr);

    impl InlineAddr {
        /// `None` for a `StringExtent` record: its value is in the extent.
        pub(super) fn of(table: &TieredTable, addr: LogicalAddr) -> Option<InlineAddr> {
            (table.record(addr).type_tag != TypeTag::StringExtent).then_some(InlineAddr(addr))
        }

        /// Planted-bug canary (`scripts/sim-canaries.sh`): the post-wait
        /// re-resolve takes its RAM record as inline without the tag.
        #[cfg(inf_canary_promoted_extent_inline)]
        pub(super) fn unchecked(addr: LogicalAddr) -> InlineAddr {
            InlineAddr(addr)
        }

        pub(super) fn addr(self) -> LogicalAddr {
            self.0
        }
    }
}
use inline::InlineAddr;

/// One resolved key.
enum Resolved {
    Miss,
    /// RAM-resident inline record; the caller re-reads parts inside its own
    /// borrow (no await separates resolution from use on the Ram arm).
    Ram(InlineAddr),
    /// Cold record fetched and key-verified: its image, verbatim.
    Cold {
        addr: LogicalAddr,
        image: Vec<u8>,
    },
    /// Blob-resident record: the value fetched from its extent. `encoded_len`
    /// is the 24-byte-reference record's length — the displacement/accounting
    /// unit, never the value's.
    Extent {
        addr: LogicalAddr,
        value: Vec<u8>,
        version: u32,
        encoded_len: usize,
    },
    /// Terminal typed reply (I/O error, saturation, dropped namespace).
    Fail(&'static str),
}

/// Where one key's record is, as far as RAM and the record's own bytes say: an
/// extent is named, never opened (ADR-0255 D2). It is current in the borrow it
/// is asked in: no suspension follows the check of its key.
enum Located {
    Miss,
    Ram(InlineAddr),
    /// An inline record that was read: its image, verbatim.
    Cold {
        addr: LogicalAddr,
        image: Vec<u8>,
    },
    /// The record is a reference: the value is in the extent it names.
    Reference {
        addr: LogicalAddr,
        ext: inf_store::ExtentRef,
        version: u32,
        encoded_len: usize,
    },
    /// Terminal typed reply (I/O error, saturation, dropped namespace).
    Fail(&'static str),
}

/// How much of a cold record its reader needs.
#[derive(Copy, Clone, PartialEq, Eq)]
enum ColdNeed {
    /// All of it: its value is served, copied or promoted.
    Record,
    /// Its key, length and version, which its key window holds: a window of
    /// one or two frames and not the pool's four, as `SCAN` reads to name a
    /// key (ADR-0055 D4). Beside a flush, a longer read waits longer.
    Head,
}

/// Whether a verified cold fetch feeds the ADR-0085 promotion hook.
/// Reads do; the write funnels' resolves never do — a write's
/// `overwrite` already copies to the tail, so promoting first would
/// double-place the record — and a deletion's fetch is a kill, not an
/// access. `SCAN`'s enumeration (`fetch_key`) never reaches `resolve`.
#[derive(Copy, Clone, PartialEq, Eq)]
enum PromoteOnCold {
    Read,
    /// A read on a pump: a record that names an extent is not offered, since
    /// the command leaves and reads it again in its lane (ADR-0255 D2). Two
    /// offers of one read would be the second touch that promotes.
    ReadInline,
    Never,
}

impl PromoteOnCold {
    /// What a resolve that may read an extent offers from `S`.
    fn at_seat<S: Seat>(self) -> PromoteOnCold {
        // Canary: the pump offers what the lane offers again.
        let once = !cfg!(inf_canary_pump_offers_blob);
        if once && !S::WAITS && self == PromoteOnCold::Read {
            return PromoteOnCold::ReadInline;
        }
        self
    }
}

impl ColdNeed {
    /// The bytes the first window is planned to hold.
    fn first_len(self) -> usize {
        match self {
            ColdNeed::Record => TieredTable::RECORD_HEADER_LEN,
            ColdNeed::Head => TieredTable::KEY_PREFIX_LEN,
        }
    }

    /// The bytes needed of a record of `len` bytes.
    fn part_of(self, len: usize) -> usize {
        match self {
            ColdNeed::Record => len,
            ColdNeed::Head => len.min(TieredTable::KEY_PREFIX_LEN),
        }
    }
}

/// Why a write could not complete this attempt.
enum WriteBlock {
    /// Staging ring full — park on `drained`, re-resolve, retry.
    StagingFull,
    /// Tail allocation stalled on flush/release progress — park on the
    /// stall gate (deadline-bounded, ADR-0053 D4).
    Stall,
    /// The resolved slot moved while the write was suspended on its
    /// extent read (review of 2026-08-30, F-L06-03) — re-resolve; the
    /// caller bounds the retries.
    Replan,
    /// The extent-seal window gave no unit (ADR-0163 D2): the writer's turn,
    /// parked in the window's queue — the write loop holds it, awaits it,
    /// re-resolves and reserves with it. A park always carries its turn, so
    /// the loop never re-runs without a wake, and the word of a task that may
    /// wait, so no apply pump waits here (ADR-0255 D2). Nothing was created; no
    /// reply of its own.
    ExtentWindow(crate::durable::ExtentTurn, MayWait),
    /// The settings in force made the record long: no wait places it.
    Long,
    /// Terminal typed reply.
    Reply(OwnedReply),
}

/// The displaced record a write kills: `(addr, encoded_len, version)`.
type Displaced = Option<(LogicalAddr, usize, u32)>;

/// Whether a resolved `Displaced` is still current when the write runs
/// (F-L06-03). Every `resolve` arm but one returns under the borrow
/// that verified the slot; the blob arm suspends on `fetch_extent`
/// after its verification (one await per cold window, up to 65 k of
/// them), so a concurrent write, delete, compaction relocation or
/// promotion may have moved the slot underneath it — and the store
/// answers a stale address with a panic, correctly (`Index::replace`).
/// A cold place kept over a wait for room is the other that may be stale
/// (ADR-0278 D9).
#[derive(Copy, Clone, PartialEq, Eq)]
enum WriteGuard {
    /// No suspension separates the resolve from the write.
    Current,
    /// A suspension followed the verification, the resolve's own for an
    /// extent or a wait for room with a cold place kept: re-verify the
    /// slot under the write's own borrow — the guard `delete_one`
    /// already had.
    Reverify,
}

/// The reply past [`KEY_RESTARTS_MAX`] restarts of one command's loop.
const ERR_KEY_KEPT_CHANGING: &str =
    "BUSY the key kept changing under this command's cold reads — retry";
const ERR_NS_DROPPED: &str = "ERR the selected namespace was dropped (INF.NS USE again)";

/// What a refused write's stall probe is sized from (ADR-0102 D3,
/// F-L06-05): the inline record's value, or the 24-byte extent
/// reference — never a blob's bytes.
enum StallProbe<'a> {
    /// The value, and the threshold that left it inline.
    Inline(&'a [u8], BlobThreshold),
    Extent,
}

impl WriteGuard {
    fn of(resolved: &Resolved) -> WriteGuard {
        match resolved {
            Resolved::Extent { .. } => WriteGuard::Reverify,
            Resolved::Miss | Resolved::Ram(_) | Resolved::Cold { .. } | Resolved::Fail(_) => {
                WriteGuard::Current
            }
        }
    }
}

/// One tiered command, executed to a complete reply under its apply's gate:
/// it stages with the gate's fsync class (tiered ⊆ durable — ADR-0062 D1),
/// and a staged write's reply is gated when the gate waits.
/// One future, so the gate is held across the command beside its arguments
/// and never copied into a second frame. The caller read the namespace's
/// threshold in this same step, once; `Err` leaves its pump before any effect
/// (ADR-0255 D2). A command whose record the settings in force made long, with
/// nothing done, reads its terms again and starts over (ADR-0255 A2).
#[allow(clippy::too_many_arguments, reason = "the execution funnel's one context")]
pub(super) async fn dispatch_tiered<O, F, G, S: Seat>(
    shared: &Rc<Shared<O, F>>,
    origin: ExecOrigin,
    TieredNs { ns, mut threshold }: TieredNs,
    meta: &'static inf_wire::CommandMeta,
    argv: &[&[u8]],
    proto: Protocol,
    gate: ApplyGate<G>,
    seat: S,
) -> Result<TieredReply<G>, S::Leave>
where
    O: PlaneObserver + 'static,
    F: SegmentFs + Clone + 'static,
{
    if !S::WAITS && writes_blob_by_arguments(meta.value, argv, threshold) {
        seat.stay(LeftBy::Arguments)?;
    }
    let started = shared.now.get();
    let cold_before = cold_issued(shared);
    let at_resolve = LeftBy::at_resolve(meta.value);
    let (reply, staged) = loop {
        let terms = Terms { seat, class: gate.class(), threshold, at_resolve, plain_set: false };
        match run_command(shared, ns, meta, argv, proto, terms).await? {
            TierWrite::Done(reply) => break (reply, None),
            TierWrite::Staged { reply, seq } => break (reply, Some(seq)),
            TierWrite::Long => {
                let Some(now) = TieredNs::of(&shared.store.borrow(), ns) else {
                    break (error_bytes(shared, proto, ERR_NS_DROPPED), None);
                };
                threshold = now.threshold;
                // It leaves its pump as one that began now would: by its
                // arguments, or as one that only this cell can size, which
                // alone may be refused its lane (ADR-0255 D3).
                let sized = writes_blob_by_arguments(meta.value, argv, threshold);
                seat.stay(if sized { LeftBy::Arguments } else { LeftBy::Judged })?;
            }
        }
    };
    note_served(shared, origin, ns, argv, (started, cold_before), reply.bytes());
    Ok(match gate.settle(staged) {
        Some((seq, gate)) => TieredReply::Gated { reply, seq, gate },
        None => TieredReply::Done(reply),
    })
}

/// A served tiered command's service time and execution, recorded after its
/// reply is complete; `before` is the loop clock and the cold reads issued
/// when it began.
fn note_served<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    origin: ExecOrigin,
    ns: NsId,
    argv: &[&[u8]],
    before: (Nanos, u64),
    reply_bytes: &[u8],
) {
    let (started, cold_before) = before;
    // Split service histograms (ADR-0064 D3): µs on the loop clock,
    // lane-tagged by whether this command issued any cold read. The
    // loop clock is frozen per reactor iteration, so a command that
    // never suspends records exactly 0 whatever its true service time:
    // the ram-hit lane resolves *iteration crossings* (parks, stalls),
    // not microseconds — `INFO` therefore refuses to render its
    // percentiles as numbers (`admin::tiering_section`). The cold lane
    // always crosses an iteration and stays honest.
    let elapsed = shared.now.get().saturating_sub(started).as_micros();
    let served_cold = cold_issued(shared) > cold_before;
    if let Some(tier) = shared.tier.borrow_mut().as_mut() {
        if served_cold {
            tier.cold_us.record(elapsed);
        } else {
            tier.ram_hit_us.record(elapsed);
        }
    }
    shared.observer.execute(
        &shared.store,
        crate::plane::RetainedStep::Command,
        shared.cell,
        (origin, super::ExecScope::Ns(ns)),
        (argv, reply_bytes),
        shared.now.get(),
    );
}

fn cold_issued<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
) -> u64 {
    shared
        .tier
        .borrow()
        .as_ref()
        .and_then(|t| t.cold.as_ref().map(|c| c.counters().enqueued))
        .unwrap_or(0)
}

#[allow(clippy::wildcard_enum_match_arm, reason = "ADR-0143: column tiered_handler")]
async fn run_command<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static, S: Seat>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    meta: &'static inf_wire::CommandMeta,
    argv: &[&[u8]],
    proto: Protocol,
    terms: Terms<S>,
) -> Result<TierWrite, S::Leave> {
    let seat = terms.seat;
    match meta.id {
        CommandId::Get => read_value(shared, ns, argv.arg(1), proto, seat).await,
        CommandId::Mget => mget(shared, ns, argv, proto, seat).await,
        CommandId::Exists | CommandId::Touch => Ok(exists(shared, ns, argv, proto).await),
        CommandId::Strlen => Ok(strlen(shared, ns, argv.arg(1), proto).await),
        CommandId::Type => Ok(type_cmd(shared, ns, argv.arg(1), proto).await),
        CommandId::Ttl | CommandId::Pttl => Ok(ttl(shared, ns, argv.arg(1), proto).await),
        CommandId::Getrange | CommandId::Substr => getrange(shared, ns, argv, proto, seat).await,
        CommandId::Dbsize => Ok(dbsize(shared, ns, proto).await),
        CommandId::Scan => Ok(scan(shared, ns, argv, proto).await),
        CommandId::Set => set_cmd(shared, ns, argv, proto, terms).await,
        CommandId::Setnx => setnx(shared, ns, argv, proto, terms).await,
        CommandId::Getset => getset(shared, ns, argv, proto, terms).await,
        CommandId::Getdel => getdel(shared, ns, argv, proto, terms).await,
        CommandId::Getex => {
            if argv.len() > 2 {
                return Ok(done_error(shared, proto, ERR_NO_EXPIRY));
            }
            read_value(shared, ns, argv.arg(1), proto, seat).await
        }
        CommandId::Append => append(shared, ns, argv, proto, terms).await,
        CommandId::Setrange => setrange(shared, ns, argv, proto, terms).await,
        CommandId::Incr | CommandId::Decr | CommandId::IncrBy | CommandId::DecrBy => {
            incr(shared, ns, meta.id, argv, proto, terms).await
        }
        CommandId::IncrByFloat => incrbyfloat(shared, ns, argv, proto, terms).await,
        CommandId::Mset => mset(shared, ns, argv, proto, terms).await,
        CommandId::Del | CommandId::Unlink => del(shared, ns, argv, proto, terms).await,
        CommandId::Expire
        | CommandId::Pexpire
        | CommandId::Expireat
        | CommandId::Pexpireat
        | CommandId::Persist
        | CommandId::Setex
        | CommandId::Psetex => Ok(done_error(shared, proto, ERR_NO_EXPIRY)),
        _ => Ok(done_error(shared, proto, ERR_UNSUPPORTED)),
    }
}

fn done_error<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    proto: Protocol,
    message: &str,
) -> TierWrite {
    let mut reply = OpenReply::new(shared.take_reply_buf());
    RespWriter::new(reply.reply(), proto).error(message);
    TierWrite::Done(reply.finish())
}

// ---- resolution (the hardened fetch-verify-retry shape) ----

/// One planned window of a candidate's record, its read enqueued.
struct ColdPlan {
    wait: inf_runtime::ColdWait,
    frames: u64,
    skip: usize,
}

/// Enqueues the read of `len` bytes at `at`, an address inside a record the
/// index named in this same turn.
fn read_window<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    at: LogicalAddr,
    len: usize,
    need: ColdNeed,
) -> Result<ColdPlan, &'static str> {
    let tier = shared.tier.borrow();
    let Some(t) = tier.as_ref().and_then(|t| t.ns(ns)) else {
        return Err(ERR_NS_DROPPED);
    };
    let Some(cold) = tier.as_ref().and_then(|t| t.cold.clone()) else {
        return Err(ERR_COLD_IO);
    };
    let planned = match need {
        ColdNeed::Record => t.plan_cold_read(at, len),
        ColdNeed::Head => t.plan_cold_prefix(at, len),
    };
    let Some((fd, key, offset, frames, skip)) = planned else {
        // A slot is repointed before its file leaves the catalog.
        debug_assert!(false, "cold slot outside every catalogued file");
        return Err(ERR_COLD_IO);
    };
    let bytes = frames as usize * inf_log::TIER_FRAME_BYTES;
    // The enqueue stamp and `on_completion`'s stamp must come from the
    // same injected clock (L7): the plane completes with `cx.now`, so a
    // zero here turns `cold_read_p99_us` into absolute uptime — the
    // v0.4.0-alpha soak's 85899345919 µs fingerprint (instrument fix).
    let now_us = shared.now.get().as_micros();
    // Deterministic stand-in for a saturated cold queue (the BUSY leg's
    // fault point — review of 2026-08-30, C2′).
    if inf_foundation::fault::fire(crate::fault::COLD_ENQUEUE_FULL) {
        return Err(ERR_COLD_BUSY);
    }
    let offset = unaddressable_plant(offset);
    match cold.enqueue(fd, key, offset, bytes, inf_runtime::ReadClass::Foreground, now_us) {
        Ok(wait) => Ok(ColdPlan { wait, frames, skip }),
        Err(ColdRefused::QueueFull) => Err(ERR_COLD_BUSY),
        // Permanent (ADR-0167 D3): the one cold-read-failure reply, never
        // backpressure a client would retry.
        Err(ColdRefused::Unrepresentable(_)) => Err(ERR_COLD_IO),
        Err(ColdRefused::IdentityExhausted) => Err(ERR_COLD_IDENTITY),
    }
}

/// The `cold_enqueue_unaddressable` fault point (ADR-0167 D3): replaces a
/// planned cold-read position with the first one the kernel cannot address,
/// right before `enqueue`, so the real refusal and the caller's real arm run.
fn unaddressable_plant(offset: u64) -> u64 {
    if inf_foundation::fault::fire(crate::fault::COLD_ENQUEUE_UNADDRESSABLE) {
        i64::MAX.cast_unsigned() + 1
    } else {
        offset
    }
}

/// Serves a verified cold record image: the ADR-0085 promotion offer
/// first (reads only — `promote`), then the inline value or the extent
/// reference. `image` is the verbatim record the resolve loop fetched and
/// key-verified; promotion relocates exactly these bytes, so a
/// re-encode can never re-type the record (the ADR-0059 D2 rule).
fn serve_cold_image<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    hash: u64,
    addr: LogicalAddr,
    image: Vec<u8>,
    promote: PromoteOnCold,
) -> Located {
    let (version, encoded_len, ext) = {
        let parts = TieredTable::decode_record(&image);
        (parts.version, parts.encoded_len, parts.extent_ref())
    };
    let offered = match promote {
        PromoteOnCold::Read => true,
        PromoteOnCold::ReadInline => ext.is_none(),
        PromoteOnCold::Never => false,
    };
    if offered {
        offer(shared, ns, hash, addr, &image);
    }
    match ext {
        Some(ext) => Located::Reference { addr, ext, version, encoded_len },
        None => Located::Cold { addr, image },
    }
}

/// One touch of a cold record a read was served from. `try_promote` verifies
/// the pair, so a record that moved since is a counted skip: best-effort, a
/// skip of any kind is exactly the pre-S30 behavior.
fn offer<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    hash: u64,
    addr: LogicalAddr,
    image: &[u8],
) {
    if let Some(table) = shared.store.borrow_mut().tiered_store_mut(ns) {
        table.try_promote(hash, addr, image);
    }
}

/// The value inside a cold record's image.
fn value_of(image: &[u8]) -> &[u8] {
    TieredTable::decode_record(image).value
}

/// Resolves one key to its value's bytes: [`locate`], then the extent of a
/// reference, which only a task that may wait reads. On a pump the command
/// leaves instead, as `left_by`, with the extent unopened (ADR-0255 D2).
async fn resolve<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static, S: Seat>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    key: &[u8],
    hash: u64,
    promote: PromoteOnCold,
    seat: S,
    left_by: LeftBy,
) -> Result<Resolved, S::Leave> {
    let located = match look(shared, ns, key, hash) {
        Ok(Located::Ram(inline)) => return Ok(Resolved::Ram(inline)),
        Ok(located) => located,
        Err(cold) => {
            let sought = seek_cold(shared, ns, cold, ColdNeed::Record).await;
            serve_sought(shared, ns, hash, sought, promote.at_seat::<S>())
        }
    };
    Ok(match located {
        Located::Miss => Resolved::Miss,
        Located::Ram(inline) => Resolved::Ram(inline),
        Located::Cold { addr, image } => Resolved::Cold { addr, image },
        Located::Fail(line) => Resolved::Fail(line),
        Located::Reference { addr, ext, version, encoded_len } => {
            let may_wait = seat.stay(left_by)?;
            match fetch_extent(shared, ns, ext, may_wait).await {
                Ok(value) => Resolved::Extent { addr, value, version, encoded_len },
                Err(line) => {
                    note_read_failed(shared, ns);
                    Resolved::Fail(line)
                }
            }
        }
    })
}

/// Counts a read whose failure its command answers typed: the failure rate is
/// scrapeable (`cold_read_errors`, `INFO tiering`), not visible per reply
/// alone (L10).
fn note_read_failed<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
) {
    if let Some(table) = shared.store.borrow_mut().tiered_store_mut(ns) {
        table.note_cold_read_error();
    }
}

/// What a finished search answers a reader of the whole record.
fn serve_sought<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    hash: u64,
    sought: Sought,
    promote: PromoteOnCold,
) -> Located {
    match sought {
        Sought::Read { addr, image } => serve_cold_image(shared, ns, hash, addr, image, promote),
        Sought::Settled(located) => located,
    }
}

/// Whether a write that meets its key's cold record finds a lane free to read
/// it in (ADR-0278 D9); with none it reads on its pump, and is counted.
fn read_lane_free<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
) -> bool {
    // Canary: no write leaves for its read.
    if cfg!(inf_canary_read_lane_never) {
        return false;
    }
    let depth = {
        let tier = shared.tier.borrow();
        tier.as_ref().and_then(|t| t.cold.as_ref()).map_or(0, |cold| cold.qd_cap())
    };
    let depth = u32::try_from(depth).unwrap_or(u32::MAX);
    let free = shared.ns_applies.borrow().read_lane_free(depth);
    if !free {
        shared.node.read_lanes_full.set(shared.node.read_lanes_full.get() + 1);
    }
    free
}

/// Finds the record that a write displaces without its value, `None` for an
/// absent key: a cold one is read as far as its key alone. `leaves` is the seat
/// of a write that may read it elsewhere: the outer `Err` leaves before the
/// read, with nothing done.
async fn displaced<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static, S: Seat>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    key: &[u8],
    hash: u64,
    leaves: Option<S>,
) -> Result<Result<Displaced, &'static str>, S::Leave> {
    let located = match look(shared, ns, key, hash) {
        Ok(located) => located,
        Err(cold) => {
            if let Some(seat) = leaves {
                seat.read_here(|| read_lane_free(shared))?;
            }
            match seek_cold(shared, ns, cold, ColdNeed::Head).await {
                Sought::Read { addr, image } => return Ok(Ok(Some(displaced_cold(addr, &image)))),
                Sought::Settled(located) => located,
            }
        }
    };
    Ok(Ok(match located {
        Located::Miss => None,
        Located::Ram(inline) => {
            let ks = shared.store.borrow();
            let table = ks.tiered_store(ns).expect("resolved on this table");
            let parts = table.record(inline.addr());
            Some((inline.addr(), parts.encoded_len, parts.version))
        }
        Located::Cold { addr, image } => Some(displaced_cold(addr, &image)),
        Located::Reference { addr, version, encoded_len, .. } => Some((addr, encoded_len, version)),
        Located::Fail(line) => return Ok(Err(line)),
    }))
}

/// The place of the cold record at `addr`, whose first bytes are `head`.
fn displaced_cold(addr: LogicalAddr, head: &[u8]) -> (LogicalAddr, usize, u32) {
    let len = TieredTable::record_len_from_header(head);
    (addr, len, TieredTable::record_version_from_header(head))
}

/// Finds one key's record: RAM hit, verified cold fetch, or miss — the S08
/// hardened loop. What a read that opens no extent asks.
async fn locate<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    key: &[u8],
    hash: u64,
    promote: PromoteOnCold,
) -> Located {
    match look(shared, ns, key, hash) {
        Ok(located) => located,
        Err(cold) => {
            let sought = seek_cold(shared, ns, cold, ColdNeed::Record).await;
            serve_sought(shared, ns, hash, sought, promote)
        }
    }
}

/// A search that RAM did not settle, with the candidate to read next.
struct ColdSearch<'k> {
    search: KeySearch<'k>,
    candidate: ColdCandidate,
}

/// A key's first look, with no wait. What it hands on is moved, never lent, so
/// the task that then waits holds one search and not two.
#[inline]
fn look<'k, O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    key: &'k [u8],
    hash: u64,
) -> Result<Located, ColdSearch<'k>> {
    let search = KeySearch::new(key, hash);
    seek(shared, ns, &search).map_err(|candidate| ColdSearch { search, candidate })
}

/// Names a RAM-resident record by its type: an inline record as itself, a
/// `StringExtent` record by the extent it refers to.
/// The probe's RAM arm and the re-resolve after a cold wait both come
/// here — a reference a concurrent read promoted into RAM while this one
/// waited is the second's case (issue #11). No await separates the
/// caller's lookup from this borrow, so the table and the record stand.
fn locate_ram<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    addr: LogicalAddr,
) -> Located {
    let ks = shared.store.borrow();
    in_ram(ks.tiered_store(ns).expect("resolved on this table"), addr)
}

/// What the index and RAM say of the searched key, in one borrow; `Err` is
/// the cold candidate that only a read can settle. It fails for a dropped
/// namespace alone, which has no table left to count the failure on.
#[inline]
fn seek<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    search: &KeySearch<'_>,
) -> Result<Located, ColdCandidate> {
    let ks = shared.store.borrow();
    let Some(table) = ks.tiered_store(ns) else { return Ok(Located::Fail(ERR_NS_DROPPED)) };
    match search.probe(table) {
        Probed::Ram(addr) => Ok(in_ram(table, addr)),
        Probed::Miss => Ok(Located::Miss),
        Probed::Cold(candidate) => Err(candidate),
    }
}

/// The RAM record at `addr`, by its type.
#[inline]
fn in_ram(table: &TieredTable, addr: LogicalAddr) -> Located {
    if let Some(inline) = InlineAddr::of(table, addr) {
        return Located::Ram(inline);
    }
    let parts = table.record(addr);
    let ext = inf_store::ExtentRef::decode(parts.value);
    Located::Reference { addr, ext, version: parts.version, encoded_len: parts.encoded_len }
}

/// What a candidate's reads ended in.
enum Fetched {
    /// The whole record, still slotted, and the key has none in RAM.
    Image(Vec<u8>),
    /// The key's record is in RAM now (a promotion or a write put it there).
    Ram(LogicalAddr),
    /// The candidate's record moved or died during a read.
    Gone,
    /// Planted-bug canary (`scripts/sim-canaries.sh`): another record is
    /// offered first, taken for proof that this one is another key's.
    #[cfg(inf_canary_retry_excludes_unread)]
    Behind,
    Fail(&'static str),
}

/// Reads `candidate`'s record, as much of it as `need` says: its header's
/// window first and the remainder after, asking after each read whether the
/// record still stands.
async fn fetch_candidate<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    search: &KeySearch<'_>,
    candidate: &ColdCandidate,
    need: ColdNeed,
) -> Fetched {
    let mut image: Vec<u8> = Vec::new();
    // What the first window must hold, until it has named the record's length.
    let mut total = need.first_len();
    while image.len() < total {
        let (at, left) = (candidate.at(image.len()), total - image.len());
        let ColdPlan { wait, frames, skip } = match read_window(shared, ns, at, left, need) {
            Ok(window) => window,
            Err(line) => return Fetched::Fail(line),
        };
        let done = wait.await;
        if done.outcome().is_err() {
            return Fetched::Fail(ERR_COLD_IO);
        }
        let ks = shared.store.borrow();
        let Some(table) = ks.tiered_store(ns) else {
            return Fetched::Fail(ERR_NS_DROPPED);
        };
        match search.standing(table, candidate) {
            // Canary: a write displaces the record it read, standing or not.
            #[cfg(inf_canary_displaces_what_it_read)]
            Standing::Ram(_) | Standing::Gone if need == ColdNeed::Head => {}
            Standing::Ram(addr) => return Fetched::Ram(addr),
            Standing::Gone => return Fetched::Gone,
            Standing::Slotted => {}
        }
        #[cfg(inf_canary_retry_excludes_unread)]
        if search.stands_behind(table, candidate) {
            return Fetched::Behind;
        }
        let held = frames as usize * inf_log::TIER_FRAME_DATA - skip;
        match done.bytes(|window| take_window(window, skip, held, need, &mut image)) {
            Some(len) => total = len,
            None => return Fetched::Fail(ERR_COLD_IO),
        }
    }
    Fetched::Image(image)
}

/// Appends to `image` what a landed window holds of the part of its record
/// that `need` names: `held` bytes at most, past `skip`. Returns that part's
/// length, or `None` when a frame fails its CRC.
fn take_window(
    window: &[u8],
    skip: usize,
    held: usize,
    need: ColdNeed,
    image: &mut Vec<u8>,
) -> Option<usize> {
    if image.is_empty() {
        inf_log::tier_extract(window, skip, TieredTable::RECORD_HEADER_LEN, image).ok()?;
        let total = need.part_of(TieredTable::record_len_from_header(image));
        image.reserve_exact(total - image.len());
        // The extract replaces what it is given: the header is read again.
        inf_log::tier_extract(window, skip, total.min(held), image).ok()?;
        return Some(total);
    }
    let total = need.part_of(TieredTable::record_len_from_header(image));
    let mut piece = Vec::new();
    inf_log::tier_extract(window, skip, (total - image.len()).min(held), &mut piece).ok()?;
    image.extend_from_slice(&piece);
    Some(total)
}

/// Where the search past RAM ended.
enum Sought {
    /// At the key's cold record: what was read of it, as asked.
    Read { addr: LogicalAddr, image: Vec<u8> },
    /// Without one: a miss, a failure, or a record in RAM by then.
    Settled(Located),
}

/// The search past RAM: a cold candidate is read, and its bytes settle it.
/// Each turn excludes one record for good or spends a restart, and a restart
/// needs another command or MAINTAIN to have moved the record. A read that
/// fails is counted.
async fn seek_cold<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    ColdSearch { mut search, mut candidate }: ColdSearch<'_>,
    need: ColdNeed,
) -> Sought {
    let mut restarts: u8 = 0;
    let failed = |line| {
        note_read_failed(shared, ns);
        Sought::Settled(Located::Fail(line))
    };
    loop {
        match fetch_candidate(shared, ns, &search, &candidate, need).await {
            Fetched::Image(image) => {
                let Some(record_key) = TieredTable::key_from_prefix(&image) else {
                    debug_assert!(false, "what either need reads holds the record's key");
                    return failed(ERR_COLD_IO);
                };
                if let Some(addr) = search.read(candidate, record_key) {
                    return Sought::Read { addr, image };
                }
            }
            #[cfg(not(inf_canary_promoted_extent_inline))]
            Fetched::Ram(addr) => return Sought::Settled(locate_ram(shared, ns, addr)),
            #[cfg(inf_canary_promoted_extent_inline)]
            Fetched::Ram(addr) => {
                return Sought::Settled(Located::Ram(InlineAddr::unchecked(addr)));
            }
            Fetched::Gone => {
                restarts += 1;
                if restarts > KEY_RESTARTS_MAX {
                    return failed(ERR_KEY_KEPT_CHANGING);
                }
            }
            #[cfg(inf_canary_retry_excludes_unread)]
            Fetched::Behind => {
                let _ = search.read(candidate, b"");
            }
            Fetched::Fail(line) => return failed(line),
        }
        candidate = match seek(shared, ns, &search) {
            Ok(located) => return Sought::Settled(located),
            Err(next) => next,
        };
    }
}

// ---- read commands ----

async fn read_value<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static, S: Seat>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    key: &[u8],
    proto: Protocol,
    seat: S,
) -> Result<TierWrite, S::Leave> {
    let hash = shared.hasher.hash(key);
    let resolved = resolve(shared, ns, key, hash, PromoteOnCold::Read, seat, LeftBy::Extent);
    let resolved = resolved.await?;
    let mut reply = OpenReply::new(shared.take_reply_buf());
    let mut w = RespWriter::new(reply.reply(), proto);
    match resolved {
        Resolved::Miss => w.null(),
        Resolved::Ram(inline) => {
            let addr = inline.addr();
            let ks = shared.store.borrow();
            let table = ks.tiered_store(ns).expect("resolved on this table");
            // Planted-bug canary (ADR-0129 A1, `scripts/sim-canaries.sh`):
            // the tiered read path lies like `exec.rs`'s GET, so the
            // tiered writers' own expectation is proven to have teeth.
            #[cfg(inf_canary_reply_lie)]
            w.bulk(&[table.record(addr).value, b"!"].concat());
            #[cfg(not(inf_canary_reply_lie))]
            w.bulk(table.record(addr).value);
        }
        #[cfg(inf_canary_reply_lie)]
        Resolved::Cold { image, .. } => w.bulk(&[value_of(&image), b"!"].concat()),
        #[cfg(inf_canary_reply_lie)]
        Resolved::Extent { value, .. } => w.bulk(&[value.as_slice(), b"!"].concat()),
        #[cfg(not(inf_canary_reply_lie))]
        Resolved::Cold { image, .. } => w.bulk(value_of(&image)),
        #[cfg(not(inf_canary_reply_lie))]
        Resolved::Extent { value, .. } => w.bulk(&value),
        Resolved::Fail(message) => w.error(message),
    }
    Ok(TierWrite::Done(reply.finish()))
}

async fn mget<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static, S: Seat>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    argv: &[&[u8]],
    proto: Protocol,
    seat: S,
) -> Result<TierWrite, S::Leave> {
    let mut reply = OpenReply::new(shared.take_reply_buf());
    RespWriter::new(reply.reply(), proto).array_header(argv.len() - 1);
    // On a pump a later key may send the command to a lane, which reads every
    // key again: no key is offered before the last one stands (ADR-0255 D2).
    let promote = if S::WAITS { PromoteOnCold::Read } else { PromoteOnCold::Never };
    let mut unoffered = Vec::new();
    for key in &argv[1..] {
        let hash = shared.hasher.hash(key);
        let mut w = RespWriter::new(reply.reply(), proto);
        match resolve(shared, ns, key, hash, promote, seat, LeftBy::Extent).await? {
            Resolved::Ram(inline) => {
                let addr = inline.addr();
                let ks = shared.store.borrow();
                let table = ks.tiered_store(ns).expect("resolved on this table");
                w.bulk(table.record(addr).value);
            }
            Resolved::Cold { addr, image } => {
                w.bulk(value_of(&image));
                if !S::WAITS {
                    unoffered.push((hash, addr, image));
                }
            }
            Resolved::Extent { value, .. } => w.bulk(&value),
            Resolved::Miss => w.null(),
            // A failed read is never "not there" (review of 2026-08-30,
            // C2′/F-L06-04): RESP2 has no per-element error, so the
            // whole command answers typed — the partial array is
            // abandoned, exactly what GET answers for the same key.
            Resolved::Fail(message) => {
                reply.clear();
                RespWriter::new(reply.reply(), proto).error(message);
                return Ok(TierWrite::Done(reply.finish()));
            }
        }
    }
    unoffered.iter().for_each(|(hash, addr, image)| offer(shared, ns, *hash, *addr, image));
    Ok(TierWrite::Done(reply.finish()))
}

async fn exists<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    argv: &[&[u8]],
    proto: Protocol,
) -> TierWrite {
    let mut count = 0i64;
    for key in &argv[1..] {
        let hash = shared.hasher.hash(key);
        match locate(shared, ns, key, hash, PromoteOnCold::Read).await {
            Located::Ram(_) | Located::Cold { .. } | Located::Reference { .. } => count += 1,
            Located::Miss => {}
            // Unreadable ≠ absent (C2′/F-L06-04): EXISTS is exactly what
            // a cache-fill path uses to decide whether to overwrite, so
            // a partial count under a failed read would license
            // overwriting live data. Typed, whole-command, like GET.
            Located::Fail(message) => return done_error(shared, proto, message),
        }
    }
    let mut reply = OpenReply::new(shared.take_reply_buf());
    RespWriter::new(reply.reply(), proto).int(count);
    TierWrite::Done(reply.finish())
}

async fn strlen<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    key: &[u8],
    proto: Protocol,
) -> TierWrite {
    let hash = shared.hasher.hash(key);
    let mut reply = OpenReply::new(shared.take_reply_buf());
    let mut w = RespWriter::new(reply.reply(), proto);
    match locate(shared, ns, key, hash, PromoteOnCold::Read).await {
        Located::Miss => w.int(0),
        Located::Ram(inline) => {
            let addr = inline.addr();
            let ks = shared.store.borrow();
            let table = ks.tiered_store(ns).expect("resolved on this table");
            w.int(table.record(addr).value.len() as i64);
        }
        Located::Cold { image, .. } => w.int(value_of(&image).len() as i64),
        // The reference holds the value's length: no extent is read for it.
        Located::Reference { ext, .. } => w.int(ext.len.cast_signed()),
        Located::Fail(message) => w.error(message),
    }
    TierWrite::Done(reply.finish())
}

async fn type_cmd<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    key: &[u8],
    proto: Protocol,
) -> TierWrite {
    let hash = shared.hasher.hash(key);
    let mut reply = OpenReply::new(shared.take_reply_buf());
    let mut w = RespWriter::new(reply.reply(), proto);
    match locate(shared, ns, key, hash, PromoteOnCold::Read).await {
        Located::Ram(_) | Located::Cold { .. } | Located::Reference { .. } => w.simple("string"),
        Located::Miss => w.simple("none"),
        Located::Fail(message) => w.error(message),
    }
    TierWrite::Done(reply.finish())
}

async fn ttl<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    key: &[u8],
    proto: Protocol,
) -> TierWrite {
    let hash = shared.hasher.hash(key);
    let mut reply = OpenReply::new(shared.take_reply_buf());
    let mut w = RespWriter::new(reply.reply(), proto);
    match locate(shared, ns, key, hash, PromoteOnCold::Read).await {
        // No expiry on tiered namespaces in M4: live keys never expire.
        Located::Ram(_) | Located::Cold { .. } | Located::Reference { .. } => w.int(-1),
        Located::Miss => w.int(-2),
        Located::Fail(message) => w.error(message),
    }
    TierWrite::Done(reply.finish())
}

async fn getrange<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static, S: Seat>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    argv: &[&[u8]],
    proto: Protocol,
    seat: S,
) -> Result<TierWrite, S::Leave> {
    let (Some(start), Some(end)) = (parse_i64(argv.arg(2)), parse_i64(argv.arg(3))) else {
        return Ok(done_error(shared, proto, "ERR value is not an integer or out of range"));
    };
    let key = argv.arg(1);
    let hash = shared.hasher.hash(key);
    let resolved = resolve(shared, ns, key, hash, PromoteOnCold::Read, seat, LeftBy::Extent);
    let resolved = resolved.await?;
    let mut reply = OpenReply::new(shared.take_reply_buf());
    let mut w = RespWriter::new(reply.reply(), proto);
    let slice_of = |value: &[u8], w: &mut RespWriter<'_>| {
        let len = value.len() as i64;
        let from = if start < 0 { (len + start).max(0) } else { start.min(len) };
        let to = if end < 0 { len + end } else { end.min(len - 1) };
        if from > to || len == 0 {
            w.bulk(b"");
        } else {
            w.bulk(&value[from as usize..=(to as usize)]);
        }
    };
    match resolved {
        Resolved::Miss => w.bulk(b""),
        Resolved::Ram(inline) => {
            let addr = inline.addr();
            let ks = shared.store.borrow();
            let table = ks.tiered_store(ns).expect("resolved on this table");
            slice_of(table.record(addr).value, &mut w);
        }
        Resolved::Cold { image, .. } => slice_of(value_of(&image), &mut w),
        Resolved::Extent { value, .. } => slice_of(&value, &mut w),
        Resolved::Fail(message) => w.error(message),
    }
    Ok(TierWrite::Done(reply.finish()))
}

async fn scan<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    argv: &[&[u8]],
    proto: Protocol,
) -> TierWrite {
    let Some(cursor) = crate::exec::parse_cursor(argv.arg(1)) else {
        return done_error(shared, proto, "ERR invalid cursor");
    };
    let mut count = 10usize;
    let mut i = 2;
    // The numbered-db grammar (`exec::scan`): an option without its value
    // is a syntax error (a lone trailing `COUNT` used to pass); the count
    // is bounded at 10 000 slots per call (the slice's allocation).
    while i < argv.len() {
        let opt = argv.arg(i);
        if opt.eq_ignore_ascii_case(b"COUNT") && i + 1 < argv.len() {
            match parse_i64(argv.arg(i + 1)) {
                Some(n) if n >= 1 => count = usize::try_from(n).unwrap_or(usize::MAX).min(10_000),
                Some(_) => return done_error(shared, proto, "ERR syntax error"),
                None => {
                    return done_error(
                        shared,
                        proto,
                        "ERR value is not an integer or out of range",
                    );
                }
            }
            i += 2;
        } else if (opt.eq_ignore_ascii_case(b"MATCH") || opt.eq_ignore_ascii_case(b"TYPE"))
            && i + 1 < argv.len()
        {
            // MATCH/TYPE filters are not wired on tiered namespaces yet.
            return done_error(shared, proto, ERR_UNSUPPORTED);
        } else {
            return done_error(shared, proto, "ERR syntax error");
        }
    }
    // Slice the index inside one borrow; resolve cold keys after.
    let (next, slots): (u64, Vec<(u64, LogicalAddr)>) = {
        let ks = shared.store.borrow();
        let Some(table) = ks.tiered_store(ns) else {
            return done_error(shared, proto, "ERR the selected namespace was dropped");
        };
        let mut slots = Vec::with_capacity(count);
        let next = table.scan_slots(cursor, count, |hash, addr| slots.push((hash, addr)));
        (next, slots)
    };
    // Cold slots are named a **chunk** at a time (review of 2026-08-30,
    // F-L17-13 — L3): every intent of a chunk is in the cold FIFO before
    // the page suspends, which is ADR-0055 D1's premise — the drain
    // merges neighbouring windows (D4) and the device runs at queue depth
    // (D2) instead of one round trip and one reactor iteration per key.
    // The chunk is the engine's QD cap: the most the device takes at
    // once, and the most one page holds before it yields to other
    // connections. Naming a cold key is what a beyond-RAM enumeration
    // inherently costs (SCAN allows duplicates/races; the decoded key is
    // authoritative). A typed read failure fails the whole page — the
    // client retries its cursor — never a silently shorter page with an
    // advanced cursor (C2; the DBSIZE drain's rule).
    #[cfg(not(inf_canary_scan_chunk_of_one))]
    let chunk = {
        let tier = shared.tier.borrow();
        tier.as_ref().and_then(|t| t.cold.as_ref()).map_or(1, inf_runtime::ColdReads::qd_cap).max(1)
    };
    // Canary: a chunk of one, so the page awaits each cold key before it
    // names the next, one device read a driver entry.
    #[cfg(inf_canary_scan_chunk_of_one)]
    let chunk = 1;
    let fail = |shared: &Rc<Shared<O, F>>, message: &'static str| {
        if let Some(table) = shared.store.borrow_mut().tiered_store_mut(ns) {
            table.note_cold_read_error();
        }
        done_error(shared, proto, message)
    };
    let mut keys: Vec<Vec<u8>> = Vec::with_capacity(slots.len());
    let mut plans: Vec<ColdPlan> = Vec::with_capacity(chunk);
    let mut at = 0usize;
    while at < slots.len() {
        // Pass 1: RAM keys inline; cold intents enqueued, one chunk.
        while at < slots.len() && plans.len() < chunk {
            let (hash, addr) = slots[at];
            let ram_key = {
                let ks = shared.store.borrow();
                let Some(table) = ks.tiered_store(ns) else {
                    return done_error(shared, proto, "ERR the selected namespace was dropped");
                };
                match table.space().resolve(addr) {
                    inf_store::AddrClass::Cold => None,
                    inf_store::AddrClass::Mutable | inf_store::AddrClass::ReadOnly => {
                        Some(table.record(addr).key.to_vec())
                    }
                }
            };
            match ram_key {
                Some(key) => keys.push(key),
                None => match plan_key_fetch(shared, ns, hash, addr) {
                    Ok(KeyFetch::Planned(plan)) => plans.push(plan),
                    Ok(KeyFetch::Skip) => {}
                    // A full FIFO with intents of ours queued: drain them
                    // (their completions free the queue), then retry this
                    // slot. With nothing queued the page is refused typed,
                    // as before.
                    Ok(KeyFetch::Busy) if !plans.is_empty() => break,
                    Ok(KeyFetch::Busy) => return fail(shared, ERR_COLD_BUSY),
                    Err(message) => return fail(shared, message),
                },
            }
            at += 1;
        }
        // Pass 2: await in enqueue order — the awaited intent is never
        // behind another of ours in the FIFO, so a dry pool cannot wait
        // on a completion this page holds unpolled.
        for plan in plans.drain(..) {
            match decode_key(plan).await {
                Ok(Some(key)) => keys.push(key),
                Ok(None) => {}
                Err(message) => return fail(shared, message),
            }
        }
    }
    let mut reply = OpenReply::new(shared.take_reply_buf());
    let mut w = RespWriter::new(reply.reply(), proto);
    w.array_header(2);
    w.bulk(next.to_string().as_bytes());
    w.array_header(keys.len());
    for key in &keys {
        w.bulk(key);
    }
    TierWrite::Done(reply.finish())
}

/// `DBSIZE` on a tiered namespace (ADR-0093 A3): exact under open
/// shadow tickets. `len()` is `index − open tickets`, which is a fact
/// only once every open ticket is verified same-key — so the command
/// first **drains** the unverified tickets: it raises the admission
/// fence (no new ticket while a drain runs, so the set only shrinks),
/// reads each unverified twin Foreground and verifies it (same key ⇒
/// verified, the `− 1` is right; collision ⇒ the ticket ends and the
/// slot counts as the other key it is), then answers. A twin that
/// cannot be read is a typed error — never an inexact integer.
/// Bounded by the ticket cap; no borrow is held across an await.
async fn dbsize<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    proto: Protocol,
) -> TierWrite {
    match dbsize_count(shared, ns, proto).await {
        Ok(len) => {
            let mut reply = OpenReply::new(shared.take_reply_buf());
            RespWriter::new(reply.reply(), proto).int(len as i64);
            TierWrite::Done(reply.finish())
        }
        Err(reply) => TierWrite::Done(reply),
    }
}

/// This cell's exact count for the tiered namespace — the [`dbsize`]
/// drain without the rendering, so a scattered `DBSIZE` (a
/// namespace-bound connection on a multi-cell node — the plane's
/// `Counted` shape) can sum typed contributions. `Err` is the typed
/// error reply, never a partial integer.
pub(super) async fn dbsize_count<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    proto: Protocol,
) -> Result<u64, OwnedReply> {
    let snapshot = |shared: &Rc<Shared<O, F>>| -> Option<Vec<inf_store::ShadowTicket>> {
        let ks = shared.store.borrow();
        let table = ks.tiered_store(ns)?;
        Some(if table.shadow_unverified() == 0 {
            Vec::new()
        } else {
            table.shadow_unverified_tickets()
        })
    };
    let Some(pending) = snapshot(shared) else {
        return Err(error_bytes(shared, proto, "ERR the selected namespace was dropped"));
    };
    if !pending.is_empty() {
        // The fence brackets the drain — one raise, one lower, whatever
        // the drain answers (F-L13-09, review of 2026-08-30: three return
        // paths each lowered it). The await inside cannot strand a raised
        // fence: `CellExecutor` runs every task to completion (no
        // cancellation API), so a suspended drain always resumes here.
        let fence = |raise: bool| {
            if let Some(table) = shared.store.borrow_mut().tiered_store_mut(ns) {
                table.shadow_fence(raise);
            }
        };
        fence(true);
        let drained = drain_shadow_tickets(shared, ns, proto, pending, snapshot).await;
        fence(false);
        drained?;
    }
    let mut ks = shared.store.borrow_mut();
    match ks.tiered_store_mut(ns) {
        Some(table) => {
            if table.shadow_unverified() > 0 {
                // Unreachable under the fence unless a read raced a
                // retarget twice; say so rather than guess.
                return Err(error_bytes(
                    shared,
                    proto,
                    "ERR DBSIZE: shadow tickets still unverified after the drain",
                ));
            }
            Ok(table.len() as u64)
        }
        None => Ok(0),
    }
}

/// The fenced part of [`dbsize_count`]: verifies every open ticket by
/// its cold twin. Two passes at most: the fence stops new tickets, and a
/// ticket that moved under a concurrent overwrite is still verified by
/// its cold address — a second snapshot only catches a read the first
/// pass could not complete. `Err` is the typed reply; the caller lowers
/// the fence on every outcome.
async fn drain_shadow_tickets<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    proto: Protocol,
    mut pending: Vec<inf_store::ShadowTicket>,
    snapshot: impl Fn(&Rc<Shared<O, F>>) -> Option<Vec<inf_store::ShadowTicket>>,
) -> Result<(), OwnedReply> {
    for _pass in 0..2 {
        if pending.is_empty() {
            break;
        }
        for ticket in pending.drain(..) {
            let image =
                read_cold_record(shared, ns, ticket.cold, inf_runtime::ReadClass::Foreground).await;
            let mut ks = shared.store.borrow_mut();
            let Some(table) = ks.tiered_store_mut(ns) else {
                return Err(error_bytes(shared, proto, "ERR the selected namespace was dropped"));
            };
            match image {
                Ok(image) => {
                    table.note_shadow_dbsize_read();
                    let _ = table.verify_shadow(ticket.hash, ticket.cold, &image);
                }
                Err(cause) => {
                    table.shadow_read_failed(ticket.cold);
                    let addr = ticket.cold.to_raw();
                    let mut reply = OpenReply::new(shared.take_reply_buf());
                    RespWriter::new(reply.reply(), proto).error(&format!(
                        "ERR DBSIZE: shadow twin at {addr} unreadable ({cause}) — ADR-0093 A3"
                    ));
                    return Err(reply.finish());
                }
            }
        }
        pending = snapshot(shared).unwrap_or_default();
    }
    Ok(())
}

/// A cold slot's key fetch, planned (SCAN key resolution).
enum KeyFetch {
    /// Enqueued; [`decode_key`] awaits and names the key.
    Planned(ColdPlan),
    /// The slot was displaced *and* re-indexed mid-scan (the SCAN
    /// contract's mutation case) — nothing to name.
    Skip,
    /// The cold FIFO refused the intent (`overflow_cap`, or the C2′ fault
    /// point) — the caller decides between draining and refusing.
    Busy,
}

/// Plans and enqueues the read that names the key at a cold slot. The
/// window is the frames covering the record's first
/// [`TieredTable::KEY_PREFIX_LEN`] bytes (header + TTL + the longest key
/// — `TieredTable::key_from_prefix`'s bound): one or two frames, so a
/// page's neighbouring windows merge at the drain instead of each
/// costing the pool buffer. `Err` is a typed cold-read failure the caller
/// must surface. The review of 2026-08-30 (C2, F-L07-05) found the
/// previous whole-record demand here silently omitted every cold value
/// past one window — and every read failure — while the cursor advanced.
fn plan_key_fetch<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    hash: u64,
    addr: LogicalAddr,
) -> Result<KeyFetch, &'static str> {
    let tier = shared.tier.borrow();
    let Some(t) = tier.as_ref().and_then(|t| t.ns(ns)) else {
        return Err(ERR_NS_DROPPED);
    };
    let Some(cold) = tier.as_ref().and_then(|t| t.cold.clone()) else {
        return Err(ERR_COLD_IO);
    };
    match t.plan_cold_prefix(addr, TieredTable::KEY_PREFIX_LEN) {
        Some((fd, key, offset, frames, skip)) => {
            let bytes = frames as usize * inf_log::TIER_FRAME_BYTES;
            // Same-clock stamp as `on_completion` (the `cold_read_p99_us` pair).
            let now_us = shared.now.get().as_micros();
            // The BUSY leg's fault point (review of 2026-08-30, C2′):
            // a saturated queue fails the SCAN page typed.
            if inf_foundation::fault::fire(crate::fault::COLD_ENQUEUE_FULL) {
                return Ok(KeyFetch::Busy);
            }
            let offset = unaddressable_plant(offset);
            match cold.enqueue(fd, key, offset, bytes, inf_runtime::ReadClass::Foreground, now_us) {
                Ok(wait) => Ok(KeyFetch::Planned(ColdPlan { wait, frames, skip })),
                Err(ColdRefused::QueueFull) => Ok(KeyFetch::Busy),
                // Permanent (ADR-0167 D3): the page fails typed, never BUSY.
                Err(ColdRefused::Unrepresentable(_)) => Err(ERR_COLD_IO),
                Err(ColdRefused::IdentityExhausted) => Err(ERR_COLD_IDENTITY),
            }
        }
        None => {
            // Outside every catalogued file: either the slot was displaced
            // and its file retired mid-scan (the index has moved on — a
            // legal mutation skip) or the index still names the pair (an
            // index/catalog inconsistency — say so, never drop the key).
            drop(tier);
            let ks = shared.store.borrow();
            let still = ks.tiered_store(ns).is_some_and(|t| t.contains_pair(hash, addr));
            if still { Err(ERR_COLD_IO) } else { Ok(KeyFetch::Skip) }
        }
    }
}

/// Awaits a planned key fetch and names the key. `Ok(None)` never
/// happens for a window planned by [`plan_key_fetch`] (it always covers
/// the key) and is refused typed if it does.
async fn decode_key(plan: ColdPlan) -> Result<Option<Vec<u8>>, &'static str> {
    let done = plan.wait.await;
    if done.outcome().is_err() {
        return Err(ERR_COLD_IO);
    }
    let key = done.bytes(|window| {
        let mut head = Vec::new();
        inf_log::tier_extract(window, plan.skip, TieredTable::RECORD_HEADER_LEN, &mut head).ok()?;
        let total = TieredTable::record_len_from_header(&head);
        let window_data = plan.frames as usize * inf_log::TIER_FRAME_DATA - plan.skip;
        let take = total.min(window_data);
        let mut prefix = Vec::new();
        inf_log::tier_extract(window, plan.skip, take, &mut prefix).ok()?;
        TieredTable::key_from_prefix(&prefix).map(<[u8]>::to_vec)
    });
    match key {
        Some(key) => Ok(Some(key)),
        None => {
            debug_assert!(false, "a key-prefix window always covers the record key");
            Err(ERR_COLD_IO)
        }
    }
}

/// Fetches a blob-resident value from its extent (M4-S26 wiring the
/// M4-S17 read path): chunked `ColdReads` windows against the extent's
/// creation-mode fd — the reader owns the handle across the awaits, so
/// a concurrent reclaim's unlink cannot invalidate the reads (POSIX
/// keeps the inode; the S08 cancellation test's contract). Pins ride a
/// synthetic high-bit file number under the namespace's lifetime, so extent
/// reads never alias a tier file's retirement gate. A failed fetch answers
/// its reply line: the blob read's, or the spent identity space's.
async fn fetch_extent<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    ext: inf_store::ExtentRef,
    _: MayWait,
) -> Result<Vec<u8>, &'static str> {
    shared.node.blob_extents_read.set(shared.node.blob_extents_read.get() + 1);
    debug_assert_eq!(ext.offset, 0, "v1 extent references start at 0");
    // The hold lives as long as the reader: a drop meanwhile holds the
    // namespace's owner (ADR-0148 D3).
    let (reader, _hold) = {
        let tier = shared.tier.borrow();
        let tier = tier.as_ref().ok_or(ERR_BLOB_READ)?;
        tier.open_extent_reader(ns, ext.extent_id).map_err(|_| ERR_BLOB_READ)?
    };
    let fd = reader.raw_fd().ok_or(ERR_BLOB_READ)?;
    let total_frames = ext.len.div_ceil(inf_log::TIER_FRAME_DATA as u64);
    let window_frames_cap = (crate::tier_cell::COLD_POOL_BUF / inf_log::TIER_FRAME_BYTES) as u64;
    let mut out: Vec<u8> = Vec::with_capacity(ext.len as usize);
    while (out.len() as u64) < ext.len {
        let offset = out.len() as u64;
        let remaining = (ext.len - offset) as usize;
        let (first, _, skip) = inf_log::tier_frame_span(offset, remaining);
        let frames = window_frames_cap.min(total_frames - first);
        let wait = {
            let tier = shared.tier.borrow();
            let cold = tier.as_ref().and_then(|t| t.cold.clone()).ok_or(ERR_BLOB_READ)?;
            // Named a window, not held across the await: a word here is a
            // word in every connection's task slot.
            let extent = 0x8000_0000 | (ext.extent_id as u32 & 0x7FFF_FFFF);
            let key = crate::tier_cell::pin_key(ns, extent);
            // Same-clock stamp as `on_completion` (the `cold_read_p99_us`
            // pair).
            let asked = cold.enqueue(
                fd,
                key,
                inf_log::blob::extent_frame_offset(first),
                frames as usize * inf_log::TIER_FRAME_BYTES,
                inf_runtime::ReadClass::Foreground,
                shared.now.get().as_micros(),
            );
            // A temporary or a request's refusal ends the fetch, which the
            // resolver answers `ERR_BLOB_READ` (ADR-0167 D3's callers table);
            // the spent identity space answers its own line (ADR-0181 R4).
            match asked {
                Ok(wait) => wait,
                Err(ColdRefused::QueueFull | ColdRefused::Unrepresentable(_)) => {
                    return Err(ERR_BLOB_READ);
                }
                Err(ColdRefused::IdentityExhausted) => return Err(ERR_COLD_IDENTITY),
            }
        };
        let done = wait.await;
        done.outcome().map_err(|_| ERR_BLOB_READ)?;
        // Extract into a scratch and extend — `tier_extract` REPLACES its
        // output's contents, so handing it the accumulator erased every
        // previously assembled window and this loop never terminated for
        // any extent needing more than one window (> 16,368 data bytes):
        // an unbounded foreground read spin with the connection's pump
        // held (review of 2026-09-01, N1 — found by the Group 0 widened
        // DST value generator; the sim livelocked on every seed).
        let ok = done.bytes(|window| {
            let take = remaining.min(frames as usize * inf_log::TIER_FRAME_DATA - skip);
            let mut piece = Vec::new();
            inf_log::tier_extract(window, skip, take, &mut piece)
                .is_ok()
                .then(|| out.extend_from_slice(&piece))
                .is_some()
        });
        drop(done);
        if !ok {
            return Err(ERR_BLOB_READ);
        }
    }
    // The fd stayed open across every read. Canary: it stays open after them.
    #[cfg(not(inf_canary_lane_keeps_extent_open))]
    drop(reader);
    #[cfg(inf_canary_lane_keeps_extent_open)]
    core::mem::forget(reader);
    Ok(out)
}

// ---- small helpers ----

fn int_write_reply<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static, L>(
    shared: &Rc<Shared<O, F>>,
    proto: Protocol,
    outcome: Result<(u64, Option<Vec<u8>>), Ended<L>>,
    int_of: impl FnOnce(Option<&[u8]>) -> i64,
) -> Result<TierWrite, L> {
    match outcome {
        Ok((seq, old_value)) => {
            let mut reply = OpenReply::new(shared.take_reply_buf());
            RespWriter::new(reply.reply(), proto).int(int_of(old_value.as_deref()));
            Ok(TierWrite::Staged { reply: reply.finish(), seq })
        }
        Err(end) => ended(end),
    }
}

/// Redis `string2ll` (`exec::parse_i64`): the numbered-db rule, so a
/// tiered namespace refuses `+5`, `007` and `-0` exactly as Redis does.
fn parse_i64(bytes: &[u8]) -> Option<i64> {
    crate::exec::parse_i64(bytes).ok()
}

/// The namespace's declared value cap (`BLOB-MAX`) — the bound every
/// grown post-image (`APPEND`, `SETRANGE`) is checked against before a
/// byte of it is built (F-L13-04).
fn blob_max(
    shared: &Rc<Shared<impl PlaneObserver + 'static, impl SegmentFs + Clone + 'static>>,
    ns: NsId,
) -> Option<u64> {
    let ks = shared.store.borrow();
    Some(ks.tiered_store(ns)?.blob_config().max_bytes)
}

/// INCRBYFLOAT rendering on a tiered namespace: 17 decimal places with
/// trailing zeros trimmed, never scientific notation. It differs from the
/// memory namespace's and Redis's rendering (`10.5 + 0.1` prints
/// `10.59999999999999964`, not `10.6`).
fn format_float(f: f64) -> Vec<u8> {
    let mut text = format!("{f:.17}");
    if text.contains('.') {
        while text.ends_with('0') {
            text.pop();
        }
        if text.ends_with('.') {
            text.pop();
        }
    }
    text.into_bytes()
}

#[cfg(test)]
mod twin_scratch_tests {
    use super::*;

    fn addr(i: u64) -> LogicalAddr {
        LogicalAddr::from_raw(i * 4096).expect("fits")
    }

    /// The scratch holds `DISPLACE_REGISTER_CAP - 1` twins and refuses
    /// the next (A13); `retain` compacts in place, in order.
    #[test]
    fn the_twin_scratch_is_bounded_by_the_register_and_retains_in_order() {
        let mut twins = TwinScratch::default();
        for i in 1..=TWIN_SCRATCH_CAP as u64 {
            assert!(twins.push(addr(i), i as usize), "slot {i} fits");
        }
        assert!(!twins.push(addr(99), 1), "one past the register refuses");
        assert_eq!(twins.len, TWIN_SCRATCH_CAP);
        assert!(twins.contains(addr(1)) && !twins.contains(addr(99)));
        twins.retain(|twin| twin != addr(2));
        assert_eq!(
            twins.iter().collect::<Vec<_>>(),
            (1..=TWIN_SCRATCH_CAP as u64)
                .filter(|i| *i != 2)
                .map(|i| (addr(i), i as usize))
                .collect::<Vec<_>>()
        );
        assert!(twins.push(addr(5), 5), "the freed slot is reusable");
        assert_eq!(std::mem::size_of::<TwinScratch>(), 24 * TWIN_SCRATCH_CAP + 8, "stack-only");
    }
}
