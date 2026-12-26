//! Tiered-scenario support: value shapes, the command generator and
//! writer pumps, the tier-read fault probe, INFO/DBSIZE scrapes, the
//! `SCAN` walk, and reboot-until-ready.

use super::*;
use crate::driver::Clause;
use crate::durable::RoundTrip;
use crate::limits::{SCAN_ORACLE_READS_MIN, SCAN_PAGE_SLOTS};

/// Deterministic value bytes: a `tag:id:sent:` stamp cycled to `len`
/// (exact expectations need exact bytes, not lengths).
pub(super) fn value_bytes(tag: u8, id: usize, sent: u64, len: usize) -> Vec<u8> {
    let stamp = format!("{}:{id}:{sent}:", tag as char).into_bytes();
    stamp.iter().copied().cycle().take(len).collect()
}

/// Builds the next tiered command + its exact expected reply: inline
/// SETs (1–3 KiB — ring residents that demote), blob SETs (6–10 KiB —
/// out-of-line extents, ADR-0061; plus a 15–20 KiB slice straddling the
/// 16,368 B one-frame cold window — review of 2026-08-30 §5.5 Group 0:
/// the old 10,239 B cap left C2's multi-window cold reads unreachable
/// by any seed), exact GETs, and counted DELs. Overwrites across the
/// arms exercise blob-over-inline, inline-over-blob, and cold-candidate
/// displacement (ADR-0057 D4).
fn next_tiered_command(
    writer: &mut Writer,
    scenario: &TieredScenario,
    blob_sets: &mut u64,
) -> (Vec<u8>, Pending) {
    let key = writer.key(scenario.keys_per_writer);
    let roll = writer.rng.next_below(100);
    if roll < 65 {
        let (tag, len) = if roll < 55 {
            (b'i', 3072 + writer.rng.next_below(1024) as usize)
        } else if roll < 61 {
            *blob_sets += 1;
            (b'b', (6 << 10) + writer.rng.next_below(4096) as usize)
        } else {
            *blob_sets += 1;
            (b'B', 15 * 1024 + writer.rng.next_below(5 << 10) as usize)
        };
        let value = value_bytes(tag, writer.id, writer.sent, len);
        let wire = encode(&[b"SET", &key, &value]);
        let pending = Pending {
            key,
            state_after: Some(value),
            expect: b"+OK\r\n".to_vec(),
            mutates: true,
            taints: false,
        };
        (wire, pending)
    } else if roll < 82 {
        let state_after = writer.last_state(&key);
        let expect = state_after.as_ref().map_or(b"$-1\r\n".to_vec(), |v| bulk(v));
        let wire = encode(&[b"GET", &key]);
        (wire, Pending { key, state_after, expect, mutates: false, taints: false })
    } else {
        let existed = writer.last_state(&key).is_some();
        let expect = if existed { b":1\r\n".to_vec() } else { b":0\r\n".to_vec() };
        let wire = encode(&[b"DEL", &key]);
        (wire, Pending { key, state_after: None, expect, mutates: true, taints: false })
    }
}

/// The cell that owns `key` and replays its records (the node's
/// contiguous slot router), not the cell a writer's connection reached.
pub(super) fn owner_cell(cells: u16, key: &[u8]) -> usize {
    inf_store::SlotRouter::new_contiguous(cells)
        .cell_of(inf_store::SlotRouter::slot_of(key))
        .as_usize()
}

/// The age, in its owning cell's acknowledged record bytes, past which an
/// aged key's copy is demoted when the reboot replays the op that retires
/// it: a demote step releases the head to the need, a whole page at or
/// above the tail less the window, and the replay appends at least every
/// acknowledged record (the phase-1 ones and those in flight too) — so
/// the window and one page of margin.
const AGED_BYTES_MIN: u64 = WINDOW_BYTES + (1 << 20);

/// The replay-above-window class's aged keys (ADR-0174 R6, R7), one
/// ledger per phase-2 writer: keys written once early in the phase and
/// retired once their owning cell has acknowledged [`AGED_BYTES_MIN`] of
/// records since — deleted (a replayed `DEL` verifies the demoted copy,
/// E5), rewritten (the new record settles against it, E10 or E12), or
/// deleted and written again; a rewritten key is then deleted (a `SET`
/// then a `DEL`). Every op is an ordinary writer command, so the ledger,
/// the audit and the canaries see them as any other.
#[derive(Default)]
pub(super) struct AgedKeys {
    /// Written, not yet retired, oldest first: the key, its owning cell,
    /// and that cell's acknowledged record bytes when the write was sent.
    written: Vec<(Vec<u8>, usize, u64)>,
    /// `written[..retired]` are retired.
    retired: usize,
    /// The last key deleted for a later `SET`, and the last rewritten one
    /// for a later `DEL`.
    deleted: Option<Vec<u8>>,
    rewritten: Option<Vec<u8>>,
}

impl AgedKeys {
    /// The writer's next command when the aged schedule owns this slot —
    /// one in sixteen of the writer's commands each writes a new aged key
    /// (in the first half of its quota), retires the oldest one old
    /// enough, or follows up a retirement — else `None`.
    fn next_command(
        &mut self,
        writer: &mut Writer,
        report: &TieredNodeReport,
        cells: u16,
    ) -> Option<(Vec<u8>, Pending)> {
        let acked =
            |cell: usize| report.acked_record_bytes_per_cell.get(cell).copied().unwrap_or(0);
        match writer.sent % 16 {
            5 if writer.sent < writer.quota / 2 => {
                let key = format!("k:{}:a:{}", writer.id, self.written.len()).into_bytes();
                let cell = owner_cell(cells, &key);
                self.written.push((key.clone(), cell, acked(cell)));
                Some(aged_set(writer, key))
            }
            13 => {
                let (key, cell, at) = self.written.get(self.retired)?.clone();
                if acked(cell) < at + AGED_BYTES_MIN {
                    return None;
                }
                self.retired += 1;
                match self.retired % 3 {
                    1 => {
                        self.deleted = Some(key.clone());
                        Some(aged_del(writer, key))
                    }
                    2 => {
                        self.rewritten = Some(key.clone());
                        Some(aged_set(writer, key))
                    }
                    _ => Some(aged_del(writer, key)),
                }
            }
            9 => match (self.deleted.take(), self.rewritten.take()) {
                (Some(key), rewritten) => {
                    self.rewritten = rewritten;
                    Some(aged_set(writer, key))
                }
                (None, Some(key)) => Some(aged_del(writer, key)),
                (None, None) => None,
            },
            _ => None,
        }
    }
}

/// An aged key's `SET`: an inline value whose length rides the writer's
/// command count, so the writer's own random stream is untouched.
fn aged_set(writer: &Writer, key: Vec<u8>) -> (Vec<u8>, Pending) {
    let value = value_bytes(b'a', writer.id, writer.sent, 3072 + (writer.sent % 1024) as usize);
    let wire = encode(&[b"SET", &key, &value]);
    let pending = Pending {
        key,
        state_after: Some(value),
        expect: b"+OK\r\n".to_vec(),
        mutates: true,
        taints: false,
    };
    (wire, pending)
}

/// An aged key's `DEL`, its reply exact from the writer's ledger.
fn aged_del(writer: &Writer, key: Vec<u8>) -> (Vec<u8>, Pending) {
    let expect = if writer.last_state(&key).is_some() { b":1\r\n" } else { b":0\r\n" };
    let wire = encode(&[b"DEL", &key]);
    (
        wire,
        Pending { key, state_after: None, expect: expect.to_vec(), mutates: true, taints: false },
    )
}

/// Whether `key` is an aged key's (`k:<writer>:a:<n>`).
fn is_aged_key(key: &[u8]) -> bool {
    key.windows(3).any(|w| w == b":a:")
}

/// The bytes a reboot re-appends for one acknowledged record (ADR-0174
/// D1): the inline header, key and value; a blob record re-appends its
/// reference — on the cell that owns the key, which replays it.
fn note_acked_record(report: &mut TieredNodeReport, cells: u16, key: &[u8], value: &[u8]) {
    let owner = owner_cell(cells, key);
    if report.acked_record_bytes_per_cell.len() < usize::from(cells) {
        report.acked_record_bytes_per_cell.resize(usize::from(cells), 0);
    }
    let inline = if value.len() >= super::BLOB_THRESHOLD_BYTES {
        inf_store::EXTENT_REF_LEN
    } else {
        value.len()
    };
    let record = inf_store::TieredTable::RECORD_HEADER_LEN + key.len() + inline;
    report.acked_record_bytes_per_cell[owner] += record as u64;
}

/// One traffic pump round for every writer on `node`: drain replies
/// (asserting exact expectations + recording acks), then send the next
/// command where a slot is free — the aged schedule's, when `aged` holds
/// one ledger per writer and owns the slot. Returns delivered-byte+send
/// progress (the stall detector's currency).
pub(super) fn pump_writers(
    node: &mut Node,
    writers: &mut [Writer],
    mut aged: Option<&mut [AgedKeys]>,
    scenario: &TieredScenario,
    clock: &Rc<VirtualClock>,
    report: &mut TieredNodeReport,
    blob_sets: &mut u64,
) -> u64 {
    let mut progress = 0u64;
    for (index, writer) in writers.iter_mut().enumerate() {
        let mut net = node.nets[writer.cell].borrow_mut();
        let bytes = net.client_recv(writer.fd);
        progress += bytes.len() as u64;
        writer.rx.extend_from_slice(&bytes);
        while let Some(n) = reply_len(&writer.rx) {
            let reply: Vec<u8> = writer.rx.drain(..n).collect();
            take_reply(writer, &reply, scenario, clock, report);
        }
        if writer.setup || writer.inflight.is_some() || writer.sent >= writer.quota {
            continue;
        }
        let planned = aged
            .as_deref_mut()
            .and_then(|aged| aged[index].next_command(writer, report, scenario.cells));
        let (wire, pending) =
            planned.unwrap_or_else(|| next_tiered_command(writer, scenario, blob_sets));
        if pending.mutates {
            writer.ledger.entry(pending.key.clone()).or_default().push(OpRec {
                state_after: pending.state_after.clone(),
                sent_at: clock.now(),
                acked_at: None,
            });
        }
        writer.inflight = Some(pending);
        net.client_send(writer.fd, &wire);
        writer.sent += 1;
        progress += 1;
    }
    progress
}

/// One whole reply to `writer`: its `USE`'s answer, else the in-flight
/// command's, held to that command's exact expectation; a mutation's ack is
/// stamped on its ledger entry and noted in the report.
fn take_reply(
    writer: &mut Writer,
    reply: &[u8],
    scenario: &TieredScenario,
    clock: &Rc<VirtualClock>,
    report: &mut TieredNodeReport,
) {
    if writer.setup {
        if reply != b"+OK\r\n" {
            report
                .violations
                .push(Clause::here(), format!("writer {}: USE answered {reply:?}", writer.id));
        }
        writer.setup = false;
        return;
    }
    let Some(pending) = writer.inflight.take() else {
        report
            .violations
            .push(Clause::here(), format!("writer {}: unsolicited reply {reply:?}", writer.id));
        return;
    };
    if reply != pending.expect {
        report.violations.push(
            Clause::here(),
            format!(
                "REPLY VIOLATION writer {} key {:?}: expected {}, got {}",
                writer.id,
                String::from_utf8_lossy(&pending.key),
                preview(&pending.expect),
                preview(reply)
            ),
        );
    }
    if pending.mutates {
        let ops = writer.ledger.entry(pending.key.clone()).or_default();
        let rec = ops.last_mut().expect("sent op has a ledger entry");
        rec.acked_at = Some(clock.now());
        if let Some(value) = &pending.state_after {
            note_acked_record(report, scenario.cells, &pending.key, value);
        } else if reply == b":1\r\n" && is_aged_key(&pending.key) {
            report.aged_deletes_acked += 1;
        }
    }
    writer.replied += 1;
    report.commands_done += 1;
}

/// Phase 6a (F-L04-02): see the call site. `Err` is a harness failure
/// (a stalled call); oracle violations ride the report.
#[allow(clippy::too_many_arguments)]
pub(super) fn tier_read_fault_probe(
    node: &mut Node,
    rng: &mut SplitMix64,
    clock: &Rc<VirtualClock>,
    disk: &SimDisk,
    scenario: &TieredScenario,
    audit: &mut MiniClient,
    observed: &BTreeMap<Vec<u8>, Vec<u8>>,
    report: &mut TieredNodeReport,
) -> Result<(), String> {
    let seed = scenario.seed;
    report.tier_read_fault_arm = true;
    let mut armed = 0u64;
    for (path, _) in disk.image() {
        if is_tier_file(&path) {
            disk.inject(&path, inf_server::DeviceFault::ReadEio, 1)
                .map_err(|err| format!("tier-read arm {path:?}: {err}"))?;
            armed += 1;
        }
    }
    if armed == 0 {
        return Err("TIER-READ FAULT ARM VACUOUS: no tier file to arm after phase 6".to_owned());
    }
    let errors_before = info_sum(node, rng, clock, disk, scenario, &["tiering_cold_read_errors"])
        .map_err(|err| format!("cold-read error scrape: {err}"))?[0];
    let faults_before = disk.faults_fired();
    let cold_io: &[u8] = b"-ERR cold read failed (tier I/O error)\r\n";
    for (key, want) in observed {
        let get: &[&[u8]] = &[b"GET", key];
        let mut reply = audit
            .call(node, rng, clock, disk, scenario.step_ns_max, get)
            .map_err(|err| format!("probe GET {key:?}: {err}"))?
            .ok_or_else(|| format!("probe GET {key:?} stalled"))?;
        if reply == cold_io {
            report.tier_read_error_replies += 1;
            reply = audit
                .call(node, rng, clock, disk, scenario.step_ns_max, get)
                .map_err(|err| format!("probe retry GET {key:?}: {err}"))?
                .ok_or_else(|| format!("probe retry GET {key:?} stalled"))?;
            if reply == cold_io {
                report.violations.push(
                    Clause::here(),
                    format!(
                        "TIER-READ FAULT STICKS seed {seed:#x} key {:?}: one armed EIO, the retry \
                     failed too",
                        String::from_utf8_lossy(key)
                    ),
                );
                continue;
            }
        }
        if &reply != want {
            report.violations.push(
                Clause::here(),
                format!(
                    "TIER-READ PROBE VIOLATION seed {seed:#x} key {:?}: audit observed {}, probe \
                 read {}",
                    String::from_utf8_lossy(key),
                    preview(want),
                    preview(&reply)
                ),
            );
        }
    }
    report.tier_read_faults_fired = disk.faults_fired() - faults_before;
    report.tier_read_faults_unconsumed = disk.clear_faults();
    if report.tier_read_faults_fired == 0 {
        report.violations.push(
            Clause::here(),
            format!(
                "TIER-READ FAULT ARM VACUOUS seed {seed:#x}: {armed} tier files armed, the probe's \
             {} reads consumed none",
                observed.len()
            ),
        );
        return Ok(());
    }
    if report.tier_read_error_replies != report.tier_read_faults_fired {
        report.violations.push(
            Clause::here(),
            format!(
                "TIER-READ FAULT FOLDED seed {seed:#x}: {} device errors fired, {} typed replies \
             reached the client (F-L04-02 / L06-02: a device error is never a miss or a value)",
                report.tier_read_faults_fired, report.tier_read_error_replies
            ),
        );
    }
    // The operator's witness: one increment per fault (cell scoped, summed).
    let errors_after = info_sum(node, rng, clock, disk, scenario, &["tiering_cold_read_errors"])
        .map_err(|err| format!("cold-read error scrape: {err}"))?[0];
    if errors_after - errors_before != report.tier_read_faults_fired {
        report.violations.push(
            Clause::here(),
            format!(
                "TIER-READ FAULT UNCOUNTED seed {seed:#x}: {} device errors fired, \
             tiering_cold_read_errors rose by {}",
                report.tier_read_faults_fired,
                errors_after - errors_before
            ),
        );
    }
    Ok(())
}

pub(super) fn preview(reply: &[u8]) -> String {
    let cut = reply.len().min(48);
    format!(
        "{:?}{}",
        String::from_utf8_lossy(&reply[..cut]),
        if reply.len() > cut { "…" } else { "" }
    )
}

/// The first `tiering_ns<id>:` line's `head` and `flushed` watermarks
/// (cell scope — the connection's cell).
pub(super) fn ns_watermarks(text: &str) -> Option<(u64, u64)> {
    let line = text.lines().find(|l| l.starts_with("tiering_ns"))?;
    let body = line.split_once(':')?.1;
    let field = |name: &str| -> Option<u64> {
        body.split(',')
            .find_map(|kv| kv.strip_prefix(name)?.strip_prefix('='))
            .and_then(|v| v.parse().ok())
    };
    Some((field("head")?, field("flushed")?))
}

/// Extracts one `key:value` integer from an `INFO` section text.
/// `DBSIZE` summed over every cell (the tiered table is cell-scoped),
/// each through a connection pinned to its cell.
/// `DBSIZE` on the namespace, asked of **every** cell through a
/// namespace-bound probe: since the review of 2026-08-28 (M4.5-S37
/// finding 2) the answer is the node-wide count on every cell — the
/// scatter-sum through `ApplyNs` — so the cells must agree, and the one
/// value is returned. (Before, each cell answered its own table and the
/// harness summed them; a disagreement now is a violation.)
pub(super) fn dbsize_sum(
    node: &mut Node,
    rng: &mut SplitMix64,
    clock: &Rc<VirtualClock>,
    disk: &SimDisk,
    scenario: &TieredScenario,
) -> Result<u64, String> {
    let mut agreed: Option<u64> = None;
    for cell in 0..usize::from(scenario.cells) {
        let mut probe = MiniClient::connect(node, cell);
        let use_ns: &[&[u8]] = &[b"INF.NS", b"USE", NS_NAME];
        match probe.call(node, rng, clock, disk, scenario.step_ns_max, use_ns) {
            Ok(Some(ok)) if ok == b"+OK\r\n" => {}
            other => return Err(format!("USE on cell {cell} answered {other:?}")),
        }
        let dbsize: &[&[u8]] = &[b"DBSIZE"];
        let n = match probe.call(node, rng, clock, disk, scenario.step_ns_max, dbsize) {
            Ok(Some(reply)) if reply.starts_with(b":") => {
                String::from_utf8_lossy(&reply[1..]).trim().parse::<u64>().unwrap_or(0)
            }
            other => return Err(format!("DBSIZE on cell {cell} answered {other:?}")),
        };
        match agreed {
            None => agreed = Some(n),
            Some(first) if first == n => {}
            Some(first) => {
                return Err(format!(
                    "DBSIZE VIOLATION: cell {cell} answered {n}, cell 0 answered {first} — a \
                     namespace-bound DBSIZE is node-wide on every cell"
                ));
            }
        }
    }
    Ok(agreed.unwrap_or(0))
}

/// The batch-33 engagement witnesses of one node life, summed over
/// cells: checkpoint staging downgrades (the `EINVAL` arm) and sections
/// sealed for the section bound (the section-bound arm). Folded into
/// the report before every cut — the counters are life-scoped.
pub(super) fn ckpt_witness(node: &Node, cells: u16) -> (u64, u64) {
    (0..usize::from(cells)).fold((0, 0), |acc, cell| {
        let s = node.plane(cell).durable_stats();
        (
            acc.0 + s.as_ref().map_or(0, |s| s.ckpt_io_mode_downgrades),
            acc.1 + s.as_ref().map_or(0, |s| s.ckpt_bound_splits),
        )
    })
}

pub(super) fn note_ckpt_witness(node: &Node, cells: u16, report: &mut TieredNodeReport) {
    let (downgrades, splits) = ckpt_witness(node, cells);
    report.ckpt_downgrades += downgrades;
    report.ckpt_bound_splits += splits;
}

/// `INFO tiering` fields summed over every cell (the section is
/// cell-scoped), one value per key in `keys`' order.
pub(super) fn info_sum(
    node: &mut Node,
    rng: &mut SplitMix64,
    clock: &Rc<VirtualClock>,
    disk: &SimDisk,
    scenario: &TieredScenario,
    keys: &[&str],
) -> Result<Vec<u64>, String> {
    let mut totals = vec![0u64; keys.len()];
    for cell in 0..usize::from(scenario.cells) {
        let mut probe = MiniClient::connect(node, cell);
        let text = info_tiering(&mut probe, node, rng, clock, disk, scenario.step_ns_max)
            .map_err(|err| format!("INFO on cell {cell}: {err}"))?;
        for (i, key) in keys.iter().enumerate() {
            totals[i] += info_field(&text, key);
        }
    }
    Ok(totals)
}

/// Every key one `SCAN` walk names (the at-least-once contract;
/// duplicates are legal and kept), asked of **every** cell — and each
/// cell's walk must be complete **by itself**. Review of 2026-08-30
/// (§5.5): this helper used to perform the per-cell fan-out itself and
/// union the results, which encoded C1 (a namespace-bound `SCAN`
/// serving one cell of `cells`) as correct behaviour by construction.
/// Since the C1 fix the server scatters the walk (`ScatterScope::Ns`),
/// so the oracle now demands the C1 contract instead of doing the
/// server's work for it: a cell whose enumeration's key **set**
/// disagrees with cell 0's is a violation (the `dbsize_sum` shape).
/// Returns cell 0's enumeration.
pub(super) fn scan_all_keys(
    node: &mut Node,
    rng: &mut SplitMix64,
    clock: &Rc<VirtualClock>,
    disk: &SimDisk,
    scenario: &TieredScenario,
    report: &mut TieredNodeReport,
) -> Result<Vec<Vec<u8>>, String> {
    walk_cells(node, rng, clock, disk, scenario, report, 0).map(|(keys, _)| keys)
}

/// The pages one cell's walk gave the batching oracle.
#[derive(Copy, Clone, Debug)]
pub(super) struct WalkPages {
    /// Pages it judged.
    pub(super) judged: u64,
    /// Of those, the batched ones with a step or more for each read.
    pub(super) slow: u64,
}

/// [`scan_all_keys`], with each page's command whole at its cell only
/// `held_steps` steps after its send (0: as the net delivers it), and what
/// each cell's walk gave the oracle, by cell.
pub(super) fn walk_cells(
    node: &mut Node,
    rng: &mut SplitMix64,
    clock: &Rc<VirtualClock>,
    disk: &SimDisk,
    scenario: &TieredScenario,
    report: &mut TieredNodeReport,
    held_steps: u64,
) -> Result<(Vec<Vec<u8>>, Vec<WalkPages>), String> {
    struct FirstWalk {
        keys: Vec<Vec<u8>>,
        set: BTreeSet<Vec<u8>>,
    }
    // The namespace's `CREATE` (`MEM-BUDGET 3mb`) sets no `COLD-READ-QD`, so
    // each cell's cold host runs at a budget-only spec's.
    let qd = u64::from(inf_store::TierSpec::for_budget(3 << 20).cold_read_qd);
    assert!(
        SCAN_ORACLE_READS_MIN >= 2 * SCAN_PAGE_SLOTS.div_ceil(qd),
        "the SCAN batching floor ({SCAN_ORACLE_READS_MIN} reads) is under twice the rounds of a \
         page of {SCAN_PAGE_SLOTS} slots at a QD of {qd}: derive it again for this QD"
    );
    let mut first: Option<FirstWalk> = None;
    let mut pages = Vec::new();
    for cell in 0..usize::from(scenario.cells) {
        let (judged, slow) = (report.scan_pages_judged, report.scan_pages_slow);
        let keys = walk_cell(node, rng, clock, disk, scenario, report, cell, held_steps)?;
        pages.push(WalkPages {
            judged: report.scan_pages_judged - judged,
            slow: report.scan_pages_slow - slow,
        });
        let set: BTreeSet<Vec<u8>> = keys.iter().cloned().collect();
        match &first {
            None => first = Some(FirstWalk { keys, set }),
            Some(walk) if walk.set == set => {}
            Some(walk) => {
                return Err(format!(
                    "SCAN VIOLATION: cell {cell} enumerated {} distinct keys, cell 0 \
                     enumerated {} — a namespace-bound SCAN walk is node-complete on \
                     every cell (review 2026-08-30 C1)",
                    set.len(),
                    walk.set.len()
                ));
            }
        }
    }
    Ok((first.map(|walk| walk.keys).unwrap_or_default(), pages))
}

/// One cell's `SCAN` walk, its pages of [`SCAN_PAGE_SLOTS`] each judged by the
/// batching oracle as they answer: every key it names, in its order.
#[allow(clippy::too_many_arguments)] // one call site's plumbing, like MiniClient::call
fn walk_cell(
    node: &mut Node,
    rng: &mut SplitMix64,
    clock: &Rc<VirtualClock>,
    disk: &SimDisk,
    scenario: &TieredScenario,
    report: &mut TieredNodeReport,
    cell: usize,
    held_steps: u64,
) -> Result<Vec<Vec<u8>>, String> {
    let mut probe = MiniClient::connect(node, cell);
    let use_ns: &[&[u8]] = &[b"INF.NS", b"USE", NS_NAME];
    match probe.call(node, rng, clock, disk, scenario.step_ns_max, use_ns) {
        Ok(Some(ok)) if ok == b"+OK\r\n" => {}
        other => return Err(format!("USE on cell {cell} answered {other:?}")),
    }
    let count_text = SCAN_PAGE_SLOTS.to_string();
    let mut keys = Vec::new();
    let mut cursor = 0u64;
    for _ in 0..4096 {
        let cursor_text = cursor.to_string();
        let scan: &[&[u8]] = &[b"SCAN", cursor_text.as_bytes(), b"COUNT", count_text.as_bytes()];
        // F-L17-13 (L3): a page that resolves K cold slots must not
        // put them at its cell's device one read a driver entry, the shape
        // of a page that awaits each key before it names the next (ADR-0208
        // D3). The scrapes of the cell's `INFO tiering` around the page are
        // its guard steps: a read the device takes in one, or before the
        // cell holds the whole command, is another reader's. Their intent
        // count is the cell's, and judges nothing.
        let at_guard = node.cell_tier_reads(cell);
        let cold_before = info_tiering(&mut probe, node, rng, clock, disk, scenario.step_ns_max)
            .map(|t| info_field(&t, "cold_reads_enqueued"))?;
        let guard_before = node.cell_tier_reads(cell) - at_guard;
        let stalled = || format!("SCAN on cell {cell} stalled after {STALL_STEPS} steps");
        let page = probe
            .round_trip(node, rng, clock, disk, scenario.step_ns_max, scan, held_steps)
            .map_err(|e| format!("SCAN on cell {cell}: {e}"))?
            .ok_or_else(stalled)?;
        let at_reply = node.cell_tier_reads(cell);
        let cold = info_tiering(&mut probe, node, rng, clock, disk, scenario.step_ns_max)
            .map(|t| info_field(&t, "cold_reads_enqueued"))?
            .saturating_sub(cold_before);
        let guard_after = node.cell_tier_reads(cell) - at_reply;
        if cold > 0 {
            report.scan_cold_pages += 1;
            report.scan_cold_reads += cold;
        }
        let reads = PageReads::around(guard_before, &page, guard_after);
        count_page(report, cell, cursor, cold, reads);
        let slow = page.steps >= reads.cell_reads;
        report.scan_pages_slow += u64::from(slow && judge(reads) == PageVerdict::Batched);
        let (next, named) = parse_scan_reply(&page.reply)
            .ok_or_else(|| format!("SCAN on cell {cell}: unparsable {}", preview(&page.reply)))?;
        keys.extend(named);
        cursor = next;
        if cursor == 0 {
            break;
        }
    }
    Ok(keys)
}

/// `*2 $cursor *N $key…` → `(cursor, keys)`; `None` on any other shape.
fn parse_scan_reply(reply: &[u8]) -> Option<(u64, Vec<Vec<u8>>)> {
    fn line(rest: &mut &[u8]) -> Option<Vec<u8>> {
        let end = rest.windows(2).position(|w| w == b"\r\n")?;
        let out = rest[..end].to_vec();
        *rest = &rest[end + 2..];
        Some(out)
    }
    fn bulk_item(rest: &mut &[u8]) -> Option<Vec<u8>> {
        let head = line(rest)?;
        let len: usize = std::str::from_utf8(head.strip_prefix(b"$")?).ok()?.parse().ok()?;
        if rest.len() < len + 2 {
            return None;
        }
        let out = rest[..len].to_vec();
        *rest = &rest[len + 2..];
        Some(out)
    }
    let mut rest = reply;
    if line(&mut rest)? != b"*2" {
        return None;
    }
    let cursor: u64 = std::str::from_utf8(&bulk_item(&mut rest)?).ok()?.parse().ok()?;
    let count_line = line(&mut rest)?;
    let count: usize = std::str::from_utf8(count_line.strip_prefix(b"*")?).ok()?.parse().ok()?;
    let mut keys = Vec::with_capacity(count);
    for _ in 0..count {
        keys.push(bulk_item(&mut rest)?);
    }
    Some((cursor, keys))
}

/// The tier reads one walk page's cell took around and after the page. Each
/// is the cell's: the sim driver's count carries no owner.
#[derive(Copy, Clone, Debug)]
struct PageReads {
    /// Reads in the scrape before the page, from its send until the cell
    /// held the whole command, and in the scrape after its reply. None can
    /// be the page's: it has enqueued nothing before the cell parses it, and
    /// it answers only once every read it awaited is delivered.
    cell_reads_outside: u64,
    /// Reads after the cell held the whole command, through the reply.
    cell_reads: u64,
    /// The steps among those in which the driver took a read or more.
    cell_read_steps: u64,
}

impl PageReads {
    /// A page's readings from its round trip and the scrapes around it: the
    /// reads in the scrape before it, the round trip's before the cell held
    /// the whole command and the scrape's after it are each another reader's.
    fn around(guard_before: u64, page: &RoundTrip, guard_after: u64) -> PageReads {
        PageReads {
            cell_reads_outside: guard_before + page.cell_reads_before + guard_after,
            cell_reads: page.cell_reads,
            cell_read_steps: page.cell_read_steps,
        }
    }
}

/// What the batching oracle makes of one page.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum PageVerdict {
    /// Fewer reads than the floor: not judged, whoever else read.
    UnderFloor,
    /// The floor's reads beside another reader at the device: not judged,
    /// and counted as set aside.
    SetAside,
    /// Judged: some driver entry took two reads or more.
    Batched,
    /// Judged: every entry that took a read took exactly one.
    Violation,
}

/// The `SCAN` batching oracle's verdict on one page's readings (ADR-0208
/// D2, D3): a page no other reader met at its cell's device, with
/// [`SCAN_ORACLE_READS_MIN`] reads or more, is a violation when every entry
/// that took a read took exactly one. A chunk of intents enqueued before the
/// page suspends reaches the device at one entry, so a batched page shares
/// an entry between two reads somewhere.
fn judge(reads: PageReads) -> PageVerdict {
    assert!(
        reads.cell_read_steps <= reads.cell_reads,
        "a read step takes one tier read or more: {reads:?}"
    );
    if reads.cell_reads < SCAN_ORACLE_READS_MIN {
        PageVerdict::UnderFloor
    } else if reads.cell_reads_outside > 0 {
        PageVerdict::SetAside
    } else if reads.cell_read_steps < reads.cell_reads {
        PageVerdict::Batched
    } else {
        PageVerdict::Violation
    }
}

/// Counts one page's verdict in the run's report. A violation's line names
/// the page and its readings, and the cell's intents across the page for its
/// diagnosis.
fn count_page(
    report: &mut TieredNodeReport,
    cell: usize,
    cursor: u64,
    cold: u64,
    reads: PageReads,
) {
    match judge(reads) {
        PageVerdict::UnderFloor => {}
        PageVerdict::SetAside => report.scan_pages_set_aside += 1,
        PageVerdict::Batched => report.scan_pages_judged += 1,
        PageVerdict::Violation => {
            report.scan_pages_judged += 1;
            report.scan_pages_violating += 1;
            let PageReads { cell_reads, cell_read_steps, .. } = reads;
            report.violations.push(
                Clause::here(),
                format!(
                    "SCAN BATCHING VIOLATION: cell {cell} page at cursor {cursor}: its device took \
                 {cell_reads} tier reads in {cell_read_steps} entries, one a read \
                 (scan-one-read-an-entry; {cold} intents on the cell across the page) — one \
                 device round trip per \
                 key, never a batch (F-L17-13, L3 / ADR-0055 D1)"
                ),
            );
        }
    }
}

pub(super) fn info_field(text: &str, key: &str) -> u64 {
    text.lines()
        .find_map(|line| line.strip_prefix(key).and_then(|rest| rest.strip_prefix(':')))
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

/// ADR-0174 D6's node fold of the reboot's tiered replay, from one cell's
/// `INFO persistence` (the `recover_node_tier_` lines are the node's, so
/// one cell answers for all): demote steps, tier bytes written, barriers,
/// files sealed, settle reads, deletes verified, the largest step charge.
pub(super) fn boot_tier_fold(
    client: &mut MiniClient,
    node: &mut Node,
    rng: &mut SplitMix64,
    clock: &Rc<VirtualClock>,
    disk: &SimDisk,
    scenario: &TieredScenario,
) -> Result<[u64; 7], String> {
    let text = info_section(client, node, rng, clock, disk, scenario.step_ns_max, b"persistence")?;
    Ok([
        "recover_node_tier_demote_steps",
        "recover_node_tier_bytes_written",
        "recover_node_tier_barriers",
        "recover_node_tier_files_sealed",
        "recover_node_tier_settle_reads",
        "recover_node_tier_deletes_verified",
        "recover_node_tier_step_charge_bytes_max",
    ]
    .map(|field| info_field(&text, field)))
}

/// `INFO tiering` through a [`MiniClient`], bulk payload decoded to text.
#[allow(clippy::too_many_arguments)] // one call site's plumbing, like MiniClient::call
pub(super) fn info_tiering(
    client: &mut MiniClient,
    node: &mut Node,
    rng: &mut SplitMix64,
    clock: &Rc<VirtualClock>,
    disk: &inf_server::SimDisk,
    step_ns_max: u64,
) -> Result<String, String> {
    info_section(client, node, rng, clock, disk, step_ns_max, b"tiering")
}

/// One `INFO` section through a [`MiniClient`], decoded to text.
#[allow(clippy::too_many_arguments)] // one call site's plumbing, like MiniClient::call
pub(super) fn info_section(
    client: &mut MiniClient,
    node: &mut Node,
    rng: &mut SplitMix64,
    clock: &Rc<VirtualClock>,
    disk: &inf_server::SimDisk,
    step_ns_max: u64,
    section: &[u8],
) -> Result<String, String> {
    let name = String::from_utf8_lossy(section).into_owned();
    let reply = client
        .call(node, rng, clock, disk, step_ns_max, &[b"INFO", section])
        .map_err(|e| format!("INFO {name}: {e}"))?
        .ok_or_else(|| format!("INFO {name} stalled"))?;
    if !reply.starts_with(b"$") {
        return Err(format!("INFO {name} answered {}", preview(&reply)));
    }
    let header =
        reply.windows(2).position(|w| w == b"\r\n").ok_or_else(|| "INFO framing".to_string())?;
    Ok(String::from_utf8_lossy(&reply[header + 2..reply.len() - 2]).into_owned())
}

/// Boots the node on the surviving image and steps it until every cell is
/// ready (the phase-4 reboot loop without the mid-recovery second cut).
pub(super) fn reboot_until_ready(
    harness: &DurableScenario,
    disk: &SimDisk,
    clock: &Rc<VirtualClock>,
    observer: &TraceObserver,
    rng: &mut SplitMix64,
    report: &mut TieredNodeReport,
    step_ns_max: u64,
) -> Result<Node, String> {
    let mut node = boot(harness, PathBuf::from("node"), disk, clock, observer)
        .map_err(|err| format!("boot refused: {err}"))?;
    let mut steps = 0u64;
    while !node.ready() {
        steps += 1;
        report.scheduler_steps += 1;
        if let Err(err) = node.step(rng, clock, disk, step_ns_max) {
            return Err(format!("recovery failed: {err}"));
        }
        if steps > STALL_STEPS {
            report.stalled = true;
            return Err("recovery stalled".to_string());
        }
    }
    Ok(node)
}

/// Files under `shard-*/ns-{ns}/cold/` in the disk image.
pub(super) fn tier_residue_files(disk: &SimDisk, ns: u32) -> usize {
    let needle = format!("ns-{ns}/cold/");
    disk.image().iter().filter(|(path, _)| path.to_string_lossy().contains(&needle)).count()
}

pub(super) fn finish(
    mut report: TieredNodeReport,
    observer: &TraceObserver,
    clock: &Rc<VirtualClock>,
) -> TieredNodeReport {
    if report.dir_open_fault_arm {
        report.dir_open_faults_fired =
            inf_foundation::fault::fired(inf_log::fault::TIER_DIR_OPEN_FAIL);
        inf_foundation::fault::disarm(inf_log::fault::TIER_DIR_OPEN_FAIL);
        if report.dir_open_faults_fired == 0 {
            report.violations.push(
                Clause::here(),
                "DIR-OPEN FAULT ROW VACUOUS: the point was armed and no tier file was created"
                    .to_owned(),
            );
        }
    }
    report.trace = observer.trace_bytes();
    report.trace_hash = hash64(&report.trace, 0x71E7);
    report.sim_seconds = clock.now().0.saturating_sub(1) as f64 / 1e9;
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The batching oracle's verdict table, at 0, 1, 15, 16 and 17 tier reads
    /// after the cell held the whole command: under the floor nothing is
    /// judged; at it, another reader sets the page aside, an entry of two
    /// reads is batched, and one read an entry is the violation.
    #[test]
    fn judge_answers_each_row_of_its_table() {
        use PageVerdict::{Batched, SetAside, UnderFloor, Violation};
        // (cell_reads_outside, cell_reads, cell_read_steps, verdict)
        let rows = [
            (0, 0, 0, UnderFloor),
            (1, 0, 0, UnderFloor),
            (0, 1, 1, UnderFloor),
            (1, 1, 1, UnderFloor),
            (0, 15, 15, UnderFloor),
            (0, 15, 14, UnderFloor),
            (1, 15, 15, UnderFloor),
            (1, 15, 14, UnderFloor),
            (0, 16, 16, Violation),
            (0, 16, 15, Batched),
            (0, 16, 1, Batched),
            (1, 16, 16, SetAside),
            (1, 16, 15, SetAside),
            (0, 17, 17, Violation),
            (0, 17, 16, Batched),
            (1, 17, 17, SetAside),
            (1, 17, 16, SetAside),
        ];
        for (outside, cell_reads, cell_read_steps, verdict) in rows {
            let reads = PageReads { cell_reads_outside: outside, cell_reads, cell_read_steps };
            assert_eq!(judge(reads), verdict, "{reads:?}");
        }
    }

    /// The report counts each verdict once, where its run reads it: a
    /// violating page is judged and violating, with one line that names the
    /// page and carries the oracle's token; a batched page is judged alone;
    /// a page beside another reader is set aside; under the floor, nothing.
    #[test]
    fn count_page_counts_each_verdict_where_the_run_reads_it() {
        let reads = |outside, cell_reads, cell_read_steps| PageReads {
            cell_reads_outside: outside,
            cell_reads,
            cell_read_steps,
        };
        let counts = |report: &TieredNodeReport| {
            (
                report.scan_pages_judged,
                report.scan_pages_violating,
                report.scan_pages_set_aside,
                report.violations.len(),
            )
        };
        let mut report = TieredNodeReport::default();
        count_page(&mut report, 2, 7, 3, reads(0, 16, 16));
        assert_eq!(counts(&report), (1, 1, 0, 1), "a violating page");
        let line = report.violations.first().expect("the violation's line");
        assert!(line.contains("scan-one-read-an-entry"), "the oracle's token: {line}");
        assert!(line.contains("cell 2 page at cursor 7"), "the page named: {line}");
        count_page(&mut report, 2, 8, 3, reads(0, 16, 15));
        assert_eq!(counts(&report), (2, 1, 0, 1), "a batched page");
        count_page(&mut report, 2, 9, 3, reads(1, 16, 16));
        assert_eq!(counts(&report), (2, 1, 1, 1), "a page set aside");
        count_page(&mut report, 2, 0, 0, reads(0, 15, 15));
        assert_eq!(counts(&report), (2, 1, 1, 1), "a page under the floor");
    }

    /// Each of a page's three outside terms alone sets a one-read-an-entry
    /// page aside: a reading that dropped any of them would judge another
    /// reader's reads as the page's.
    #[test]
    fn each_outside_term_alone_sets_the_page_aside() {
        let page = |cell_reads_before| RoundTrip {
            reply: Vec::new(),
            cell_reads_before,
            cell_reads: 16,
            cell_read_steps: 16,
            steps: 16,
        };
        // (guard before, the round trip's before, guard after, verdict)
        let rows = [
            (0, 0, 0, PageVerdict::Violation),
            (1, 0, 0, PageVerdict::SetAside),
            (0, 1, 0, PageVerdict::SetAside),
            (0, 0, 1, PageVerdict::SetAside),
        ];
        for (guard_before, before, guard_after, verdict) in rows {
            let reads = PageReads::around(guard_before, &page(before), guard_after);
            assert_eq!(judge(reads), verdict, "{reads:?}");
        }
    }

    /// A read step takes one read or more, so readings with more read steps
    /// than reads are no page's: the verdict refuses them.
    #[test]
    #[should_panic(expected = "a read step takes one tier read or more")]
    fn judge_refuses_more_read_steps_than_reads() {
        let _ = judge(PageReads { cell_reads_outside: 0, cell_reads: 16, cell_read_steps: 17 });
    }
}
