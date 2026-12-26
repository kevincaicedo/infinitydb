//! The control thread (ADR-0015 D3): its spawn, its receive side and its
//! loop, in which every iteration is the retirement worker's (ADR-0156 D3):
//! at most one catalog message, the wait on the one-slot wake only after a
//! whole empty circuit of the worker's lanes, then a pass.

use std::path::{Path, PathBuf};
use std::sync::Arc;
// denylist-allow: the control thread's channel and one-slot wake (ADR-0015 D3), received here only.
use std::sync::mpsc;
use std::time::Duration;

use inf_log::fs::SegmentFs;
use inf_runtime::lines::{self, LINE_LATE, say};
use inf_store::{DurableCatalog, ReplayFindings};

use super::ControlBootRefused;
use super::{
    CatalogWriter, CellRecoverySlot, CellWake, CkptSpace, ControlHandle, ControlMsg, ControlParts,
    ControlQueue, DROPPED_NS_MAX, FinalClose, RecoveredResidue, RecoveryBoard, RetireWorker,
    SpawnedControl, WorkerInbox,
};

/// [`spawn`](super::spawn) over an explicit issuance space — the A1.5 headroom seam for
/// tests. Returns the handle, the boot's checkpoint issuers and the cells'
/// parts.
///
/// # Errors
/// As [`spawn`](super::spawn).
pub fn spawn_in<F: SegmentFs + Send + 'static>(
    fs: F,
    data_dir: PathBuf,
    seed: &DurableCatalog,
    space: CkptSpace,
    start_unix_ms: u64,
    cell_wake: Option<CellWake>,
) -> Result<SpawnedControl<F::File>, ControlBootRefused>
where
    F::File: FinalClose + Send,
{
    let cells = space.cells.get();
    let parts = ControlHandle::new_parts::<F::File>(seed.found(), space, start_unix_ms)?;
    let ControlParts { handle, rx, wake, writer, issuers, mut worker, parts } = parts;
    let booked = writer.tombstones.len();
    if booked > DROPPED_NS_MAX {
        say(format!(
            "control: {booked} drop tombstones at boot, over the cap of {DROPPED_NS_MAX}: a \
             durable CREATE or DROP waits until the book drains below it (ceiling {booked})"
        ));
    }
    if let Some(cell_wake) = cell_wake {
        worker.set_cell_wake(cell_wake);
    }
    let board = Arc::clone(&handle.recovery);
    let mut inbox = ThreadInbox { queue: ControlQueue::new(rx), wake, booting: true, gone: false };
    // denylist-allow: the control thread itself (ADR-0015 D3) - the slow plane, never a cell.
    std::thread::Builder::new()
        .name("inf-control".into())
        .spawn(move || {
            // This thread is detached (the JoinHandle drops below): a
            // swallowed unwind would leave cells serving with catalog
            // persistence, checkpoint epochs, and delegated unlinks
            // silently dead — the ADR-0026 D2 class. Same boundary as
            // the cell threads (M2.5-S01/S16): panic ⇒ loud process exit.
            let body = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                let mut loop_state = ControlLoop { writer, worker };
                control_main(&fs, &data_dir, &board, &mut inbox, cells, &mut loop_state);
            }));
            if body.is_err() {
                // The hook has said the panic.
                lines::end(
                    101,
                    "infinityd: control thread panicked — fail-stop".to_owned(),
                    LINE_LATE,
                );
            }
        })
        .expect("spawn control thread");
    Ok((handle, issuers, parts))
}

/// The control thread's receive side (ADR-0156 D3): the channel's messages
/// and the worker's one-slot wake, waited on only by the worker's turn,
/// with a timeout while the boot narrates.
struct ThreadInbox {
    queue: ControlQueue,
    wake: mpsc::Receiver<()>,
    booting: bool,
    gone: bool,
}

impl WorkerInbox for ThreadInbox {
    type Msg = ControlMsg;

    fn try_recv(&mut self) -> Option<ControlMsg> {
        match self.queue.try_recv() {
            Ok(msg) => Some(msg),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.gone = true;
                None
            }
        }
    }

    fn wait(&mut self) {
        if self.gone {
            return;
        }
        if self.booting {
            // The boot's narration keeps its 100 ms cadence.
            let _ = self.wake.recv_timeout(Duration::from_millis(100));
        } else if self.wake.recv().is_err() {
            self.gone = true;
        }
    }

    fn disconnected(&self) -> bool {
        self.gone
    }
}

/// What the control thread's loop owns: the catalog writer and the
/// retirement worker.
struct ControlLoop<J> {
    writer: CatalogWriter,
    worker: RetireWorker<J>,
}

/// The control thread's message loop + boot narration (M2-S15/M2.5-S01),
/// extracted so [`spawn_in`] can wrap it in the panic fail-stop boundary. Each
/// iteration is the retirement worker's ([`RetireWorker::iterate`]): at
/// most one message, the wait only after a whole empty circuit, a pass.
fn control_main<F: SegmentFs>(
    fs: &F,
    data_dir: &Path,
    board: &Arc<RecoveryBoard>,
    inbox: &mut ThreadInbox,
    cells: u16,
    state: &mut ControlLoop<F::File>,
) where
    F::File: FinalClose,
{
    {
        let ControlLoop { writer, worker } = state;
        let mut handle = |msg, inbox: &mut ThreadInbox| {
            super::handle_msg(writer, data_dir, msg, &mut inbox.queue);
        };
        // Boot narration (M2-S15): until every cell reports ready, the
        // worker's wait times out at 100 ms and each iteration prints
        // per-cell ready lines + a periodic aggregate progress line
        // (segments/bytes/ETA). Log-line clocks are ambient wall time —
        // control-plane narration only, never oracle input (those ride the
        // injected clocks).
        let mut announced = vec![false; usize::from(cells)];
        #[allow(
            clippy::disallowed_methods,
            reason = "clock: control-thread boot narration, never oracle input (ADR-0015 D3)"
        )]
        // denylist-allow: boot-narration wall clock on the control thread, never oracle input.
        let boot_started = std::time::Instant::now();
        let mut next_progress = boot_started + Duration::from_secs(1);
        while !announce_new(board, &mut announced, |cell| announce_ready(board, cell)) {
            if worker.iterate(inbox, fs, &mut handle) {
                return;
            }
            #[allow(
                clippy::disallowed_methods,
                reason = "clock: control-thread boot narration, never oracle input (ADR-0015 D3)"
            )]
            // denylist-allow: boot-narration wall clock on the control thread, never oracle input.
            let now = std::time::Instant::now();
            if now >= next_progress && !board.all_ready() {
                next_progress = now + Duration::from_secs(1);
                narrate_progress(board, cells, boot_started);
            }
        }
        #[allow(
            clippy::disallowed_methods,
            reason = "clock: control-thread boot narration, never oracle input (ADR-0015 D3)"
        )]
        let boot_ms = boot_started.elapsed().as_millis();
        say(format!(
            "control: recovery complete — {} cells serving ({boot_ms} ms)",
            board.cell_count()
        ));
        inbox.booting = false;
        while !worker.iterate(inbox, fs, &mut handle) {}
        // Channel closed = node shutdown; nothing to flush (every
        // acked DDL already persisted before its reply).
    }
}

/// What a boot's document replay met that no log of this build holds, for its
/// recovered line (ADR-0043 A1.5): empty when it met none.
fn document_findings(findings: &ReplayFindings) -> String {
    let ReplayFindings {
        rebased_docs,
        merged_docs,
        unfit_deltas,
        dropped_deltas,
        read_keys,
        dropped_keys,
    } = findings;
    let mut said = String::new();
    if rebased_docs + merged_docs + unfit_deltas > 0 {
        said = format!(
            ", the log of an earlier build that restarted: its document patches are applied in \
             the log's order, on {rebased_docs} dated documents one version on, on {merged_docs} \
             with a patch that build had stopped serving, {unfit_deltas} later patches changing \
             nothing beside it (ADR-0043 A1.3), first keys {}; start no earlier build on this \
             data directory again",
            keys_named(read_keys)
        );
    }
    if *dropped_deltas > 0 {
        said.push_str(&format!(
            ", {dropped_deltas} acknowledged document patches DROPPED (ADR-0043 A1.4), \
             first keys {}",
            keys_named(dropped_keys)
        ));
    }
    said
}

/// A client's keys as one line of text: quoted, every control byte escaped.
fn keys_named(keys: &[Vec<u8>]) -> String {
    let named: Vec<String> =
        keys.iter().map(|key| format!("{:?}", String::from_utf8_lossy(key))).collect();
    named.join(" ")
}

/// Announces each cell that turned ready since the last call, once. True when
/// the node was ready ahead of the call: every cell has its line then.
fn announce_new(
    board: &RecoveryBoard,
    announced: &mut [bool],
    mut announce: impl FnMut(usize),
) -> bool {
    // Read ahead of the lines: a cell that turns ready behind this read, its
    // slot passed already, has its line in the next turn.
    let all_ready = board.all_ready();
    for (cell, seen) in announced.iter_mut().enumerate() {
        if !*seen && board.slot(cell as u16).ready() {
            *seen = true;
            announce(cell);
        }
    }
    all_ready
}

/// One cell's recovered line (M2-S15): its segments, bytes, records, its
/// torn tail and recycled residue, and its phases' times.
fn announce_ready(board: &RecoveryBoard, cell: usize) {
    let slot = board.slot(cell as u16);
    let (_, total) = slot.bytes();
    let (segs, _) = slot.segments();
    let mut torn = slot
        .torn_truncated_at()
        .map_or(String::new(), |lsn| format!(", torn tail truncated at {lsn}"));
    match slot.frames_discarded() {
        0 => {}
        1 => torn.push_str(", 1 whole frame behind it discarded"),
        frames => torn.push_str(&format!(", {frames} whole frames behind it discarded")),
    }
    let residue = slot.residue();
    let recycled = if residue == RecoveredResidue::default() {
        String::new()
    } else {
        format!(
            ", recycled residue: {} segment stops, {} slacks (ADR-0090)",
            residue.segment_residue_stops, residue.recycled_residue_slacks
        )
    };
    let (ns, bytes) = slot.phases();
    let ms = |i: usize| ns[i] as f64 / 1e6;
    let unknown = match slot.records_skipped_unknown_ns() {
        0 => String::new(),
        n => format!(
            ", {n} records of untombstoned unknown namespaces skipped \
             (foreign log or corruption — ADR-0103 D4)"
        ),
    };
    let documents = slot.doc_findings().map_or_else(String::new, document_findings);
    say(format!(
        "control: cell {cell} recovered ({segs} segments, {total} bytes, {} \
         records{torn}{recycled}{unknown}{documents}; phases ms: start {:.1}, ckpt {:.1} \
         [{} B], replay {:.1} [{} B], audit {:.1} [{} B], finish {:.1}, \
         total {:.1})",
        slot.records(),
        ms(0),
        ms(1),
        bytes[0],
        ms(2),
        bytes[1],
        ms(3),
        bytes[2],
        ms(4),
        ns.iter().sum::<u64>() as f64 / 1e6,
    ));
}

/// The cells still booting that have not read how much their logs hold.
fn unsized_cells(board: &RecoveryBoard, cells: u16) -> usize {
    (0..cells)
        .map(|cell| board.slot(cell))
        .filter(|slot| !slot.ready() && slot.bytes().1 == 0)
        .count()
}

/// What the boot has replayed. A share and an estimate are of a whole that is
/// known: neither is given while a cell still booting has not read how much
/// its log holds (`unsized_cells`), nor an estimate before the first byte.
fn replayed(done: u64, total: u64, unsized_cells: usize, elapsed_s: f64) -> String {
    if unsized_cells > 0 {
        return format!("{done}/{total} bytes, {unsized_cells} cells yet to size their logs");
    }
    if total == 0 {
        return "no log to replay".into();
    }
    let share = done as f64 * 100.0 / total as f64;
    if done == 0 {
        return format!("{done}/{total} bytes ({share:.1}%), eta unknown");
    }
    let eta = (elapsed_s * total.saturating_sub(done) as f64 / done as f64).ceil();
    format!("{done}/{total} bytes ({share:.1}%), eta {eta:.0}s")
}

/// The boot's aggregate progress line (segments/bytes/ETA) and, after 5 s,
/// each cell not yet ready with the phase it published.
fn narrate_progress(board: &RecoveryBoard, cells: u16, boot_started: std::time::Instant) {
    let (done, total) = board.bytes();
    #[allow(
        clippy::disallowed_methods,
        reason = "clock: boot narration, never oracle input (ADR-0015 D3)"
    )]
    let elapsed = boot_started.elapsed().as_secs_f64();
    say(format!(
        "control: recovery {}/{} cells ready, {}",
        board.ready_cells(),
        board.cell_count(),
        replayed(done, total, unsized_cells(board, cells), elapsed),
    ));
    // Stuck-cell narration (M2.5-S01): after 5 s, name each
    // not-ready cell and the phase it published before its
    // current step — the ADR-0022 D7 wedge signature was a
    // silent cell; a stalled boot must say where it stalled.
    if elapsed >= 5.0 {
        for cell in 0..cells {
            let slot = board.slot(cell);
            if !slot.ready() {
                let (done, total) = slot.bytes();
                say(format!(
                    "control: cell {cell} not ready — in {} ({done}/{total} bytes) for \
                         {elapsed:.0}s",
                    CellRecoverySlot::phase_name(slot.phase()),
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::RecoveredTail;

    /// A boot that has read no log's size is not done: no `100.0%` and no
    /// `eta 0s` before the whole is known, one cell's silence enough.
    #[test]
    fn a_boots_progress_claims_no_share_of_an_unknown_whole() {
        assert_eq!(replayed(0, 0, 4, 2.0), "0/0 bytes, 4 cells yet to size their logs");
        assert_eq!(replayed(50, 50, 1, 2.0), "50/50 bytes, 1 cells yet to size their logs");
        assert_eq!(replayed(0, 200, 0, 2.0), "0/200 bytes (0.0%), eta unknown");
        assert_eq!(replayed(50, 200, 0, 2.0), "50/200 bytes (25.0%), eta 6s");
        assert_eq!(replayed(200, 200, 0, 8.0), "200/200 bytes (100.0%), eta 0s");
        assert_eq!(replayed(0, 0, 0, 1.0), "no log to replay");
    }

    /// A cell counts as unsized until it says how much its log holds, or is
    /// ready with a log that held nothing.
    #[test]
    fn a_cell_that_published_no_total_is_not_sized() {
        let board = RecoveryBoard::new(3, 0);
        assert_eq!(unsized_cells(&board, 3), 3);
        board.slot(1).publish(0, 100, 0, 1);
        assert_eq!(unsized_cells(&board, 3), 2);
        turn_ready(&board, 0);
        assert_eq!(unsized_cells(&board, 3), 1);
        board.slot(2).publish(0, 1, 0, 1);
        assert_eq!(unsized_cells(&board, 3), 0);
    }
    use crate::recover::RecoverPhases;

    fn turn_ready(board: &RecoveryBoard, cell: u16) {
        let (tail, residue) = (RecoveredTail::default(), RecoveredResidue::default());
        board.slot(cell).mark_ready(0, tail, residue, RecoverPhases::default(), 0);
    }

    /// Each cell has its line once, whenever it turns ready: behind its own
    /// slot's read in a turn that announces another, or ahead of the first
    /// turn, where the control thread starts late.
    #[test]
    fn every_cell_has_its_recovered_line() {
        let board = RecoveryBoard::new(2, 0);
        let (mut announced, mut said) = ([false; 2], Vec::new());
        assert!(!announce_new(&board, &mut announced, |cell| said.push(cell)));
        turn_ready(&board, 1);
        let all = announce_new(&board, &mut announced, |cell| {
            said.push(cell);
            turn_ready(&board, 0);
        });
        assert!(!all, "cell 0 has no line yet");
        assert!(announce_new(&board, &mut announced, |cell| said.push(cell)));
        assert_eq!(said, [1, 0]);

        let (mut announced, mut said) = ([false; 2], Vec::new());
        assert!(announce_new(&board, &mut announced, |cell| said.push(cell)));
        assert_eq!(said, [0, 1]);
    }

    /// A boot that met nothing says nothing, a loss is said with its own keys,
    /// and no byte of a client's key ends the line or its quotes.
    #[test]
    fn the_boot_line_names_each_finding_with_its_keys() {
        assert_eq!(document_findings(&ReplayFindings::default()), "");
        let lost = ReplayFindings {
            dropped_deltas: 2,
            dropped_keys: vec![b"a\nb\"".to_vec(), vec![0xff, b'c']],
            ..ReplayFindings::default()
        };
        assert_eq!(
            document_findings(&lost),
            ", 2 acknowledged document patches DROPPED (ADR-0043 A1.4), \
             first keys \"a\\nb\\\"\" \"\u{fffd}c\""
        );
        let read = ReplayFindings {
            rebased_docs: 1,
            merged_docs: 2,
            unfit_deltas: 3,
            read_keys: vec![b"k:1".to_vec()],
            ..lost
        };
        let said = document_findings(&read);
        for part in [
            "on 1 dated documents one version on",
            "on 2 with a patch",
            "3 later patches changing nothing",
            "(ADR-0043 A1.3), first keys \"k:1\"; start no earlier build",
            "(ADR-0043 A1.4), first keys \"a",
        ] {
            assert!(said.contains(part), "{part:?} is not in {said:?}");
        }
        assert!(!said.contains('\n'), "{said:?}");
        for (rebased_docs, merged_docs, unfit_deltas) in [(1, 0, 0), (0, 1, 0), (0, 0, 1)] {
            let one =
                ReplayFindings { rebased_docs, merged_docs, unfit_deltas, ..Default::default() };
            let said = document_findings(&one);
            assert!(said.contains("an earlier build") && !said.contains("DROPPED"), "{said:?}");
        }
    }
}
