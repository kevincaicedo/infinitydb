//! The tiered write side: the write funnel (admission gate, displacement
//! staging, shadow-slot writes, blob writes, the tail-stall park) and the
//! string-family write commands that enter through it.

use super::*;
use crate::durable::{Arrival, ExtentTurn};
use inf_log::ExtentRegistration;
use inf_log::blob::LifeExtentId;

// ---- the write funnel ----

/// The log's answer to a tiered writer's whole worst case: the one admission
/// every tiered stager asks (ADR-0221 D3).
fn tiered_admission<F: SegmentFs>(cell: &DurableCell<F>, bytes: usize) -> LogAdmission {
    match cell.admit(bytes) {
        // Canary: the tiered arms stage on past the exhaustion.
        LogAdmission::NoSpace if cfg!(inf_canary_log_writer_ignores_space) => LogAdmission::Fits,
        // Canary: a write above an empty ring parks on its drain.
        LogAdmission::Oversized if cfg!(inf_canary_log_oversized_parks) => LogAdmission::Full,
        admission @ (LogAdmission::Oversized
        | LogAdmission::Full
        | LogAdmission::NoSpace
        | LogAdmission::Fits) => admission,
    }
}

/// What the log's answer blocks of a tiered write: nothing, a park on a
/// frame's release, or the refusal.
fn unblocked<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    admission: LogAdmission,
    proto: Protocol,
) -> Result<(), WriteBlock> {
    match shared.settle_admission(admission) {
        DurableAdmission::Admit => Ok(()),
        DurableAdmission::Park => Err(WriteBlock::StagingFull),
        DurableAdmission::Refuse(line) => Err(WriteBlock::Reply(error_bytes(shared, proto, line))),
    }
}

/// The most a write of `value` at `key` stages: its record, the 24-byte
/// reference for a blob and never the value's bytes, behind the most markers
/// one displacement takes.
fn staged_worst(ns: NsId, key: &[u8], value: &[u8], blob: bool) -> usize {
    let record = if blob {
        MutationEffect::StringSetExtent {
            ns,
            key,
            extent_id: LifeExtentId::LAST,
            offset: 0,
            len: u64::MAX,
        }
        .encoded_len()
    } else {
        MutationEffect::StringSet { ns, key, value }.encoded_len()
    };
    let marker = MutationEffect::ColdDisplace { ns, old_addr: (1u64 << 48) - 1 }.encoded_len();
    4 * marker + record
}

/// Whether `value` is above the namespace's `BLOB-MAX`, which is at or above
/// its `BLOB-THRESHOLD`.
fn above_blob_max(table: &TieredTable, value: &[u8]) -> bool {
    value.len() as u64 > table.blob_config().max_bytes
}

/// One synchronous write attempt: admission → apply → take origins →
/// stage markers-then-record (ADR-0057 D4 order). Returns the staged
/// mutation seq. Apply precedes staging so a typed apply failure stages
/// nothing; staging is infallible after the admission (no await between).
/// `turn` is the writer's place in the extent-seal window's order, which a
/// blob write reserves with and spends at its publish (ADR-0163 D2). The outer
/// `Err` leaves the caller's pump with nothing changed: the value takes an
/// extent, which only a seat that may wait makes (ADR-0255 D2).
#[allow(clippy::too_many_arguments)] // one internal write funnel
fn try_write<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static, S: Seat>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    terms: Terms<S>,
    key: &[u8],
    hash: u64,
    value: &[u8],
    old: Displaced,
    guard: WriteGuard,
    proto: Protocol,
    turn: &mut Option<ExtentTurn>,
) -> Result<Result<u64, WriteBlock>, S::Leave> {
    let may_wait = match terms.threshold.takes_extent(value.len()) {
        true => Some(terms.seat.stay(LeftBy::Judged)?),
        false => None,
    };
    Ok(attempt_write(
        shared,
        ns,
        terms.class,
        key,
        hash,
        value,
        old,
        guard,
        proto,
        turn,
        (terms.threshold, may_wait),
    ))
}

/// [`try_write`] at its seat: `may_wait` is there for a value that takes an
/// extent.
#[allow(clippy::too_many_arguments)] // one internal write funnel
fn attempt_write<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    class: Option<FsyncClass>,
    key: &[u8],
    hash: u64,
    value: &[u8],
    old: Displaced,
    guard: WriteGuard,
    proto: Protocol,
    turn: &mut Option<ExtentTurn>,
    (threshold, may_wait): (BlobThreshold, Option<MayWait>),
) -> Result<u64, WriteBlock> {
    let mut ks = shared.store.borrow_mut();
    let mut durable = shared.durable.borrow_mut();
    let Some(cell) = durable.as_mut() else {
        return Err(WriteBlock::Reply(error_bytes(shared, proto, ERR_FAILED)));
    };
    if cell.failed {
        return Err(WriteBlock::Reply(error_bytes(shared, proto, ERR_FAILED)));
    }
    let Some(table) = ks.tiered_store_mut(ns) else {
        return Err(WriteBlock::Reply(error_bytes(shared, proto, ERR_NS_DROPPED)));
    };
    // The resolve suspended after it verified `old` (an extent's fetch):
    // whether that record still stands is asked in this borrow, which no
    // await separates from the apply below. The other arms returned in the
    // borrow that verified them and pay nothing.
    if guard == WriteGuard::Reverify
        && !old.is_some_and(|(addr, _, _)| table.still_at(key, hash, addr))
    {
        return Err(WriteBlock::Replan);
    }
    // Blob routing (ADR-0061 D1): the threshold is a plane decision; the
    // store refuses misrouted values typed.
    if above_blob_max(table, value) {
        return Err(WriteBlock::Reply(error_bytes(shared, proto, ERR_TOO_LARGE)));
    }
    let worst = staged_worst(ns, key, value, may_wait.is_some());
    unblocked(shared, tiered_admission(cell, worst), proto)?;
    // What is let by takes no byte, or its placement refuses it below, ahead of
    // the markers and the record (ADR-0063 D1).
    let displaced = old.map(|(addr, len, _)| (addr, len));
    if let Some(cause) = table.full_for(key, value.len(), may_wait.is_some(), displaced) {
        return Err(WriteBlock::Reply(diskfull_bytes(shared, proto, cause)));
    }
    let class = class.expect("tiered namespaces always carry a durability class");
    if let Some(may_wait) = may_wait {
        let write = BlobWrite { ns, class, key, hash, value, old, proto };
        return write_blob(shared, &write, &mut ks, cell, turn, may_wait);
    }
    let table = ks.tiered_store_mut(ns).expect("resolved above");
    let applied = match old {
        None => table.insert_under(key, value, hash, threshold),
        Some(old) => table.update_under(key, value, hash, old, threshold),
    };
    let new_addr = match applied {
        Ok(addr) => addr,
        Err(err) => {
            return Err(write_block_of(
                shared,
                table,
                key,
                StallProbe::Inline(value, threshold),
                err,
                proto,
            ));
        }
    };
    // A rewrite in place displaces no slot, and replay's key-verified upsert
    // covers it again. But while this table's walk is ahead of a begin marker,
    // the record may be sealed before it, and the image then names the address
    // by reference (ADR-0260 D10). Canaries: such a rewrite stages no marker,
    // and a record that moved none of the place it left.
    let moved =
        !cfg!(inf_canary_moved_drops_marker) && old.is_none_or(|(addr, _, _)| addr != new_addr);
    let own = moved
        || !cfg!(inf_canary_rewrite_drops_marker) && cell.ckpt.walk_ahead(table.walk_ckpt_id());
    stage_displacements(cell, table, ns, hash, old, class, own);
    Ok(cell.stage_tiered(table, &MutationEffect::StringSet { ns, key, value }, class))
}

/// Stages the ADR-0059 D9 origin markers + the ADR-0057 D4 current-
/// address marker, in that order, ahead of the mutation record.
///
/// `own = false` drops the current-address marker: a rewrite in place that no
/// checkpoint can come to name by reference (ADR-0260 D10), so replay's rule-2
/// upsert resolves it by key (imaged or WAL-born in RAM; the one unlogged
/// path — compaction relocation — is exactly what the origin markers repair,
/// so those stage unconditionally).
fn stage_displacements<F: SegmentFs>(
    cell: &mut DurableCell<F>,
    table: &mut TieredTable,
    ns: NsId,
    hash: u64,
    old: Displaced,
    class: FsyncClass,
    own: bool,
) {
    if let Some((addr, _, _)) = old {
        for (origin_addr, _stamp) in table.take_displacement_origins(hash, addr) {
            let marker = MutationEffect::ColdDisplace { ns, old_addr: origin_addr };
            let _ = cell.stage_tiered(table, &marker, class);
        }
        if own {
            let marker = MutationEffect::ColdDisplace { ns, old_addr: addr.to_raw() };
            let _ = cell.stage_tiered(table, &marker, class);
        }
    }
}

/// One shadow-write attempt's outcome (M4.5-S37).
enum ShadowAttempt {
    /// The record is appended, the ticket registered, the SET staged.
    Staged(u64),
    /// Admitted in principle, blocked at the plane's gates — park/reply
    /// exactly as the synchronous path would.
    Blocked(WriteBlock),
    /// Not the shadow shape (RAM hit, no exact candidate needing one,
    /// a store-side refusal, the knob off): the synchronous resolve.
    Ineligible,
}

/// The shadow write (ADR-0093 D2): inside one borrow, the exact-hash
/// probe, every admission check in order, then insert + register +
/// stage — or a counted refusal and the synchronous path. Never a
/// cold read, never a `ColdDisplace`.
fn try_shadow_write<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static, S: Seat>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    terms: Terms<S>,
    key: &[u8],
    hash: u64,
    value: &[u8],
    proto: Protocol,
) -> ShadowAttempt {
    let Terms { class, threshold, .. } = terms;
    let mut ks = shared.store.borrow_mut();
    let Some(table) = ks.tiered_store_mut(ns) else { return ShadowAttempt::Ineligible };
    if !table.shadow_enabled() {
        return ShadowAttempt::Ineligible;
    }
    // Inline values only (D1): the extent path keeps its markers.
    if threshold.takes_extent(value.len()) {
        return ShadowAttempt::Ineligible;
    }
    let cold = match table.shadow_probe(key, hash) {
        inf_store::ShadowProbe::One(cold) => Some(cold),
        // No exact-hash cold slot: `lookup`'s candidate was another key
        // (64-bit evidence — the sidecar, not the fingerprint); the
        // insert is correct without a read and without a ticket.
        inf_store::ShadowProbe::NoCandidate => None,
        inf_store::ShadowProbe::Many => {
            table.note_shadow_multi();
            return ShadowAttempt::Ineligible;
        }
        // The one exact candidate already carries a ticket (ADR-0093 A2:
        // a second key colliding with a ticketed slot): the synchronous
        // path's read tells the keys apart; one cold address, one ticket.
        inf_store::ShadowProbe::Ticketed(_) => {
            table.note_shadow_ticketed();
            return ShadowAttempt::Ineligible;
        }
        // An absent key or a RAM hit: the ordinary paths, byte-for-byte.
        inf_store::ShadowProbe::Miss | inf_store::ShadowProbe::RamHit(_) => {
            return ShadowAttempt::Ineligible;
        }
    };
    // The pinned-suffix arithmetic wants the RAM record's size (header
    // + key + value — the TTL-less string layout); the admission below
    // wants the WAL record's.
    let record_len = TieredTable::RECORD_HEADER_LEN + key.len() + value.len();
    if let Some(cold) = cold
        && table.shadow_admit(hash, cold, record_len).is_err()
    {
        return ShadowAttempt::Ineligible;
    }
    // Its key may be held, so the budget is asked as for a new one; refused, the
    // read tells which it is, and that write asks again, counted and remembered
    // as what it is (ADR-0266 D1). The planted canary answers here, and a cold
    // key is refused beside the room that the rewrites have.
    if table.budget_refuses_add(record_len) && !cfg!(inf_canary_shadow_refused_unread) {
        return ShadowAttempt::Ineligible;
    }
    let encoded_len = MutationEffect::StringSet { ns, key, value }.encoded_len();
    let mut durable = shared.durable.borrow_mut();
    let Some(cell) = durable.as_mut() else {
        return ShadowAttempt::Blocked(WriteBlock::Reply(error_bytes(shared, proto, ERR_FAILED)));
    };
    if cell.failed {
        return ShadowAttempt::Blocked(WriteBlock::Reply(error_bytes(shared, proto, ERR_FAILED)));
    }
    // Staging (D2 step 7): the record alone — no markers are staged.
    if let Err(block) = unblocked(shared, tiered_admission(cell, encoded_len), proto) {
        if matches!(block, WriteBlock::StagingFull) {
            shared.node.shadow_fallback_staging.set(shared.node.shadow_fallback_staging.get() + 1);
        }
        return ShadowAttempt::Blocked(block);
    }
    let class = class.expect("tiered namespaces always carry a durability class");
    let new_addr = match table.insert_under(key, value, hash, threshold) {
        Ok(addr) => addr,
        Err(err) => {
            return ShadowAttempt::Blocked(write_block_of(
                shared,
                table,
                key,
                StallProbe::Inline(value, threshold),
                err,
                proto,
            ));
        }
    };
    match cold {
        Some(cold) => table.register_shadow(hash, cold, new_addr),
        None => table.note_shadow_exact_miss_insert(),
    }
    let seq = cell.stage_tiered(table, &MutationEffect::StringSet { ns, key, value }, class);
    ShadowAttempt::Staged(seq)
}

/// Reads one whole cold record at `addr` — header window first, the
/// exact remainder after (the S08 two-round contract) — through
/// `ColdReads` in `class`, with no index involvement: the caller
/// re-validates whatever the bytes are for (ADR-0093 D4). `Err` names
/// the typed failure (I/O, CRC, the address outside every catalogued
/// file, the queue saturated).
pub(in crate::plane) async fn read_cold_record<
    O: PlaneObserver + 'static,
    F: SegmentFs + Clone + 'static,
>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    addr: LogicalAddr,
    class: inf_runtime::ReadClass,
) -> Result<Vec<u8>, &'static str> {
    // The deterministic stand-in for a device error on a twin read
    // (M2-S16 fault point; the DST arms it around a `DBSIZE` drain).
    if inf_foundation::fault::fire(crate::fault::SHADOW_TWIN_READ_FAIL) {
        return Err("injected twin read failure (fault point shadow_twin_read_fail)");
    }
    let mut image: Vec<u8> = Vec::new();
    // 0 = unknown until the header decodes.
    let mut total: usize = 0;
    loop {
        let want = if total == 0 { TieredTable::RECORD_HEADER_LEN } else { total - image.len() };
        let at = addr.to_raw() + image.len() as u64;
        let (wait, frames, skip) = {
            let tier = shared.tier.borrow();
            let Some(t) = tier.as_ref().and_then(|t| t.ns(ns)) else {
                return Err(ERR_NS_DROPPED);
            };
            let Some(cold) = tier.as_ref().and_then(|t| t.cold.clone()) else {
                return Err(ERR_COLD_IO);
            };
            let Some(at) = LogicalAddr::from_raw(at) else { return Err(ERR_COLD_IO) };
            let Some((fd, key, offset, frames, skip)) = t.plan_cold_read(at, want) else {
                return Err(ERR_COLD_IO); // outside every catalogued file
            };
            let bytes = frames as usize * inf_log::TIER_FRAME_BYTES;
            let now_us = shared.now.get().as_micros();
            match cold.enqueue(fd, key, offset, bytes, class, now_us) {
                Ok(wait) => (wait, frames, skip),
                Err(ColdRefused::QueueFull) => return Err(ERR_COLD_BUSY),
                // Permanent (ADR-0167 D3); a 48-bit address cannot reach it.
                Err(ColdRefused::Unrepresentable(_)) => return Err(ERR_COLD_IO),
                Err(ColdRefused::IdentityExhausted) => return Err(ERR_COLD_IDENTITY),
            }
        };
        let done = wait.await;
        if done.outcome().is_err() {
            return Err(ERR_COLD_IO);
        }
        let extracted = done.bytes(|window| {
            let window_data = frames as usize * inf_log::TIER_FRAME_DATA - skip;
            if total == 0 {
                let mut head = Vec::new();
                inf_log::tier_extract(window, skip, TieredTable::RECORD_HEADER_LEN, &mut head)
                    .ok()?;
                let len = TieredTable::record_len_from_header(&head);
                let take = len.min(window_data);
                let mut piece = Vec::with_capacity(len);
                inf_log::tier_extract(window, skip, take, &mut piece).ok()?;
                Some((len, piece))
            } else {
                let take = want.min(window_data);
                let mut piece = Vec::new();
                inf_log::tier_extract(window, skip, take, &mut piece).ok()?;
                Some((total, piece))
            }
        });
        drop(done); // custody home before any further await
        let Some((len, piece)) = extracted else { return Err(ERR_COLD_IO) };
        total = len;
        image.extend_from_slice(&piece);
        if image.len() >= total {
            image.truncate(total);
            return Ok(image);
        }
    }
}

/// Why an out-of-line write failed, typed end to end (F-L04-09): the
/// plane used to erase `ExtentWriteFailure` into `io::Error::other` and
/// then string-match for a word the message never carried.
enum BlobWriteError {
    Open(std::io::Error),
    Chunk(std::io::Error),
    Seal(inf_log::blob::ExtentWriteFailure),
}

impl BlobWriteError {
    fn is_storage_full(&self) -> bool {
        match self {
            BlobWriteError::Open(e) | BlobWriteError::Chunk(e) => inf_log::is_storage_exhausted(e),
            BlobWriteError::Seal(f) => f.is_storage_full(),
        }
    }
}

/// One blob write's operands, as the write funnel resolved them.
struct BlobWrite<'a> {
    ns: NsId,
    class: FsyncClass,
    key: &'a [u8],
    hash: u64,
    value: &'a [u8],
    old: Displaced,
    proto: Protocol,
}

/// Why a blob write's extent was not referenced, inside the window's
/// reservation: the extent is abandoned (never referenced, its id never
/// reused) and the orphan sweep reclaims its file (ADR-0061 D3).
enum ExtentRefusal {
    /// Creating, writing or sealing the extent failed.
    Write(BlobWriteError),
    /// The store refused the reference; the extent's handle closes.
    Store(inf_store::OpError),
}

/// The blob write path (M4-S17 wired by M4-S26): through the extent-seal
/// window (ADR-0163 D2), a unit reserved before any effect; inside the
/// reservation the extent's create and chunk writes (blocking, bounded by
/// the value — the ADR-0061 cost the plan accepts), `finish_deferred` and
/// the store's reference; the coverage-neutral ledger barrier and its
/// window entry published **before** the referencing record stages (D3 —
/// the done-prefix rule fences the ack behind extent durability; the
/// fdatasync op itself rides the next MAINTAIN); then the markers and the
/// `StringSetExtent` record. A full window parks the writer with nothing
/// created; a typed failure abandons the extent file to the orphan sweep —
/// the D3 quarantine rule.
fn write_blob<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    write: &BlobWrite<'_>,
    ks: &mut Keyspace,
    cell: &mut DurableCell<F>,
    turn: &mut Option<ExtentTurn>,
    may_wait: MayWait,
) -> Result<u64, WriteBlock> {
    let tier_slot = shared.tier.borrow();
    let Some(tier) = tier_slot.as_ref() else {
        return Err(WriteBlock::Reply(error_bytes(shared, write.proto, ERR_FAILED)));
    };
    // Canary: a woken writer gives its turn back and retries as an arrival.
    #[cfg(inf_canary_extent_window_wake_all)]
    drop(turn.take());
    // ADR-0163 D2: the extent-seal window paces a blob write before any
    // effect. A writer with no turn passes the arrival test or parks.
    if turn.is_none()
        && cell.extent_waiters.arrival(cell.commit.extent_window_len()) == Arrival::Park
    {
        return Err(WriteBlock::ExtentWindow(cell.extent_waiters.park(), may_wait));
    }
    let table = ks.tiered_store_mut(write.ns).expect("caller resolved the table");
    // The reference's refusals, the disk's before the tail's, are asked in the
    // step that places it, before the extent is made: refused after, each try
    // over the disk budget and each look of a writer that waits for the tail
    // would leave a whole extent to the orphan sweep.
    let displaced = write.old.map(|(addr, len, _)| (addr, len));
    if let Err(err) = table.ask_extent(write.key, write.value.len() as u64, displaced) {
        return Err(write_block_of(shared, table, write.key, StallProbe::Extent, err, write.proto));
    }
    let t = tier.ns(write.ns).expect("tiered namespace has plane state");
    let place =
        ExtentPlace { fs: tier.fs(), dir: &t.dir, cell: tier.cell_index(), mode: t.io_mode };
    // The unit is reserved before the extent id, the file and the table
    // change; the ledger entry and the window entry publish in one step.
    let registered =
        cell.commit.register_extent(shared.now.get(), || make_extent(&place, write, table));
    // ADR-0088 D1/D5 (recorded limitation 2): the extent write is
    // synchronous foreground device I/O outside the driver — metered as
    // `BlobWrite` so the budget's foreground term is complete, never
    // deferred; charged on every arm that wrote, once the window's
    // reservation has ended.
    let made = match registered {
        ExtentRegistration::Registered(ticket, made) => {
            // The ledger holds the extent's handle until this barrier is
            // synced: the namespace's drain waits for it (ADR-0148 D3).
            t.note_extent_barrier(ticket.as_u64());
            cell.extents.note_extent(t.pos());
            made
        }
        ExtentRegistration::Full => return Err(park_at_full(cell, turn, may_wait)),
        ExtentRegistration::Refused(refusal) => {
            cell.charge_foreground(inf_runtime::IoClass::BlobWrite, write.value.len() as u64, 1);
            return Err(refused_block(shared, write, table, refusal));
        }
    };
    cell.charge_foreground(inf_runtime::IoClass::BlobWrite, write.value.len() as u64, 1);
    if let Some(spent) = turn.take() {
        spent.spend();
    }
    shared.node.blob_extents_made.set(shared.node.blob_extents_made.get() + 1);
    // Extent updates are never in-place (ADR-0061 D4 — the branch is
    // structurally excluded), so the displacement marker always stages.
    stage_displacements(cell, table, write.ns, write.hash, write.old, write.class, true);
    let effect = MutationEffect::StringSetExtent {
        ns: write.ns,
        key: write.key,
        extent_id: made.id,
        offset: 0,
        len: made.sealed.data_len(),
    };
    Ok(cell.stage_tiered(table, &effect, write.class))
}

/// The extent a blob write made: the id its record logs, a life's by its
/// type (ADR-0257 D3), and the sealed file.
struct MadeExtent {
    id: LifeExtentId,
    sealed: inf_log::blob::SealedExtent,
}

/// Where a namespace's extents are made: its cell's filesystem and its
/// directory, the cell's index, its creation I/O mode.
struct ExtentPlace<'a, F> {
    fs: &'a F,
    dir: &'a std::path::Path,
    cell: u32,
    mode: inf_log::TierIoMode,
}

/// Makes one blob write's extent inside the window's reservation: a fresh
/// extent id, the file created, written and sealed with its fdatasync
/// deferred to the ledger, then the store's reference. Returns the open
/// file the ledger holds until the barrier folds, and the sealed extent.
fn make_extent<F: SegmentFs>(
    place: &ExtentPlace<'_, F>,
    write: &BlobWrite<'_>,
    table: &mut TieredTable,
) -> Result<(F::File, MadeExtent), ExtentRefusal> {
    let extent_id = table.allocate_extent_id();
    let (sealed, handle) = inf_log::blob::ExtentWriter::create(
        place.fs,
        place.dir,
        extent_id.id(),
        place.cell,
        write.ns,
        write.value.len() as u64,
        place.mode,
    )
    .map_err(BlobWriteError::Open)
    .and_then(|mut writer| {
        writer.append_chunk(write.value).map_err(BlobWriteError::Chunk)?;
        writer.finish_deferred().map_err(BlobWriteError::Seal)
    })
    .map_err(ExtentRefusal::Write)?;
    let applied = match write.old {
        None => table.insert_extent(write.key, write.hash, &sealed),
        Some((addr, len, version)) => {
            table.update_extent(write.key, write.hash, &sealed, addr, len, version)
        }
    };
    match applied {
        Ok(_) => Ok((handle, MadeExtent { id: extent_id, sealed })),
        Err(err) => {
            drop(handle);
            Err(ExtentRefusal::Store(err))
        }
    }
}

/// The window answered `Full`. An arrival parks at the queue's tail: its
/// `Full` is the window row's crossing. A turn always has a unit
/// (`len + w ≤ 16`); a refused one is counted and parks again.
fn park_at_full<F: SegmentFs>(
    cell: &mut DurableCell<F>,
    turn: &mut Option<ExtentTurn>,
    may_wait: MayWait,
) -> WriteBlock {
    let parked = match turn.take() {
        Some(held) => cell.extent_waiters.refuse_turn(held),
        None => cell.extent_waiters.park(),
    };
    WriteBlock::ExtentWindow(parked, may_wait)
}

/// The reply or park a refused extent answers. A space refusal is
/// `DISKFULL` on the blob path exactly as on the inline path; any other
/// write failure is the blob error. A store refusal is sized from the
/// 24-byte reference the store refused, never from the value.
fn refused_block<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    write: &BlobWrite<'_>,
    table: &mut TieredTable,
    refusal: ExtentRefusal,
) -> WriteBlock {
    match refusal {
        ExtentRefusal::Write(err) if err.is_storage_full() => {
            WriteBlock::Reply(diskfull_bytes(shared, write.proto, inf_store::DiskFullCause::Device))
        }
        ExtentRefusal::Write(_) => {
            WriteBlock::Reply(error_bytes(shared, write.proto, ERR_BLOB_READ))
        }
        ExtentRefusal::Store(err) => {
            write_block_of(shared, table, write.key, StallProbe::Extent, err, write.proto)
        }
    }
}

/// Maps a typed apply failure onto park-or-reply.
fn write_block_of<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    table: &mut TieredTable,
    key: &[u8],
    probe: StallProbe<'_>,
    err: inf_store::OpError,
    proto: Protocol,
) -> WriteBlock {
    match err {
        inf_store::OpError::OutOfMemory => {
            // Ring window exhausted: distinguish "flush will free this"
            // (park on the stall gate) from genuine exhaustion.
            let target = match probe {
                StallProbe::Inline(value, _) => table.write_stall_target(key, value),
                StallProbe::Extent => table.extent_stall_target(key),
            };
            if target.is_some() {
                WriteBlock::Stall
            } else {
                WriteBlock::Reply(error_bytes(shared, proto, ERR_OOM))
            }
        }
        inf_store::OpError::DiskFull(cause) => {
            WriteBlock::Reply(diskfull_bytes(shared, proto, cause))
        }
        inf_store::OpError::TooLarge => match probe {
            StallProbe::Inline(value, kept) if table.made_long(kept, key, value) => {
                WriteBlock::Long
            }
            StallProbe::Inline(..) | StallProbe::Extent => WriteBlock::Reply(error_bytes(
                shared,
                proto,
                "ERR value exceeds the tiered record bound",
            )),
        },
        other @ (inf_store::OpError::NotInt
        | inf_store::OpError::Overflow
        | inf_store::OpError::NotFloat
        | inf_store::OpError::NanOrInf
        | inf_store::OpError::WrongType
        | inf_store::OpError::IndexMaintenance(_)) => {
            debug_assert!(false, "unexpected tiered apply failure: {other:?}");
            WriteBlock::Reply(error_bytes(shared, proto, "ERR internal tiered apply failure"))
        }
    }
}

pub(super) fn error_bytes<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    proto: Protocol,
    message: &str,
) -> OwnedReply {
    let mut reply = OpenReply::new(shared.take_reply_buf());
    RespWriter::new(reply.reply(), proto).error(message);
    reply.finish()
}

fn diskfull_bytes<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    proto: Protocol,
    cause: inf_store::DiskFullCause,
) -> OwnedReply {
    let message = match cause {
        inf_store::DiskFullCause::Budget { used, budget } => {
            format!("DISKFULL tiered namespace disk budget exhausted (used={used} budget={budget})")
        }
        inf_store::DiskFullCause::Device => {
            "DISKFULL tier device out of space (ENOSPC)".to_string()
        }
    };
    let mut reply = OpenReply::new(shared.take_reply_buf());
    RespWriter::new(reply.reply(), proto).error(&message);
    reply.finish()
}

/// How a write ended with nothing staged.
pub(super) enum Ended<L> {
    Reply(OwnedReply),
    /// It left its pump, before any effect.
    Leave(L),
    /// The settings in force made its record long (ADR-0255 A2).
    Long,
}

/// The record a write finds at its key, as far as the write needs it.
struct OldRecord {
    displaced: Displaced,
    /// The value, where the write's value or its reply comes from it.
    value: Option<Vec<u8>>,
    guard: WriteGuard,
}

/// Finds the record a write displaces. With `reads` the write needs the old
/// value, and a reference's extent is read, on a seat that may wait; without
/// it the record's place, length and version are enough, and no extent is
/// opened (ADR-0255 D2).
async fn old_record<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static, S: Seat>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    key: &[u8],
    hash: u64,
    proto: Protocol,
    terms: Terms<S>,
    reads: bool,
) -> Result<OldRecord, Ended<S::Leave>> {
    let current = |displaced, value| OldRecord { displaced, value, guard: WriteGuard::Current };
    let failed = |line| Ended::Reply(error_bytes(shared, proto, line));
    if !reads {
        return match locate(shared, ns, key, hash, PromoteOnCold::Never).await {
            Located::Miss => Ok(current(None, None)),
            Located::Ram(inline) => {
                let ks = shared.store.borrow();
                let parts =
                    ks.tiered_store(ns).expect("resolved on this table").record(inline.addr());
                Ok(current(Some((inline.addr(), parts.encoded_len, parts.version)), None))
            }
            // Canary: the old extent is read, whole, by a write that needs none of it.
            #[cfg(inf_canary_write_reads_old_extent)]
            Located::Reference { addr, ext, version, encoded_len } => {
                let read = fetch_extent(shared, ns, ext, MayWait::own_task()).await;
                let displaced = Some((addr, encoded_len, version));
                read.map_err(failed).map(|_| OldRecord {
                    displaced,
                    value: None,
                    guard: WriteGuard::Reverify,
                })
            }
            #[cfg(not(inf_canary_write_reads_old_extent))]
            Located::Reference { addr, version, encoded_len, .. } => {
                Ok(current(Some((addr, encoded_len, version)), None))
            }
            Located::Cold { addr, image } => {
                let parts = TieredTable::decode_record(&image);
                Ok(current(Some((addr, parts.encoded_len, parts.version)), None))
            }
            Located::Fail(line) => Err(failed(line)),
        };
    }
    let (seat, left_by) = (terms.seat, terms.at_resolve);
    let resolved = resolve(shared, ns, key, hash, PromoteOnCold::Never, seat, left_by).await;
    let resolved = resolved.map_err(Ended::Leave)?;
    let guard = WriteGuard::of(&resolved);
    match resolved {
        Resolved::Miss => Ok(current(None, None)),
        Resolved::Ram(inline) => {
            let ks = shared.store.borrow();
            let parts = ks.tiered_store(ns).expect("resolved on this table").record(inline.addr());
            let displaced = Some((inline.addr(), parts.encoded_len, parts.version));
            Ok(current(displaced, Some(parts.value.to_vec())))
        }
        Resolved::Cold { addr, image } => {
            let parts = TieredTable::decode_record(&image);
            let displaced = Some((addr, parts.encoded_len, parts.version));
            Ok(current(displaced, Some(parts.value.to_vec())))
        }
        Resolved::Extent { addr, value, version, encoded_len } => {
            let displaced = Some((addr, encoded_len, version));
            Ok(OldRecord { displaced, value: Some(value), guard })
        }
        Resolved::Fail(line) => Err(failed(line)),
    }
}

/// What a write keeps across its attempts.
struct Attempts {
    /// When the write arrived: a wait on the tail stall is timed from it
    /// (ADR-0053 D4).
    arrived: Nanos,
    restarts: u8,
    /// The writer's place in the extent-seal window's order: held from a park
    /// until its blob write publishes, or dropped when it leaves.
    turn: Option<ExtentTurn>,
    /// The pump the write runs on, if it runs on one.
    pump: Option<CellId>,
}

impl Attempts {
    fn begin<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        shared: &Rc<Shared<O, F>>,
        seat: impl Seat,
    ) -> Attempts {
        let arrived = shared.now.get();
        Attempts { arrived, restarts: 0, turn: None, pump: seat.pump() }
    }

    /// Waits out what blocked an attempt, for the caller to try again, or gives
    /// the reply that ends the write. The one wait of every write's loop: the
    /// block that waits for an extent's turn carries the word of a task that
    /// may, which no pump has.
    async fn wait_out<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static, L>(
        &mut self,
        shared: &Rc<Shared<O, F>>,
        ns: NsId,
        block: WriteBlock,
        proto: Protocol,
    ) -> Result<(), Ended<L>> {
        match block {
            WriteBlock::Replan => {
                restart(shared, ns, &mut self.restarts, proto).map_err(Ended::Reply)
            }
            WriteBlock::ExtentWindow(parked, _) => {
                self.turn.insert(parked).await;
                Ok(())
            }
            WriteBlock::Long => Err(Ended::Long),
            WriteBlock::Reply(reply) => Err(Ended::Reply(reply)),
            // A held turn goes back first: no turn waits behind another gate.
            WriteBlock::StagingFull => {
                drop(self.turn.take());
                staging_room(shared, self.pump).await;
                Ok(())
            }
            WriteBlock::Stall => {
                drop(self.turn.take());
                stalled_tail(shared, ns, self.arrived, proto).await.map_err(Ended::Reply)
            }
        }
    }
}

/// Drives to completion one write whose value comes from the old one: the old
/// record, the attempt, and the wait for what blocked it. `compute` turns the
/// old value into the new value's bytes (or a terminal reply — the INCR
/// family's parse errors).
async fn write_value<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static, S: Seat>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    terms: Terms<S>,
    key: &[u8],
    proto: Protocol,
    compute: impl Fn(Option<&[u8]>) -> Result<Vec<u8>, OwnedReply>,
) -> Result<(u64, Option<Vec<u8>>), Ended<S::Leave>> {
    let hash = shared.hasher.hash(key);
    let mut attempts = Attempts::begin(shared, terms.seat);
    loop {
        let old = old_record(shared, ns, key, hash, proto, terms, true).await?;
        let value = compute(old.value.as_deref()).map_err(Ended::Reply)?;
        let (at, turn) = (old.displaced, &mut attempts.turn);
        match try_write(shared, ns, terms, key, hash, &value, at, old.guard, proto, turn)
            .map_err(Ended::Leave)?
        {
            Ok(seq) => return Ok((seq, old.value)),
            Err(block) => {
                attempts.wait_out(shared, ns, block, proto).await?;
            }
        }
    }
}

/// Counts a restart of a write's or a delete's loop: the record it had chosen
/// moved or died in a wait. Past the bound, the typed retry.
fn restart<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    restarts: &mut u8,
    proto: Protocol,
) -> Result<(), OwnedReply> {
    if let Some(table) = shared.store.borrow_mut().tiered_store_mut(ns) {
        table.note_write_replan();
    }
    *restarts += 1;
    if *restarts > KEY_RESTARTS_MAX {
        return Err(error_bytes(shared, proto, ERR_KEY_KEPT_CHANGING));
    }
    Ok(())
}

/// Waits for the tail stall's flush and release progress, to the deadline of a
/// write that `arrived` then (ADR-0053 D4).
async fn stalled_tail<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    arrived: Nanos,
    proto: Protocol,
) -> Result<(), OwnedReply> {
    if shared.now.get() >= stall_deadline(shared, ns, arrived) {
        return Err(error_bytes(shared, proto, ERR_STALLED));
    }
    let wait = {
        let tier = shared.tier.borrow();
        let Some(t) = tier.as_ref().and_then(|t| t.ns(ns)) else {
            return Err(error_bytes(shared, proto, ERR_STALLED));
        };
        t.stall_waiters.wait(())
    };
    wait.await;
    Ok(())
}

/// When a write that `arrived` then stops waiting for room at the tail
/// (ADR-0053 D4): by its namespace's `TAIL-STALL-TIMEOUT` as it stands at each
/// look, so `INF.NS SET` moves it under a parked write too (ADR-0062 D3). The
/// registered spec is the one place the key is kept.
fn stall_deadline<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    arrived: Nanos,
) -> Nanos {
    let store = shared.store.borrow();
    let tier = store.ns_get_by_id(ns).and_then(|spec| spec.tier);
    let ms = tier.map_or(1_000, |tier| tier.tail_stall_timeout_ms);
    arrived.saturating_add(Nanos::from_millis(u64::from(ms)))
}

// ---- write commands ----

pub(super) async fn set_cmd<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static, S: Seat>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    argv: &[&[u8]],
    proto: Protocol,
    terms: Terms<S>,
) -> Result<TierWrite, S::Leave> {
    let (mut nx, mut xx, mut get_old) = (false, false, false);
    // The numbered-db grammar (`exec::set`, Redis's family rule): `NX XX`
    // is a syntax error, a repeat is not; an unknown token is a syntax
    // error; only the expiry family (`EX`/`PX`/`EXAT`/`PXAT`/`KEEPTTL`)
    // answers the declared M4 refusal (L13 style row, review 2026-08-30).
    for i in 3..argv.len() {
        let opt = argv.arg(i);
        if opt.eq_ignore_ascii_case(b"NX") || opt.eq_ignore_ascii_case(b"XX") {
            let want_nx = opt.eq_ignore_ascii_case(b"NX");
            if (want_nx && xx) || (!want_nx && nx) {
                return Ok(done_error(shared, proto, "ERR syntax error"));
            }
            nx |= want_nx;
            xx |= !want_nx;
        } else if opt.eq_ignore_ascii_case(b"GET") {
            get_old = true;
        } else if opt.eq_ignore_ascii_case(b"KEEPTTL") || crate::exec::expire_option(opt).is_some()
        {
            return Ok(done_error(shared, proto, ERR_NO_EXPIRY));
        } else {
            return Ok(done_error(shared, proto, "ERR syntax error"));
        }
    }
    // Conditional SETs resolve first; the write helper re-resolves per
    // attempt, so the condition is re-evaluated with it.
    let asks = Asks { nx, xx, get: get_old };
    let outcome = write_conditional(shared, ns, terms, proto, asks, &argv[1..3]).await;
    let mut reply = OpenReply::new(shared.take_reply_buf());
    let mut w = RespWriter::new(reply.reply(), proto);
    match outcome {
        Ok((seq, old_value, applied)) => {
            if get_old {
                match &old_value {
                    Some(v) => w.bulk(v),
                    None => w.null(),
                }
            } else if applied {
                w.simple("OK");
            } else {
                w.null();
            }
            if applied {
                return Ok(TierWrite::Staged { reply: reply.finish(), seq });
            }
            Ok(TierWrite::Done(reply.finish()))
        }
        // The write's own error reply is the answer, moved; this
        // reply's buffer recycles (ADR-0190 D1: a whole reply is never
        // pasted).
        Err(err) => {
            shared.recycle_reply_buf(reply.finish().into_bytes());
            ended(err)
        }
    }
}

/// The answer of a write that ended with nothing staged.
pub(super) fn ended<L>(end: Ended<L>) -> Result<TierWrite, L> {
    match end {
        Ended::Reply(reply) => Ok(TierWrite::Done(reply)),
        Ended::Leave(leave) => Err(leave),
        Ended::Long => Ok(TierWrite::Long),
    }
}

/// What a `SET` asks of the old record.
#[derive(Copy, Clone, Default, PartialEq, Eq)]
struct Asks {
    nx: bool,
    xx: bool,
    /// Its reply is the old value.
    get: bool,
}

/// Whether the settings in force made long a record of `pairs`, each a key and
/// its value, that a command under `kept` writes inline.
fn any_made_long<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    kept: BlobThreshold,
    pairs: &[&[u8]],
) -> bool {
    let ks = shared.store.borrow();
    ks.tiered_store(ns).is_some_and(|table| {
        table.blob_config().threshold() != kept
            && pairs.chunks_exact(2).any(|pair| table.made_long(kept, pair[0], pair[1]))
    })
}

/// SET with NX/XX semantics, of the first of `pairs`, each a key and its value:
/// `(seq, old value, applied?)`. The others are the rest of an `MSET` that has
/// applied none yet: it is judged whole until this one takes effect (ADR-0255
/// D2 and A2).
async fn write_conditional<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static, S: Seat>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    terms: Terms<S>,
    proto: Protocol,
    asks: Asks,
    pairs: &[&[u8]],
) -> Result<(u64, Option<Vec<u8>>, bool), Ended<S::Leave>> {
    let (key, value, rest) = (pairs[0], pairs[1], &pairs[2..]);
    let hash = shared.hasher.hash(key);
    // A SET that asks nothing is the shadow-eligible shape (ADR-0093 D1).
    let plain = asks == Asks::default();
    let mut attempts = Attempts::begin(shared, terms.seat);
    loop {
        // M4.5-S37 step 1 (`bench-diagnostics` only): the ceiling arm —
        // a plain SET (no NX/XX: the reply does not depend on the old
        // state) whose only candidate is cold is written as an insert,
        // the verifying cold read skipped. UNSOUND: the cold record is
        // orphaned (two candidates for one key until the orphan's file
        // retires) and a fingerprint collision would leave two live
        // keys — ADR-0085 D5 is exactly why the product never does
        // this. The instrument measures the read's cost; counted.
        #[cfg(feature = "bench-diagnostics")]
        let blind = !asks.nx && !asks.xx && shared.blind_overwrite_ceiling.get() && {
            let ks = shared.store.borrow();
            ks.tiered_store(ns).is_some_and(|table| {
                matches!(KeySearch::new(key, hash).probe(table), Probed::Cold(_))
            })
        };
        #[cfg(not(feature = "bench-diagnostics"))]
        let blind = false;
        // M4.5-S37 (ADR-0093 D1/D2): the plain, unconditional, inline
        // SET may take the shadow path — every refusal falls through to
        // the synchronous resolve below, exactly as before.
        if plain && !blind {
            if !rest.is_empty() && any_made_long(shared, ns, terms.threshold, rest) {
                return Err(Ended::Long);
            }
            match try_shadow_write(shared, ns, terms, key, hash, value, proto) {
                ShadowAttempt::Staged(seq) => return Ok((seq, None, true)),
                // The shadow path writes inline values alone: it neither
                // reserves in the extent-seal window nor parks there.
                ShadowAttempt::Blocked(block) => {
                    attempts.wait_out(shared, ns, block, proto).await?;
                    continue;
                }
                ShadowAttempt::Ineligible => {}
            }
        }
        let old = if blind {
            #[cfg(feature = "bench-diagnostics")]
            shared
                .node
                .blind_overwrites_ceiling
                .set(shared.node.blind_overwrites_ceiling.get() + 1);
            OldRecord { displaced: None, value: None, guard: WriteGuard::Current }
        } else {
            old_record(shared, ns, key, hash, proto, terms, asks.get).await?
        };
        if !rest.is_empty() && any_made_long(shared, ns, terms.threshold, rest) {
            return Err(Ended::Long);
        }
        let (at, turn) = (old.displaced, &mut attempts.turn);
        if (asks.nx && at.is_some()) || (asks.xx && at.is_none()) {
            return Ok((0, old.value, false));
        }
        match try_write(shared, ns, terms, key, hash, value, at, old.guard, proto, turn)
            .map_err(Ended::Leave)?
        {
            Ok(seq) => return Ok((seq, old.value, true)),
            Err(block) => {
                attempts.wait_out(shared, ns, block, proto).await?;
            }
        }
    }
}

pub(super) async fn setnx<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static, S: Seat>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    argv: &[&[u8]],
    proto: Protocol,
    terms: Terms<S>,
) -> Result<TierWrite, S::Leave> {
    let asks = Asks { nx: true, ..Asks::default() };
    match write_conditional(shared, ns, terms, proto, asks, &argv[1..3]).await {
        Ok((seq, _, applied)) => {
            let mut reply = OpenReply::new(shared.take_reply_buf());
            RespWriter::new(reply.reply(), proto).int(i64::from(applied));
            if applied {
                Ok(TierWrite::Staged { reply: reply.finish(), seq })
            } else {
                Ok(TierWrite::Done(reply.finish()))
            }
        }
        Err(end) => ended(end),
    }
}

pub(super) async fn getset<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static, S: Seat>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    argv: &[&[u8]],
    proto: Protocol,
    terms: Terms<S>,
) -> Result<TierWrite, S::Leave> {
    let asks = Asks { get: true, ..Asks::default() };
    match write_conditional(shared, ns, terms, proto, asks, &argv[1..3]).await {
        Ok((seq, old_value, _)) => {
            let mut reply = OpenReply::new(shared.take_reply_buf());
            let mut w = RespWriter::new(reply.reply(), proto);
            match &old_value {
                Some(v) => w.bulk(v),
                None => w.null(),
            }
            Ok(TierWrite::Staged { reply: reply.finish(), seq })
        }
        Err(end) => ended(end),
    }
}

pub(super) async fn append<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static, S: Seat>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    argv: &[&[u8]],
    proto: Protocol,
    terms: Terms<S>,
) -> Result<TierWrite, S::Leave> {
    let suffix = argv.arg(2).to_vec();
    let Some(max) = blob_max(shared, ns) else {
        return Ok(done_error(shared, proto, "ERR the selected namespace was dropped"));
    };
    let outcome = write_value(shared, ns, terms, argv.arg(1), proto, |old| {
        let old_len = old.map_or(0, <[u8]>::len);
        // Bound before building: a post-image past BLOB-MAX is refused
        // typed, never materialised (F-L13-04).
        if old_len.checked_add(suffix.len()).is_none_or(|end| end as u64 > max) {
            return Err(error_bytes(shared, proto, ERR_TOO_LARGE));
        }
        let mut value = Vec::with_capacity(old_len + suffix.len());
        value.extend_from_slice(old.unwrap_or_default());
        value.extend_from_slice(&suffix);
        Ok(value)
    })
    .await;
    int_write_reply(shared, proto, outcome, |old| {
        (old.map_or(0, |v| v.len()) + suffix.len()) as i64
    })
}

pub(super) async fn setrange<
    O: PlaneObserver + 'static,
    F: SegmentFs + Clone + 'static,
    S: Seat,
>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    argv: &[&[u8]],
    proto: Protocol,
    terms: Terms<S>,
) -> Result<TierWrite, S::Leave> {
    let Some(offset) = parse_i64(argv.arg(2)) else {
        return Ok(done_error(shared, proto, "ERR value is not an integer or out of range"));
    };
    let Ok(offset) = usize::try_from(offset) else {
        return Ok(done_error(shared, proto, "ERR offset is out of range"));
    };
    let patch = argv.arg(3).to_vec();
    // Redis `setrangeCommand`: an empty patch is a length read — no
    // bound check, no write, `0` for a missing key.
    if patch.is_empty() {
        return Ok(strlen(shared, ns, argv.arg(1), proto).await);
    }
    // F-L13-04 (review of 2026-08-30): the post-image is bounded before
    // a byte of it is built — `offset` is client-chosen, and a resize to
    // it was a `capacity overflow` panic (`i64::MAX`) or an allocator
    // abort of the whole node (`2^62`). BLOB-MAX is the namespace's
    // declared value cap, the same answer a `SET` past it gets.
    let Some(max) = blob_max(shared, ns) else {
        return Ok(done_error(shared, proto, "ERR the selected namespace was dropped"));
    };
    let Some(end) = offset.checked_add(patch.len()).filter(|end| *end as u64 <= max) else {
        return Ok(done_error(shared, proto, ERR_TOO_LARGE));
    };
    let outcome = write_value(shared, ns, terms, argv.arg(1), proto, |old| {
        let old = old.unwrap_or_default();
        let mut value = Vec::with_capacity(old.len().max(end));
        value.extend_from_slice(old);
        if value.len() < end {
            value.resize(end, 0);
        }
        value[offset..end].copy_from_slice(&patch);
        Ok(value)
    })
    .await;
    int_write_reply(shared, proto, outcome, |old| old.map_or(0, |v| v.len()).max(end) as i64)
}

#[allow(clippy::wildcard_enum_match_arm, reason = "ADR-0143: column handler")]
pub(super) async fn incr<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static, S: Seat>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    id: CommandId,
    argv: &[&[u8]],
    proto: Protocol,
    terms: Terms<S>,
) -> Result<TierWrite, S::Leave> {
    let delta = match id {
        CommandId::Incr => 1,
        CommandId::Decr => -1,
        _ => match parse_i64(argv.arg(2)) {
            Some(n) if id == CommandId::DecrBy => match n.checked_neg() {
                Some(n) => n,
                None => {
                    return Ok(done_error(shared, proto, "ERR decrement would overflow"));
                }
            },
            Some(n) => n,
            None => {
                return Ok(done_error(
                    shared,
                    proto,
                    "ERR value is not an integer or out of range",
                ));
            }
        },
    };
    let computed = std::cell::Cell::new(0i64);
    let outcome = {
        let computed = &computed;
        write_value(shared, ns, terms, argv.arg(1), proto, move |old| {
            let current = match old {
                None => 0i64,
                Some(bytes) => match parse_i64(bytes) {
                    Some(n) => n,
                    None => {
                        return Err(error_bytes(
                            shared,
                            proto,
                            "ERR value is not an integer or out of range",
                        ));
                    }
                },
            };
            let Some(next) = current.checked_add(delta) else {
                return Err(error_bytes(
                    shared,
                    proto,
                    "ERR increment or decrement would overflow",
                ));
            };
            computed.set(next);
            Ok(next.to_string().into_bytes())
        })
        .await
    };
    match outcome {
        Ok((seq, _)) => {
            let mut reply = OpenReply::new(shared.take_reply_buf());
            RespWriter::new(reply.reply(), proto).int(computed.get());
            Ok(TierWrite::Staged { reply: reply.finish(), seq })
        }
        Err(end) => ended(end),
    }
}

pub(super) async fn incrbyfloat<
    O: PlaneObserver + 'static,
    F: SegmentFs + Clone + 'static,
    S: Seat,
>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    argv: &[&[u8]],
    proto: Protocol,
    terms: Terms<S>,
) -> Result<TierWrite, S::Leave> {
    let Some(delta) = std::str::from_utf8(argv.arg(2)).ok().and_then(|s| s.parse::<f64>().ok())
    else {
        return Ok(done_error(shared, proto, "ERR value is not a valid float"));
    };
    let rendered = std::cell::RefCell::new(Vec::new());
    let outcome = {
        let rendered = &rendered;
        write_value(shared, ns, terms, argv.arg(1), proto, move |old| {
            let current = match old {
                None => 0f64,
                Some(bytes) => match std::str::from_utf8(bytes).ok().and_then(|s| s.parse().ok()) {
                    Some(f) => f,
                    None => {
                        return Err(error_bytes(shared, proto, "ERR value is not a valid float"));
                    }
                },
            };
            let next = current + delta;
            if !next.is_finite() {
                return Err(error_bytes(
                    shared,
                    proto,
                    "ERR increment would produce NaN or Infinity",
                ));
            }
            let text = format_float(next);
            *rendered.borrow_mut() = text.clone();
            Ok(text)
        })
        .await
    };
    match outcome {
        Ok((seq, _)) => {
            let mut reply = OpenReply::new(shared.take_reply_buf());
            RespWriter::new(reply.reply(), proto).bulk(&rendered.borrow());
            Ok(TierWrite::Staged { reply: reply.finish(), seq })
        }
        Err(end) => ended(end),
    }
}

pub(super) async fn getdel<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static, S: Seat>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    argv: &[&[u8]],
    proto: Protocol,
    terms: Terms<S>,
) -> Result<TierWrite, S::Leave> {
    let key = argv.arg(1);
    match delete_one(shared, ns, terms, key, proto, true).await {
        Ok(deleted) => {
            let mut reply = OpenReply::new(shared.take_reply_buf());
            let mut w = RespWriter::new(reply.reply(), proto);
            match &deleted {
                Some((_, Some(v))) => w.bulk(v),
                _ => w.null(),
            }
            if let Some((seq, _)) = deleted {
                Ok(TierWrite::Staged { reply: reply.finish(), seq })
            } else {
                Ok(TierWrite::Done(reply.finish()))
            }
        }
        Err(end) => ended(end),
    }
}

pub(super) async fn del<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static, S: Seat>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    argv: &[&[u8]],
    proto: Protocol,
    terms: Terms<S>,
) -> Result<TierWrite, S::Leave> {
    let mut removed = 0i64;
    let mut last_seq = 0;
    for key in &argv[1..] {
        match delete_one(shared, ns, terms, key, proto, false).await {
            Ok(Some((seq, _))) => {
                removed += 1;
                last_seq = seq;
            }
            Ok(None) => {}
            Err(end) => return ended(end),
        }
    }
    let mut reply = OpenReply::new(shared.take_reply_buf());
    RespWriter::new(reply.reply(), proto).int(removed);
    if removed > 0 {
        Ok(TierWrite::Staged { reply: reply.finish(), seq: last_seq })
    } else {
        Ok(TierWrite::Done(reply.finish()))
    }
}

/// One key's deletion: resolve (cold verifies — the recorded S26
/// policy) → walk the winner's tickets (ADR-0093 A10/A13) → stage
/// markers + `Delete` → apply. `Ok(None)` = the key was absent;
/// `Ok(Some((seq, value)))` = deleted (`want_value` carries the old
/// value out for GETDEL). The two suspensions are here: each unverified
/// twin's `Foreground` read, and the drained wait when the staging
/// window is full. No store borrow crosses either.
async fn delete_one<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static, S: Seat>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    terms: Terms<S>,
    key: &[u8],
    proto: Protocol,
    want_value: bool,
) -> Result<Option<(u64, Option<Vec<u8>>)>, Ended<S::Leave>> {
    let class = terms.class;
    let failed = |line| Ended::Reply(error_bytes(shared, proto, line));
    let hash = shared.hasher.hash(key);
    let mut restarts: u8 = 0;
    loop {
        let Some(mut target) =
            resolve_delete_target(shared, ns, key, hash, want_value, proto, terms.seat).await?
        else {
            return Ok(None);
        };
        // The ticket walk: a cold-address cursor over the registry and
        // fixed scratch for the same-key twins (B23-R10 — no snapshot,
        // no heap). Stale (`verify` never defers) re-resolves.
        let mut twins = TwinScratch::default();
        let mut cursor: Option<LogicalAddr> = None;
        let mut stale = false;
        while let Some(ticket) = next_winner_ticket(shared, ns, target.addr, cursor) {
            cursor = Some(ticket.cold);
            let image = if ticket.verified_len.is_some() {
                None
            } else {
                let read =
                    read_cold_record(shared, ns, ticket.cold, inf_runtime::ReadClass::Foreground)
                        .await;
                Some(read.map_err(failed)?)
            };
            match note_winner_ticket(shared, ns, &ticket, image.as_deref(), &mut twins) {
                TicketStep::Next => {}
                TicketStep::Stale => {
                    stale = true;
                    break;
                }
                TicketStep::OverRegister => {
                    return Err(failed(ERR_DEL_REGISTER));
                }
            }
        }
        if stale {
            restart(shared, ns, &mut restarts, proto).map_err(Ended::Reply)?;
            continue;
        }
        match stage_delete(shared, ns, class, key, hash, &mut target, &mut twins, proto)
            .map_err(Ended::Reply)?
        {
            Staged::Applied(seq) => return Ok(Some((seq, target.value))),
            Staged::Moved => {
                restart(shared, ns, &mut restarts, proto).map_err(Ended::Reply)?;
            }
            Staged::NoRoom => staging_room(shared, terms.seat.pump()).await,
        }
    }
}

const ERR_DEL_REGISTER: &str =
    "ERR DEL: displacement markers exceed the replay register (ADR-0093 A11)";

/// The record a `DEL` resolved: its address, encoded length and — for
/// GETDEL — its value. A cold record's bytes and an extent's never change at
/// their address, so the resolve's copy is the value deleted. An inline
/// record in RAM is rewritten in place, so its value waits for the borrow
/// that deletes it.
struct DeleteTarget {
    addr: LogicalAddr,
    len: usize,
    value: Option<Vec<u8>>,
    /// The value is still to be read from the RAM record at `addr`.
    value_in_ram: bool,
}

impl DeleteTarget {
    /// The target of a delete that answers no value.
    fn unread(addr: LogicalAddr, len: usize) -> DeleteTarget {
        DeleteTarget { addr, len, value: None, value_in_ram: false }
    }
}

/// `DEL`'s command scratch (ADR-0093 A13): the same-key twins one
/// winner can carry and still fit the replay register — each twin costs
/// at least one marker, the winner one more, so the register minus one.
/// A twin past the cap refuses typed before its read; the count is
/// `tiering_shadow_delete_run_refused`. 24 B per slot on the stack.
pub(super) const TWIN_SCRATCH_CAP: usize = inf_store::DISPLACE_REGISTER_CAP - 1;

impl TwinScratch {
    /// `false` when the scratch is full (the caller refuses).
    pub(super) fn push(&mut self, twin: LogicalAddr, len: usize) -> bool {
        if self.len == TWIN_SCRATCH_CAP {
            return false;
        }
        self.slots[self.len] = (Some(twin), len);
        self.len += 1;
        true
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (LogicalAddr, usize)> + '_ {
        self.slots[..self.len].iter().filter_map(|(twin, len)| Some((*twin.as_ref()?, *len)))
    }

    pub(super) fn contains(&self, twin: LogicalAddr) -> bool {
        self.iter().any(|(t, _)| t == twin)
    }

    /// Keeps the twins `keep` accepts, in order, in place.
    pub(super) fn retain(&mut self, mut keep: impl FnMut(LogicalAddr) -> bool) {
        let mut kept = 0;
        for i in 0..self.len {
            let slot = self.slots[i];
            let Some(twin) = slot.0 else { continue };
            if keep(twin) {
                self.slots[kept] = slot;
                kept += 1;
            }
        }
        self.len = kept;
    }
}

enum TicketStep {
    Next,
    /// The table is gone or the ticket's state moved: re-resolve.
    Stale,
    /// A same-key twin past [`TWIN_SCRATCH_CAP`] (A11's refusal).
    OverRegister,
}

enum Staged {
    Applied(u64),
    /// The key moved underneath the walk: re-resolve.
    Moved,
    /// The staging window has no room for the worst-case run: wait drained.
    NoRoom,
}

/// The resolve arm of `delete_one`: `Ok(None)` = absent.
async fn resolve_delete_target<
    O: PlaneObserver + 'static,
    F: SegmentFs + Clone + 'static,
    S: Seat,
>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    key: &[u8],
    hash: u64,
    want_value: bool,
    proto: Protocol,
    seat: S,
) -> Result<Option<DeleteTarget>, Ended<S::Leave>> {
    // A delete that answers no value displaces a reference unread.
    if !want_value {
        return match locate(shared, ns, key, hash, PromoteOnCold::Never).await {
            Located::Miss => Ok(None),
            Located::Ram(inline) => {
                let ks = shared.store.borrow();
                let parts =
                    ks.tiered_store(ns).expect("resolved on this table").record(inline.addr());
                Ok(Some(DeleteTarget::unread(inline.addr(), parts.encoded_len)))
            }
            Located::Cold { addr, image } => {
                let parts = TieredTable::decode_record(&image);
                Ok(Some(DeleteTarget::unread(addr, parts.encoded_len)))
            }
            Located::Reference { addr, encoded_len, .. } => {
                Ok(Some(DeleteTarget::unread(addr, encoded_len)))
            }
            Located::Fail(line) => Err(Ended::Reply(error_bytes(shared, proto, line))),
        };
    }
    let resolved = resolve(shared, ns, key, hash, PromoteOnCold::Never, seat, LeftBy::Extent).await;
    let target = match resolved.map_err(Ended::Leave)? {
        Resolved::Miss => None,
        Resolved::Ram(inline) => {
            let addr = inline.addr();
            let ks = shared.store.borrow();
            let table = ks.tiered_store(ns).expect("resolved on this table");
            let parts = table.record(addr);
            // Planted-bug canary (`scripts/sim-canaries.sh`): the value as
            // the resolve found it answers.
            let kept = cfg!(inf_canary_getdel_value_kept);
            Some(DeleteTarget {
                addr,
                len: parts.encoded_len,
                value: kept.then(|| parts.value.to_vec()),
                value_in_ram: !kept,
            })
        }
        Resolved::Cold { addr, image } => {
            let parts = TieredTable::decode_record(&image);
            let (len, value) = (parts.encoded_len, Some(parts.value.to_vec()));
            Some(DeleteTarget { addr, len, value, value_in_ram: false })
        }
        Resolved::Extent { addr, value, encoded_len, .. } => {
            Some(DeleteTarget { addr, len: encoded_len, value: Some(value), value_in_ram: false })
        }
        Resolved::Fail(message) => return Err(Ended::Reply(error_bytes(shared, proto, message))),
    };
    Ok(target)
}

/// One cursor step over the winner's tickets (A13), inside its own
/// borrow. A dropped table reads as no ticket; the atomic block refuses
/// it typed.
fn next_winner_ticket<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    winner: LogicalAddr,
    after: Option<LogicalAddr>,
) -> Option<inf_store::ShadowTicket> {
    let ks = shared.store.borrow();
    ks.tiered_store(ns)?.shadow_ticket_of_winner_after(winner, after)
}

/// One ticket's verdict (A10): a ticket already verified same-key (A1)
/// carries the twin's exact length and needs no read; an unverified one
/// is verified by its full-key `image`. Same-key twins land in the
/// scratch; a collision verdict ends its ticket and leaves the other
/// key alone.
fn note_winner_ticket<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    ticket: &inf_store::ShadowTicket,
    image: Option<&[u8]>,
    twins: &mut TwinScratch,
) -> TicketStep {
    let mut ks = shared.store.borrow_mut();
    let Some(table) = ks.tiered_store_mut(ns) else {
        return TicketStep::Stale;
    };
    table.note_shadow_forced_delete();
    let twin_len = match (ticket.verified_len, image) {
        (Some(len), _) => len as usize,
        (None, Some(image)) => match table.verify_shadow(ticket.hash, ticket.cold, image) {
            inf_store::ShadowVerdict::SameKey => image.len(),
            inf_store::ShadowVerdict::Collision => return TicketStep::Next,
            inf_store::ShadowVerdict::Stale | inf_store::ShadowVerdict::Deferred => {
                return TicketStep::Stale;
            }
        },
        (None, None) => return TicketStep::Stale,
    };
    if twins.push(ticket.cold, twin_len) {
        TicketStep::Next
    } else {
        table.note_shadow_delete_run_refused();
        TicketStep::OverRegister
    }
}

/// The atomic block: fit check → identity recheck → the value → markers +
/// `Delete`. One store borrow, no suspension.
#[allow(clippy::too_many_arguments)]
fn stage_delete<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    class: Option<FsyncClass>,
    key: &[u8],
    hash: u64,
    target: &mut DeleteTarget,
    twins: &mut TwinScratch,
    proto: Protocol,
) -> Result<Staged, OwnedReply> {
    let mut ks = shared.store.borrow_mut();
    let mut durable = shared.durable.borrow_mut();
    let Some(cell) = durable.as_mut() else {
        return Err(error_bytes(shared, proto, ERR_FAILED));
    };
    if cell.failed {
        return Err(error_bytes(shared, proto, ERR_FAILED));
    }
    // The marker run (ADR-0059 D9, ADR-0093 A11): each same-key twin's
    // origins and its address, then the winner's origins and its
    // address. The store's caps bound every record's origins, so the
    // budget is `RELOC_ORIGIN_CAP + 1` markers per record; the exact run
    // is counted against the replay register in `stage_delete_run`.
    let marker = MutationEffect::ColdDisplace { ns, old_addr: (1u64 << 48) - 1 }.encoded_len();
    let records = twins.len + 1;
    let worst = records * (inf_store::RELOC_ORIGIN_CAP + 1) * marker
        + MutationEffect::Delete { ns, key }.encoded_len();
    match shared.settle_admission(tiered_admission(cell, worst)) {
        DurableAdmission::Admit => {}
        DurableAdmission::Park => return Ok(Staged::NoRoom),
        DurableAdmission::Refuse(line) => return Err(error_bytes(shared, proto, line)),
    }
    let Some(table) = ks.tiered_store_mut(ns) else {
        return Err(error_bytes(shared, proto, ERR_NS_DROPPED));
    };
    // The resolve verified identity; a raced mutation re-resolves
    // (delete is index + accounting only).
    if !table.still_at(key, hash, target.addr) {
        return Ok(Staged::Moved);
    }
    if target.value_in_ram {
        // The value the delete ends. A winner is pinned in RAM by its
        // tickets, the one wait before this; one that went cold all the same
        // re-resolves, and its cold read brings the value.
        if table.space().resolve(target.addr) == inf_store::AddrClass::Cold {
            return Ok(Staged::Moved);
        }
        target.value = Some(table.record(target.addr).value.to_vec());
    }
    // Twins still slotted: one a MAINTAIN settle chained into the
    // winner's origins meanwhile is covered by the winner's list.
    twins.retain(|twin| table.contains_pair(hash, twin));
    // A ticket this pass did not verify (none can appear on an existing
    // address — retargets land on new ones — but the store's assert is
    // the proof, not this comment): re-resolve.
    if table.shadow_winner_tickets(target.addr).any(|t| !twins.contains(t.cold)) {
        return Ok(Staged::Moved);
    }
    let class = class.expect("tiered namespaces always carry a durability class");
    match stage_delete_run(cell, table, ns, class, key, hash, target, twins) {
        Some(seq) => Ok(Staged::Applied(seq)),
        None => {
            table.note_shadow_delete_run_refused();
            Err(error_bytes(shared, proto, ERR_DEL_REGISTER))
        }
    }
}

/// The marker run, counted against the replay register first (`None` =
/// over it, nothing staged, tickets intact — ADR-0059 D9's bound; on
/// engine-written input the run never exceeds it). Every verified
/// same-key twin first (ADR-0093 D3/A11): its origins' markers, its own
/// marker and its exact death, the ticket ending with the slot — then
/// the winner as any deleted record.
#[allow(clippy::too_many_arguments)]
fn stage_delete_run<F: SegmentFs + Clone + 'static>(
    cell: &mut DurableCell<F>,
    table: &mut TieredTable,
    ns: NsId,
    class: FsyncClass,
    key: &[u8],
    hash: u64,
    target: &DeleteTarget,
    twins: &TwinScratch,
) -> Option<u64> {
    let run: usize =
        twins.iter().map(|(twin, _)| table.displacement_origins_len(hash, twin) + 1).sum::<usize>()
            + table.displacement_origins_len(hash, target.addr)
            + 1;
    if run > inf_store::DISPLACE_REGISTER_CAP {
        return None;
    }
    for (twin, twin_len) in twins.iter() {
        for (origin_addr, _) in table.take_displacement_origins(hash, twin) {
            let m = MutationEffect::ColdDisplace { ns, old_addr: origin_addr };
            cell.stage_tiered(table, &m, class);
        }
        let m = MutationEffect::ColdDisplace { ns, old_addr: twin.to_raw() };
        cell.stage_tiered(table, &m, class);
        table.delete(hash, twin, twin_len);
    }
    table.delete(hash, target.addr, target.len);
    for (origin_addr, _) in table.take_displacement_origins(hash, target.addr) {
        let m = MutationEffect::ColdDisplace { ns, old_addr: origin_addr };
        cell.stage_tiered(table, &m, class);
    }
    let m = MutationEffect::ColdDisplace { ns, old_addr: target.addr.to_raw() };
    cell.stage_tiered(table, &m, class);
    Some(cell.stage_tiered(table, &MutationEffect::Delete { ns, key }, class))
}

pub(super) async fn mset<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static, S: Seat>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    argv: &[&[u8]],
    proto: Protocol,
    terms: Terms<S>,
) -> Result<TierWrite, S::Leave> {
    if argv.len() < 3 || !(argv.len() - 1).is_multiple_of(2) {
        return Ok(done_error(shared, proto, "ERR wrong number of arguments for 'mset' command"));
    }
    if let Some(refusal) = mset_refusal(shared, ns, argv, terms.threshold, proto) {
        return Ok(TierWrite::Done(refusal));
    }
    let mut last_seq = 0;
    let mut i = 1;
    while i + 1 < argv.len() {
        // The first pair carries the rest, which its effect leaves behind.
        let pairs = if i == 1 { &argv[1..] } else { &argv[i..i + 2] };
        match write_conditional(shared, ns, terms, proto, Asks::default(), pairs).await {
            Ok((seq, _, _)) => last_seq = seq,
            // With a pair applied it is not judged again: this one ends at
            // once as its wait would have (ADR-0255 A2).
            Err(Ended::Long) if i > 1 => return Ok(done_error(shared, proto, ERR_STALLED)),
            Err(end) => return ended(end),
        }
        i += 2;
    }
    let mut reply = OpenReply::new(shared.take_reply_buf());
    RespWriter::new(reply.reply(), proto).simple("OK");
    Ok(TierWrite::Staged { reply: reply.finish(), seq: last_seq })
}

/// The refusal of an `MSET` with a pair above `BLOB-MAX`, or one no empty
/// staging buffer holds, the first such pair's: both are functions of the
/// request alone, so every pair is judged before the first applies. The other
/// answers are the cell's state at each pair's turn, so a later pair's refusal
/// keeps the earlier ones.
fn mset_refusal<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    argv: &[&[u8]],
    threshold: BlobThreshold,
    proto: Protocol,
) -> Option<OwnedReply> {
    let ks = shared.store.borrow();
    let durable = shared.durable.borrow();
    let (table, cell) = (ks.tiered_store(ns)?, durable.as_ref());
    let line = argv[1..].chunks_exact(2).find_map(|pair| {
        let (key, value) = (pair[0], pair[1]);
        if above_blob_max(table, value) {
            return Some(ERR_TOO_LARGE);
        }
        let worst = staged_worst(ns, key, value, threshold.takes_extent(value.len()));
        match tiered_admission(cell?, worst) {
            LogAdmission::Oversized => Some(shared.refuse_oversized()),
            LogAdmission::Full | LogAdmission::NoSpace | LogAdmission::Fits => None,
        }
    })?;
    Some(error_bytes(shared, proto, line))
}

#[cfg(test)]
mod hole_refusal_tests {
    use std::path::Path;

    use super::*;
    use inf_fabric::{Mesh, MeshConfig};
    use inf_log::TierIoMode;
    use inf_log::blob::{ExtentId, ExtentWriter};
    use inf_log::fs::mem::MemFs;

    const MIB: u64 = 1 << 20;

    /// A plane serving one tiered namespace, built on the plane's census, whose
    /// table's window is four 1 MiB pages over an eight-page ring: the head at
    /// page 5 and three planted pads pending above it (pages 5 and 6, then page
    /// 7 less `short` bytes), so a record longer than `short` bytes fits the
    /// window and needs a ring-top hole, a fourth hole mark. The front pad ends
    /// at page 6.
    fn plane_at_three_pending_holes(short: u64) -> ServerPlane<NoopObserver, crate::StdSegmentFs> {
        let tier = inf_store::TierSpec {
            maintain_slice_bytes: 64 << 10,
            ..inf_store::TierSpec::for_budget(4 * MIB)
        };
        let spec = inf_store::NsSpec {
            id: NsId(16),
            name: b"tiered".to_vec(),
            mode: NsMode::Durable,
            fsync: Some(FsyncClass::Always),
            policy: None,
            maxmemory: None,
            tier: Some(tier),
            path_entries_max: None,
        };
        let fabric = Mesh::new(1, MeshConfig::default()).into_iter().next().expect("one cell");
        let seed =
            KeyspaceSeed::Uncataloged { cfg: inf_store::StoreConfig::default(), specs: vec![spec] };
        let (fixture_node, admission) = NodeInfo::try_default().expect("fixture cache allocation");
        let (plane, _serve_mark, _timer_set, _executor) =
            ServerPlane::<NoopObserver, crate::StdSegmentFs>::new(
                CellId(0),
                1,
                -1,
                seed,
                fabric,
                Rc::new(fixture_node),
                admission,
                NoopObserver,
                false,
            )
            .expect("the plane");
        {
            let mut ks = plane.shared.store.borrow_mut();
            let table = ks.tiered_store_mut(NsId(16)).expect("the tiered table");
            assert_eq!(table.space().ring_bytes(), 8 * MIB, "an eight-page ring");
            let space = table.space_mut();
            for len in [4 * MIB, MIB] {
                assert!(space.plant_hole(len), "a released pad");
                space.advance_ro_boundary(space.tail());
                space.advance_flushed(space.tail());
                space.advance_head(space.tail());
            }
            for len in [MIB, MIB, MIB - short] {
                assert!(space.plant_hole(len), "a pending pad");
            }
        }
        plane
    }

    /// An `MSET` whose last pair is above `BLOB-MAX` answers it before its
    /// first pair asks the cell: this plane has no durable cell, which every
    /// pair's write refuses in other words, as the control does.
    #[test]
    fn an_mset_with_a_pair_above_blob_max_is_refused_before_its_first_pair() {
        const MAX: usize = 8 << 10;
        let plane = plane_at_three_pending_holes(100);
        let shared = &plane.shared;
        {
            let mut ks = shared.store.borrow_mut();
            let table = ks.tiered_store_mut(NsId(16)).expect("the tiered table");
            let blob = inf_store::BlobConfig { threshold_bytes: 4 << 10, max_bytes: MAX as u64 };
            table.set_blob_config(blob);
        }
        let answer = |len: usize| {
            let value = vec![b'v'; len];
            let argv: [&[u8]; 5] = [b"MSET", b"first", b"1", b"last", &value];
            let class = Some(FsyncClass::Always);
            let terms = Terms {
                seat: MayWait::own_task(),
                class,
                threshold: TieredNs::of(&shared.store.borrow(), NsId(16))
                    .expect("tiered")
                    .threshold,
                at_resolve: LeftBy::Extent,
            };
            let write = std::pin::pin!(mset(shared, NsId(16), &argv, Protocol::Resp2, terms));
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            let std::task::Poll::Ready(Ok(TierWrite::Done(reply))) =
                std::future::Future::poll(write, &mut cx)
            else {
                panic!("{len} bytes: an MSET on a plane with no durable cell was not refused");
            };
            reply.bytes().to_vec()
        };
        let above = format!("-{ERR_TOO_LARGE}\r\n");
        for (len, want) in [(MAX - 1, ERR_FAILED), (MAX, ERR_FAILED), (MAX + 1, ERR_TOO_LARGE)] {
            let got = answer(len);
            assert_eq!(String::from_utf8_lossy(&got), format!("-{want}\r\n"), "{len} bytes");
        }
        assert_eq!(String::from_utf8_lossy(&answer(2 * MAX)), above);
    }

    /// A writer woken with its unit that then has to wait for staging or for
    /// the tail holds no turn while it waits, and none once it gives up: a
    /// turn kept there would take its unit from every later blob write.
    #[test]
    fn a_writer_that_parks_past_the_window_gives_its_turn_back() {
        let plane = plane_at_three_pending_holes(100);
        let shared = &plane.shared;
        let (census, _mark) = inf_foundation::bounded::CapCensus::new(CellId(0));
        let nodes = inf_runtime::WaitNodes::build(crate::limits::TEST_WAIT_NODES, &census)
            .expect("a pool")
            .nodes;
        let mut waiters = crate::durable::ExtentWaiters::new(&nodes);
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        for (block, parked) in
            [(WriteBlock::StagingFull, "staging"), (WriteBlock::Stall, "the tail")]
        {
            let turn = Some(waiters.park());
            let mut attempts = Attempts { arrived: Nanos(0), restarts: 0, turn, pump: None };
            let poll = attempts
                .turn
                .as_mut()
                .map(|turn| std::future::Future::poll(std::pin::Pin::new(turn), &mut cx));
            assert_eq!(poll, Some(std::task::Poll::Pending));
            waiters.hand_out(0);
            assert_eq!(waiters.turns_out(), 1, "the writer is woken with a unit");
            let wait = attempts.wait_out::<_, _, LeftBy>(shared, NsId(16), block, Protocol::Resp2);
            let _ = std::future::Future::poll(std::pin::pin!(wait), &mut cx);
            assert_eq!(waiters.turns_out(), 0, "turn-kept: it waits for {parked}");
        }
    }

    /// Seals the tail, then flushes and releases to the front pad's end, the
    /// `flushed` value that pops its mark.
    fn flush_past_the_front_hole(table: &mut TieredTable) {
        let space = table.space_mut();
        space.advance_ro_boundary(space.tail());
        let front_end = LogicalAddr::from_raw(6 * MIB).expect("48-bit");
        space.advance_flushed(front_end);
        space.advance_head(front_end);
    }

    /// The `hole-marks` row's crossings on `plane`'s census.
    fn hole_mark_crossings(plane: &ServerPlane<NoopObserver, crate::StdSegmentFs>) -> u64 {
        plane.cap_census().row("hole-marks").map_or(0, |row| row.crossings)
    }

    /// A write whose record needs a fourth hole mark is refused before any
    /// mutation, and through `write_block_of` the refusal is the tail
    /// stall's park, with no reply byte, never `ERR_OOM`; once `flushed`
    /// passes the front hole and the head follows, the same write places.
    /// The plane census's `hole-marks` row counts the refused ask. A
    /// 200-byte record needs the ring-top hole past the last 100 bytes.
    #[test]
    fn a_write_that_needs_a_fourth_hole_mark_parks_until_the_front_hole_flushes() {
        let plane = plane_at_three_pending_holes(100);
        let shared = &plane.shared;
        let mut ks = shared.store.borrow_mut();
        let table = ks.tiered_store_mut(NsId(16)).expect("the tiered table");
        let value = vec![b'v'; 200 - 8 - 1];
        let hash = table.hash_key(b"k");
        let before = (table.space().tail(), table.space().counters());
        let refused = table.insert(b"k", &value, hash).expect_err("a fourth hole mark");
        assert_eq!(refused, inf_store::OpError::OutOfMemory);
        assert_eq!((table.space().tail(), table.space().counters()), before, "nothing changed");
        let threshold = table.blob_config().threshold();
        let block = write_block_of(
            shared,
            table,
            b"k",
            StallProbe::Inline(&value, threshold),
            refused,
            Protocol::Resp2,
        );
        assert!(matches!(block, WriteBlock::Stall), "the writer parks on the tail stall");
        let crossings = hole_mark_crossings(&plane);
        assert!(crossings >= 1, "the refused ask counted: {crossings}");
        flush_past_the_front_hole(table);
        let placed = table.insert(b"k", &value, hash).expect("places once the front hole flushed");
        assert_eq!(placed.to_raw(), 8 * MIB, "past the ring-top hole");
    }

    /// The blob leg: a `SET` whose value lives in an extent refuses the
    /// 24-byte reference record where it needs a fourth hole mark (the last
    /// 20 bytes below the ring top), and the store's refusal reaches
    /// `write_block_of` through `refused_block` with the extent probe, which
    /// sizes the stall target from the reference, never the value: the
    /// writer parks on the front hole's end, with no reply byte, never
    /// `ERR_OOM`. Once `flushed` passes the front hole the same reference
    /// places past the ring-top hole.
    #[test]
    fn a_blob_write_whose_reference_needs_a_fourth_hole_mark_parks_until_the_front_hole_flushes() {
        let plane = plane_at_three_pending_holes(20);
        let shared = &plane.shared;
        let fs = MemFs::new();
        let value = vec![0x42u8; 9_000];
        let mut writer = ExtentWriter::create(
            &fs,
            Path::new("shard-0"),
            ExtentId(1),
            0,
            NsId(16),
            value.len() as u64,
            TierIoMode::Buffered,
        )
        .expect("the extent's file");
        writer.append_chunk(&value).expect("the extent's chunk");
        let sealed = writer.finish().expect("the sealed extent");
        let mut ks = shared.store.borrow_mut();
        let table = ks.tiered_store_mut(NsId(16)).expect("the tiered table");
        let hash = table.hash_key(b"b");
        let before = (table.space().tail(), table.space().counters());
        let refused = table.insert_extent(b"b", hash, &sealed).expect_err("a fourth hole mark");
        assert_eq!(refused, inf_store::OpError::OutOfMemory);
        assert_eq!((table.space().tail(), table.space().counters()), before, "nothing changed");
        let front_end = LogicalAddr::from_raw(6 * MIB).expect("48-bit");
        assert_eq!(table.extent_stall_target(b"b"), Some(front_end), "the front hole's end");
        let write = BlobWrite {
            ns: NsId(16),
            class: FsyncClass::Always,
            key: b"b",
            hash,
            value: &value,
            old: None,
            proto: Protocol::Resp2,
        };
        let block = refused_block(shared, &write, table, ExtentRefusal::Store(refused));
        assert!(matches!(block, WriteBlock::Stall), "the writer parks on the tail stall");
        let crossings = hole_mark_crossings(&plane);
        assert!(crossings >= 1, "the refused ask counted: {crossings}");
        flush_past_the_front_hole(table);
        let placed =
            table.insert_extent(b"b", hash, &sealed).expect("places once the front hole flushed");
        assert_eq!(placed.to_raw(), 8 * MIB, "past the ring-top hole");
    }
}
