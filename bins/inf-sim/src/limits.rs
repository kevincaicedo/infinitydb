//! Bounds owned by the simulator. Every crossing names its behaviour here.

use inf_foundation::bounded::{Cap, CapFill};

/// Escaped bytes of one printed violation text, counted after control
/// characters are escaped (ADR-0234 D9). Owner: the driver's one line writer
/// (`driver::write_text`), which every single-run violation line, every
/// sweep results and stderr line and the panic hook's line go through.
/// Crossing: the escaped text is cut between two characters and outside an
/// escape, and ends ` … (<b> bytes not printed)`, `<b>` in escaped bytes.
pub const VIOLATION_TEXT_BYTES_MAX: usize = 2_048;

/// Violation entries a single run prints in raise order (ADR-0234 D9). Owner: the
/// single-seed driver, through `Violations::printed_lines`. Crossing: a
/// later entry is printed only as the first of its check and clause, and one
/// line counts the rest by check and clause. The run's list keeps every entry.
pub const VIOLATIONS_PRINTED_FIRST: usize = 5;

/// Bytes of one report's readings, the values beyond its hashes and its
/// verdict that a twin compares (ADR-0234 D1). Owner: the twin, whose const assertion
/// holds every report's readings type to it, so a sweep holds one run, two
/// hashes, a verdict and these bytes at a time. Crossing: none — a larger
/// readings type does not build.
pub const READINGS_BYTES_MAX: usize = 64;

/// Failing seeds a sweep shard run with `--out` copies to stderr. Owner:
/// the sweep driver. Crossing: the results file keeps every seed's line, and
/// one stderr line after the shard's last seed counts the rest and names
/// that file. A shard run without `--out` has no results file, so its
/// stderr is its record and takes every failing seed, each line cut by
/// `VIOLATION_TEXT_BYTES_MAX`.
pub const FAILING_SEEDS_PRINTED_MAX: u64 = 5;

/// Cold reads the steel thread's executor holds at once (ADR-0177 D2: no
/// task without a class): its one class, a `GET` whose tier read may
/// suspend. Owner: `steel::run`, which makes one at a time. Crossing: a
/// reserve past it panics the run, a harness defect.
pub const STEEL_GETS: Cap = Cap::entries::<8>("steel-gets", CapFill::Serving);

/// Writers the pressure leg's executor holds: its one class, a writer
/// storm, eight of which run for the leg's life. Owner:
/// `pressure::run_pressure_scenario`. Crossing: as [`STEEL_GETS`].
pub const PRESSURE_WRITERS: Cap = Cap::entries::<64>("pressure-writers", CapFill::Serving);

/// The pressure leg's wait nodes, under its stall gate: one for each slot of
/// [`PRESSURE_WRITERS`], each writer parking at most one wait (ADR-0177 D5).
/// Owner: `pressure::build_world`. Crossing: a wait finds no node, which the
/// leg's writer count never reaches.
pub const PRESSURE_WAIT_NODES: Cap =
    Cap::entries::<{ PRESSURE_WRITERS.entries_max() }>("pressure-wait-nodes", CapFill::Serving);

/// Cold `GET`s the cold storm's executor holds at once: its one class.
/// Owner: `coldstorm::run`, whose rounds keep at most this many in
/// flight. Crossing: as [`STEEL_GETS`].
pub const COLDSTORM_GETS: Cap = Cap::entries::<256>("coldstorm-gets", CapFill::Serving);

/// Slots a walk page asks for, its `SCAN … COUNT`. A page may hold more:
/// the index ends a page only after a whole home group, so a page holds up
/// to `SCAN_PAGE_SLOTS` − 1 slots and the slots one home group's walk emits.
/// Owner: the tiered scenario's `SCAN` walk. Crossing: the walk's entry
/// asserts that [`SCAN_ORACLE_READS_MIN`] is at least twice the cold-read
/// rounds of a page of this many slots at the namespace's QD cap, and fails
/// the run if not.
pub const SCAN_PAGE_SLOTS: u64 = 512;

/// Tier reads a page's cell's device must take after the cell holds the
/// whole command before the batching oracle judges the page (ADR-0208 D2).
/// A batched page enqueues a QD cap of intents a round, and a round reaches
/// the device at one driver entry, so a page whose every round merges into
/// one read puts as many reads as rounds there, one an entry. The floor is
/// twice the 8 rounds of a page of [`SCAN_PAGE_SLOTS`] at a QD of 64: the
/// second half is the overshoot's, so such a page reaches it only at 16
/// rounds, 961 slots. Owner: the tiered scenario's `SCAN` walk. Crossing:
/// a page under it is not judged; at it or above, a page no other reader
/// met at the device is.
pub const SCAN_ORACLE_READS_MIN: u64 = 16;

/// Lines of one step trace. Owner: the trace's writer
/// (`root_judge::trace::TraceWriter`). Crossing: the line that crosses it is
/// kept, so the trace reads as one past its cap and a model-sized replay of
/// it ends outside its geometry; every later observation is counted
/// (`TraceCounts::lines_past`) and not kept. The writer still takes the
/// disk's logged calls, so the log holds none back for it.
pub const ROOT_TRACE_STEPS_MAX: usize = 4_096;

/// Scheduler steps in a row with no logged disk call, no reply unread by
/// the harness's client and no harness timer due, after which the trace's
/// writer counts the node at rest. Owner: the trace's writer. Crossing: one
/// `rest` line, and no other until a step that is not quiet; a run with no
/// such stretch has no `rest` line and no verdict at a rest.
pub const ROOT_TRACE_QUIET_STEPS: u32 = 64;

/// Lines the trace's writer holds for an armed judge between two drains
/// (`TraceWriter::drain_judged`): the judge's stream is every line, the
/// ones past [`ROOT_TRACE_STEPS_MAX`] among them, so its bound is its own.
/// Owner: the trace's writer. Crossing: the writer panics, a harness's
/// fail-stop: a judge that did not drain is the harness's defect, and a
/// line dropped for it would be a run judged blind.
pub const ROOT_JUDGE_LINES_HELD_MAX: usize = 65_536;

/// Bytes of one root frame, its header among them, as the root judge's own
/// reader and encoder hold it: the format's row for a frame's bytes
/// (ADR-0225 D2), written here a second time on purpose, since the judge
/// shares no constant with the codec it is held equal to. Owner: the root
/// judge's reader (`root_judge::reader`). Crossing: at the reader a frame
/// whose `len` states more is a failed frame, the cut's to judge; the
/// judge's encoder builds no such frame and answers a typed refusal.
pub const ROOT_JUDGE_FRAME_BYTES_MAX: u32 = 4_194_304;

/// Edits of one root frame (ADR-0225 D2's bound). Owner: the root judge's
/// reader. Crossing: a whole frame whose `count` is above it refuses the
/// read, typed (`PastBound`); the judge's encoder answers a typed refusal.
pub const ROOT_JUDGE_FRAME_EDITS_MAX: u32 = 4_096;

/// Items of one list of a root edit: the most a `drop` alone in a frame of
/// [`ROOT_JUDGE_FRAME_BYTES_MAX`] holds, behind a frame's header of 28
/// bytes, an edit's of 5 and a `drop`'s 20 with no item, at 9 bytes an
/// object. Owner: the root judge's reader. Crossing: a list whose count is
/// above it refuses the read, typed (`PastBound`), before an item is read;
/// the judge's encoder answers a typed refusal.
pub const ROOT_JUDGE_LIST_ITEMS_MAX: u32 = (ROOT_JUDGE_FRAME_BYTES_MAX - 53) / 9;

/// Places behind a failed root frame that the judge's reader reads as a
/// frame, each a pass of CRC32C over what its `len` states. A root an
/// encoder wrote holds none: a frame begun behind a failed one states its
/// own offset durable and ends the scan unread. Owner: the root judge's
/// reader. Crossing: the read is refused, typed (`BehindPastBound`), with
/// no verdict on the failed frame and never a cut.
pub const ROOT_JUDGE_BEHIND_READS_MAX: u32 = 64;

// A frame's row of edits, each of the largest fixed kind (37 bytes), fits a
// frame's bytes; so does a list's row in a `drop` alone.
const _: () = assert!(28 + ROOT_JUDGE_FRAME_EDITS_MAX * 37 <= ROOT_JUDGE_FRAME_BYTES_MAX);
const _: () = assert!(53 + ROOT_JUDGE_LIST_ITEMS_MAX * 9 <= ROOT_JUDGE_FRAME_BYTES_MAX);
