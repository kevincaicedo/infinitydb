//! The step trace (`irt1`): one line a step, each the simulated disk's or
//! the harness's, never the engine's word. A disk line is written from an
//! entry of the disk's call log, with what the call wrote read back from
//! the disk; a harness line is written at the harness's own act.
//!
//! The text is `irt1 <geometry> <seed>`, then `<n> <observation> <fields>`
//! a step, then `end <steps> unlogged=<count> <kind>=<lines>…`, the disk's
//! lines by kind. [`Observation`] is what a step is: its `name` and
//! `fields` are the grammar, one token a field, `-` where a line has no
//! value.
//!
//! Units. A cell is its index. A segment is its file's id. A place is a
//! write's ordinal among the writes the harness's client sent, from 1: a
//! `set` carries its place as its value ([`value_bytes`]), and a `del` is
//! placed by its section and key, in the order sent. A `tail-write`'s
//! places are the records the tail's reader reads once the write is in the
//! file and did not read before it; its end is the last of them, else the
//! highest place read so far. A `tail-sync`'s end is the tail's durable end
//! after it.
//!
//! What the tree does not know is not guessed. An image's path names a
//! number and no epoch, so its name's epoch prints 0; an image is its
//! cell's, so its section prints `-`. A call that failed prints an errno's
//! name where its error kind has one, else `FAILED`, and `INJECTED` where
//! a fault point fired in it.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use inf_log::ckpt::{IckReaderConfig, parse_ick_file_name, read_ick};
use inf_log::fs::sim::{CallCursor, CallResult, DiskCall, DiskFile, LoggedCall};
use inf_log::{
    DEFAULT_MAX_FRAME_LEN, Lsn, ReaderConfig, RecordView, SegmentId, SegmentReader, decode_frame,
    parse_segment_file_name,
};
use inf_server::{SimDisk, load_catalog_from};

use super::fold::{EditLine, frame_at, read_root};
use super::reader;
use crate::limits::{ROOT_TRACE_QUIET_STEPS, ROOT_TRACE_STEPS_MAX};

/// A call's result: `ok`, or why it failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Ok,
    /// An errno's name, `FAILED` or `INJECTED`.
    Failed(&'static str),
}

/// How a boot ended: the node serves, or its typed refusal's class.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BootOutcome {
    Ok,
    Refused(String),
}

/// A command the harness's client sends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    Set,
    Del,
    SetEx,
    Create,
    Drop,
    Checkpoint,
}

impl Command {
    fn word(self) -> &'static str {
        match self {
            Command::Set => "set",
            Command::Del => "del",
            Command::SetEx => "setex",
            Command::Create => "create",
            Command::Drop => "drop",
            Command::Checkpoint => "checkpoint",
        }
    }

    /// Whether the command is a write of the program: it has a place.
    #[must_use]
    pub fn is_write(self) -> bool {
        match self {
            Command::Set | Command::Del | Command::SetEx => true,
            Command::Create | Command::Drop | Command::Checkpoint => false,
        }
    }
}

/// A reply's class, as the client read it off the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplyClass {
    Ok,
    Refused,
}

/// An object's kind: a checkpoint image or a tier file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObjectKind {
    Image,
    TierFile,
}

/// An object's name, read from its path: the epoch it names, 0 where the
/// path names none, and its number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ObjectName {
    pub epoch: u32,
    pub counter: u64,
}

/// A directory a barrier covers: a shard's own, or its tail's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Directory {
    Shard,
    Tail,
}

/// The file a lost block was in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LostFile {
    Root,
    Tail,
}

/// Where the root's reader found a frame: after a sync, or at a boot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LandedHow {
    Sync,
    Boot,
}

/// One step of a trace. The first eleven are the harness's, at its own
/// act; `Cmd` and `Reply` its client's; `Rest` its own count; `Landed` and
/// `Kept` the root reader's; the rest the disk's, each from one logged
/// call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Observation {
    Boot {
        cell: u16,
    },
    BootEnd {
        cell: u16,
        outcome: BootOutcome,
    },
    Stopped {
        cell: u16,
    },
    Kill {
        cell: u16,
    },
    /// A power cut. `seed`: the cut's draw; `None` for a cut that keeps
    /// nothing pending.
    Power {
        cell: u16,
        seed: Option<u64>,
    },
    Tick {
        cell: u16,
    },
    Rot {
        cell: u16,
        file: LostFile,
        block: u32,
    },
    Stop {
        cell: u16,
    },
    SpaceFault {
        cell: u16,
    },
    SyncFault {
        cell: u16,
    },
    Cmd {
        ordinal: u32,
        command: Command,
        section: Option<u32>,
        key: Option<u32>,
    },
    Reply {
        ordinal: u32,
        class: ReplyClass,
    },
    Rest {
        quiet_steps: u32,
    },
    /// `edits`: the frame the write left at its offset, read back.
    RootWrite {
        offset: Option<u64>,
        length: Option<u64>,
        result: Outcome,
        edits: Vec<EditLine>,
    },
    RootSync {
        result: Outcome,
    },
    /// `edits`: the fold the snapshot states. Its parts are read by no
    /// code yet, so a live line holds none.
    SnapWrite {
        offset: Option<u64>,
        length: Option<u64>,
        result: Outcome,
        edits: Vec<EditLine>,
    },
    SnapSync {
        result: Outcome,
    },
    RootSwap {
        result: Outcome,
    },
    TailWrite {
        segment: u32,
        end: u32,
        result: Outcome,
        places: Vec<u32>,
    },
    TailSync {
        segment: u32,
        end: u32,
        result: Outcome,
    },
    SegmentCreate {
        id: u32,
        result: Outcome,
    },
    SegmentUnlink {
        id: u32,
        result: Outcome,
    },
    DirectorySync {
        directory: Directory,
        result: Outcome,
    },
    ObjectCreate {
        object: ObjectKind,
        name: ObjectName,
        section: Option<u32>,
        result: Outcome,
    },
    ObjectClose {
        object: ObjectKind,
        name: ObjectName,
        section: Option<u32>,
        result: Outcome,
        end: u32,
        places: Vec<u32>,
    },
    ObjectNameSync {
        object: ObjectKind,
        name: ObjectName,
        result: Outcome,
    },
    ObjectUnlink {
        object: ObjectKind,
        name: ObjectName,
        result: Outcome,
    },
    /// `names` and `tombstones`: the catalog's sections and its dropped
    /// ones, read back after the swap; `None` where it could not be read.
    MetaSwap {
        result: Outcome,
        names: Option<Vec<u32>>,
        tombstones: Option<Vec<u32>>,
    },
    /// A rename onto a shard's `MANIFEST`: a tree with no `ROOT` commits a
    /// checkpoint there.
    ManifestSwap {
        result: Outcome,
    },
    /// One whole frame of a root, at its offset: its edits in order.
    Landed {
        offset: Option<u64>,
        how: LandedHow,
        edits: Vec<EditLine>,
    },
    /// What a boot finds: the root's end under the cut, the last place of
    /// the tail that still reads, and the tail's files. `holes`: the places
    /// below that end that no longer read; printed only where there is one.
    Kept {
        root_end: Option<u64>,
        tail_end: u32,
        listing: Vec<u32>,
        holes: Vec<u32>,
    },
}

/// Who writes a line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Harness,
    Disk,
    Reader,
}

fn opt<T: ToString>(value: Option<T>) -> String {
    value.map_or_else(|| "-".to_owned(), |value| value.to_string())
}

fn list(values: &[u32]) -> String {
    if values.is_empty() {
        return "-".to_owned();
    }
    values.iter().map(u32::to_string).collect::<Vec<_>>().join(",")
}

impl Outcome {
    fn word(self) -> &'static str {
        match self {
            Outcome::Ok => "ok",
            Outcome::Failed(why) => why,
        }
    }
}

impl Directory {
    fn word(self) -> &'static str {
        match self {
            Directory::Shard => "shard",
            Directory::Tail => "tail",
        }
    }
}

impl LostFile {
    fn word(self) -> &'static str {
        match self {
            LostFile::Root => "root",
            LostFile::Tail => "tail",
        }
    }
}

impl LandedHow {
    fn word(self) -> &'static str {
        match self {
            LandedHow::Sync => "sync",
            LandedHow::Boot => "boot",
        }
    }
}

fn object_words(object: ObjectKind, name: ObjectName) -> String {
    let kind = match object {
        ObjectKind::Image => "i",
        ObjectKind::TierFile => "f",
    };
    format!("{kind} {}.{}", name.epoch, name.counter)
}

impl Observation {
    /// The observation's name: a line's second word.
    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            Observation::Boot { .. } => "boot",
            Observation::BootEnd { .. } => "boot-end",
            Observation::Stopped { .. } => "stopped",
            Observation::Kill { .. } => "kill",
            Observation::Power { .. } => "power",
            Observation::Tick { .. } => "tick",
            Observation::Rot { .. } => "rot",
            Observation::Stop { .. } => "stop",
            Observation::SpaceFault { .. } => "spacefault",
            Observation::SyncFault { .. } => "syncfault",
            Observation::Cmd { .. } => "cmd",
            Observation::Reply { .. } => "reply",
            Observation::Rest { .. } => "rest",
            Observation::RootWrite { .. } => "root-write",
            Observation::RootSync { .. } => "root-sync",
            Observation::SnapWrite { .. } => "snap-write",
            Observation::SnapSync { .. } => "snap-sync",
            Observation::RootSwap { .. } => "root-swap",
            Observation::TailWrite { .. } => "tail-write",
            Observation::TailSync { .. } => "tail-sync",
            Observation::SegmentCreate { .. } => "segment-create",
            Observation::SegmentUnlink { .. } => "segment-unlink",
            Observation::DirectorySync { .. } => "directory-sync",
            Observation::ObjectCreate { .. } => "object-create",
            Observation::ObjectClose { .. } => "object-close",
            Observation::ObjectNameSync { .. } => "object-name-sync",
            Observation::ObjectUnlink { .. } => "object-unlink",
            Observation::MetaSwap { .. } => "meta-swap",
            Observation::ManifestSwap { .. } => "manifest-swap",
            Observation::Landed { .. } => "landed",
            Observation::Kept { .. } => "kept",
        }
    }

    /// Who writes the line. The `end` line counts the disk's by kind.
    #[must_use]
    pub fn source(&self) -> Source {
        match self {
            Observation::Boot { .. }
            | Observation::BootEnd { .. }
            | Observation::Stopped { .. }
            | Observation::Kill { .. }
            | Observation::Power { .. }
            | Observation::Tick { .. }
            | Observation::Rot { .. }
            | Observation::Stop { .. }
            | Observation::SpaceFault { .. }
            | Observation::SyncFault { .. }
            | Observation::Cmd { .. }
            | Observation::Reply { .. }
            | Observation::Rest { .. } => Source::Harness,
            Observation::RootWrite { .. }
            | Observation::RootSync { .. }
            | Observation::SnapWrite { .. }
            | Observation::SnapSync { .. }
            | Observation::RootSwap { .. }
            | Observation::TailWrite { .. }
            | Observation::TailSync { .. }
            | Observation::SegmentCreate { .. }
            | Observation::SegmentUnlink { .. }
            | Observation::DirectorySync { .. }
            | Observation::ObjectCreate { .. }
            | Observation::ObjectClose { .. }
            | Observation::ObjectNameSync { .. }
            | Observation::ObjectUnlink { .. }
            | Observation::MetaSwap { .. }
            | Observation::ManifestSwap { .. } => Source::Disk,
            Observation::Landed { .. } | Observation::Kept { .. } => Source::Reader,
        }
    }

    /// The line's fields after its name, in the grammar's order.
    #[must_use]
    pub fn fields(&self) -> String {
        self.harness_fields().or_else(|| self.disk_fields()).unwrap_or_default()
    }

    /// [`Self::fields`] of a harness's line and of a root's call; `None`
    /// for the others.
    fn harness_fields(&self) -> Option<String> {
        Some(match self {
            Observation::Boot { cell }
            | Observation::Stopped { cell }
            | Observation::Kill { cell }
            | Observation::Tick { cell }
            | Observation::Stop { cell }
            | Observation::SpaceFault { cell }
            | Observation::SyncFault { cell } => cell.to_string(),
            Observation::BootEnd { cell, outcome } => match outcome {
                BootOutcome::Ok => format!("{cell} ok"),
                BootOutcome::Refused(class) => format!("{cell} {class}"),
            },
            Observation::Power { cell, seed } => format!("{cell} {}", opt(*seed)),
            Observation::Rot { cell, file, block } => format!("{cell} {} {block}", file.word()),
            Observation::Cmd { ordinal, command, section, key } => {
                format!("{ordinal} {} {} {}", command.word(), opt(*section), opt(*key))
            }
            Observation::Reply { ordinal, class } => match class {
                ReplyClass::Ok => format!("{ordinal} ok"),
                ReplyClass::Refused => format!("{ordinal} refused"),
            },
            Observation::Rest { quiet_steps } => quiet_steps.to_string(),
            Observation::RootWrite { offset, length, result, edits }
            | Observation::SnapWrite { offset, length, result, edits } => {
                let span = format!("{} {} {}", opt(*offset), opt(*length), result.word());
                edits.iter().fold(span, |line, edit| line + " " + &edit.to_string())
            }
            Observation::RootSync { result }
            | Observation::SnapSync { result }
            | Observation::RootSwap { result }
            | Observation::ManifestSwap { result } => result.word().to_owned(),
            Observation::TailWrite { .. }
            | Observation::TailSync { .. }
            | Observation::SegmentCreate { .. }
            | Observation::SegmentUnlink { .. }
            | Observation::DirectorySync { .. }
            | Observation::ObjectCreate { .. }
            | Observation::ObjectClose { .. }
            | Observation::ObjectNameSync { .. }
            | Observation::ObjectUnlink { .. }
            | Observation::MetaSwap { .. }
            | Observation::Landed { .. }
            | Observation::Kept { .. } => return None,
        })
    }

    /// [`Self::fields`] of a tail's, an object's, the catalog's and the
    /// root reader's line; `None` for the others.
    fn disk_fields(&self) -> Option<String> {
        Some(match self {
            Observation::TailWrite { segment, end, result, places } => {
                format!("{segment} {end} {} {}", result.word(), list(places))
            }
            Observation::TailSync { segment, end, result } => {
                format!("{segment} {end} {}", result.word())
            }
            Observation::SegmentCreate { id, result }
            | Observation::SegmentUnlink { id, result } => format!("{id} {}", result.word()),
            Observation::DirectorySync { directory, result } => {
                format!("{} {}", directory.word(), result.word())
            }
            Observation::ObjectCreate { object, name, section, result } => {
                format!("{} {} {}", object_words(*object, *name), opt(*section), result.word())
            }
            Observation::ObjectClose { object, name, section, result, end, places } => {
                let (object, result) = (object_words(*object, *name), result.word());
                format!("{object} {} {result} {end} {}", opt(*section), list(places))
            }
            Observation::ObjectNameSync { object, name, result }
            | Observation::ObjectUnlink { object, name, result } => {
                format!("{} {}", object_words(*object, *name), result.word())
            }
            Observation::MetaSwap { result, names, tombstones } => {
                let read = |ids: &Option<Vec<u32>>| ids.as_deref().map_or("-".to_owned(), list);
                format!("{} {} {}", result.word(), read(names), read(tombstones))
            }
            Observation::Landed { offset, how, edits } => {
                let edits: Vec<String> = edits.iter().map(EditLine::to_string).collect();
                format!("{} {} {}", opt(*offset), how.word(), edits.join(" "))
            }
            Observation::Kept { root_end, tail_end, listing, holes } => {
                let line = format!("{} {tail_end} {}", opt(*root_end), list(listing));
                if holes.is_empty() { line } else { line + " " + &list(holes) }
            }
            Observation::Boot { .. }
            | Observation::BootEnd { .. }
            | Observation::Stopped { .. }
            | Observation::Kill { .. }
            | Observation::Power { .. }
            | Observation::Tick { .. }
            | Observation::Rot { .. }
            | Observation::Stop { .. }
            | Observation::SpaceFault { .. }
            | Observation::SyncFault { .. }
            | Observation::Cmd { .. }
            | Observation::Reply { .. }
            | Observation::Rest { .. }
            | Observation::RootWrite { .. }
            | Observation::RootSync { .. }
            | Observation::SnapWrite { .. }
            | Observation::SnapSync { .. }
            | Observation::RootSwap { .. }
            | Observation::ManifestSwap { .. } => return None,
        })
    }
}

/// Section `section`'s namespace name, as the harness's client creates it
/// and the writer reads it back from the catalog.
#[must_use]
pub fn section_name(section: u32) -> Vec<u8> {
    format!("s{section}").into_bytes()
}

/// Key `key`'s bytes, as the client sends them and the writer reads them
/// in a record.
#[must_use]
pub fn key_bytes(key: u32) -> Vec<u8> {
    format!("k{key}").into_bytes()
}

/// The value a `set` at `place` writes: its place, so a record read back
/// from the tail or from an image says which write it is.
#[must_use]
pub fn value_bytes(place: u32) -> Vec<u8> {
    place.to_string().into_bytes()
}

fn place_of_value(value: &[u8]) -> Option<u32> {
    std::str::from_utf8(value).ok()?.parse().ok()
}

fn section_of_name(name: &[u8]) -> Option<u32> {
    std::str::from_utf8(name).ok()?.strip_prefix('s')?.parse().ok()
}

fn key_of_bytes(key: &[u8]) -> Option<u32> {
    std::str::from_utf8(key).ok()?.strip_prefix('k')?.parse().ok()
}

/// An errno's name for an error kind that maps to one errno alone.
#[allow(
    clippy::wildcard_enum_match_arm,
    reason = "foreign: io::ErrorKind is non-exhaustive; a kind not named here prints FAILED"
)]
fn outcome(result: CallResult) -> Outcome {
    match result {
        CallResult::Ok => Outcome::Ok,
        CallResult::Injected(_) => Outcome::Failed("INJECTED"),
        CallResult::Failed(kind) => Outcome::Failed(match kind {
            io::ErrorKind::NotFound => "ENOENT",
            io::ErrorKind::AlreadyExists => "EEXIST",
            io::ErrorKind::InvalidInput => "EINVAL",
            io::ErrorKind::StorageFull => "ENOSPC",
            _ => "FAILED",
        }),
    }
}

/// A command the client sent: a write's place, and whether the tail's
/// reader has read its record.
#[derive(Clone, Copy, Debug)]
struct Sent {
    command: Command,
    section: Option<u32>,
    key: Option<u32>,
    place: Option<u32>,
    read: bool,
}

/// What the tail's reader has read: each file's frames by where the last
/// one read ends, each placed record's position, and the two ends.
#[derive(Debug, Default)]
struct TailRead {
    /// A segment's byte offset past the last frame placed.
    read_to: BTreeMap<u32, u32>,
    /// The highest place read in a segment's file.
    file_end: BTreeMap<u32, u32>,
    /// Each placed record's position in the tail, in place order.
    placed: Vec<(Lsn, u32)>,
    /// Each frame that brought a place: where it lies, and its places.
    frames: Vec<PlacedFrame>,
    written_end: u32,
    durable_end: u32,
}

/// A tail frame the reader placed records of.
#[derive(Debug)]
struct PlacedFrame {
    path: PathBuf,
    begin_bytes: u32,
    first_lsn: Lsn,
    places: Vec<u32>,
}

/// What the root's reader has printed of one `ROOT` file.
#[derive(Debug, Default)]
struct RootSeen {
    /// Each landed frame's offset and `crc`: a frame is printed once.
    landed: BTreeMap<u64, u32>,
    /// The spans written since the last barrier that held.
    unsynced: Vec<(u64, u64)>,
}

/// How a life stands: none yet, booting, serving, or ended by its own
/// refusal or stop. A node dropped while booting or serving was killed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Life {
    None,
    Booting,
    Serving,
    Ended,
}

/// What one scheduler step tells the writer, each the harness's own.
#[derive(Clone, Copy, Debug)]
pub struct StepFacts {
    /// Every cell's recovery is complete.
    pub ready: bool,
    /// Every timer the harness armed is past its deadline.
    pub timers_past: bool,
}

/// What a writer counted beside its lines.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TraceCounts {
    /// Logged calls read from the disk's log.
    pub calls: u64,
    /// Logged calls that are no line: a call on a file the trace names no
    /// line for (a tier file, a staging name's rename, a directory that is
    /// neither a shard's nor its tail's).
    pub calls_unmapped: u64,
    /// Logged calls no line could be read back for: a second swap of one
    /// name or a second write over one span in one take, a tail call on a
    /// file with no name left. The `end` line counts each under its kind.
    pub calls_unreadable: u64,
    /// Tail records read that are no write the client sent.
    pub records_unplaced: u64,
    /// Tail records that are no write of a program: a checkpoint's marker,
    /// a namespace's record, a deadline's.
    pub records_other: u64,
    /// Observations past [`ROOT_TRACE_STEPS_MAX`], not kept.
    pub lines_past: u64,
    /// Root writes a barrier covered whose bytes read as no whole frame at
    /// the barrier: no `landed` line.
    pub frames_unread: u64,
}

/// The trace's writer: armed on a run's observer, it takes the disk's
/// logged calls once a step and the harness's acts as they are made.
#[derive(Debug)]
pub struct TraceWriter {
    geometry: String,
    seed: u64,
    lines: Vec<Observation>,
    disk_lines: BTreeMap<&'static str, u64>,
    disk: Option<(SimDisk, CallCursor, PathBuf)>,
    cells: u16,
    life: Life,
    /// A node ended with no line yet: a `kill`, or the `power` that cut it.
    end_owed: bool,
    sent: Vec<Sent>,
    writes_sent: u32,
    unanswered: u32,
    tail: TailRead,
    /// Each section's namespace id, read from the catalog at its swap.
    section_ns: BTreeMap<u32, u32>,
    /// Objects under their final name whose directory's barrier is owed.
    names_owed: Vec<(PathBuf, ObjectKind, ObjectName)>,
    /// The tail spans written and the names swapped in the take under
    /// way: a second one over either reads back what the first does.
    take_spans: Vec<(u32, u64, u64)>,
    take_swaps: Vec<PathBuf>,
    /// The root spans written in the take under way, by file.
    take_root_spans: Vec<(PathBuf, u64, u64)>,
    /// What the root's reader printed of each `ROOT` file.
    roots: BTreeMap<PathBuf, RootSeen>,
    quiet_steps: u32,
    step_calls: u64,
    rested: bool,
    counts: TraceCounts,
}

impl TraceWriter {
    /// A writer for one run: `geometry` and `seed` are its head line's.
    #[must_use]
    pub fn new(geometry: &str, seed: u64) -> TraceWriter {
        TraceWriter {
            geometry: geometry.to_owned(),
            seed,
            lines: Vec::new(),
            disk_lines: BTreeMap::new(),
            disk: None,
            cells: 0,
            life: Life::None,
            end_owed: false,
            sent: Vec::new(),
            writes_sent: 0,
            unanswered: 0,
            tail: TailRead::default(),
            section_ns: BTreeMap::new(),
            names_owed: Vec::new(),
            take_spans: Vec::new(),
            take_swaps: Vec::new(),
            take_root_spans: Vec::new(),
            roots: BTreeMap::new(),
            quiet_steps: 0,
            step_calls: 0,
            rested: false,
            counts: TraceCounts::default(),
        }
    }

    /// The lines written so far.
    #[must_use]
    pub fn lines(&self) -> &[Observation] {
        &self.lines
    }

    #[must_use]
    pub fn counts(&self) -> TraceCounts {
        self.counts
    }

    /// Appends one line. The line that crosses [`ROOT_TRACE_STEPS_MAX`] is
    /// kept, so a reader sees the trace past its cap; every later one is
    /// counted and not kept, and the `end` line counts no line it lacks.
    fn push(&mut self, observation: Observation) {
        if self.lines.len() > ROOT_TRACE_STEPS_MAX {
            self.counts.lines_past += 1;
            return;
        }
        if observation.source() == Source::Disk {
            *self.disk_lines.entry(observation.name()).or_insert(0) += 1;
        }
        self.lines.push(observation);
    }

    fn each_cell(&mut self, line: impl Fn(u16) -> Observation) {
        for cell in 0..self.cells {
            self.push(line(cell));
        }
    }

    /// A node's boot, before any cell exists: the first opens the cursor
    /// the run reads the disk's log through. Each shard is read as the
    /// last life left it, before the open writes a byte.
    pub fn boot(&mut self, disk: &SimDisk, data_dir: &Path, cells: u16) {
        if self.disk.is_none() {
            self.disk = Some((disk.clone(), disk.call_cursor_oldest(), data_dir.to_path_buf()));
        }
        self.cells = cells;
        self.take_calls();
        self.life = Life::Booting;
        self.each_cell(|cell| Observation::Boot { cell });
        for cell in 0..cells {
            self.boot_read(disk, &data_dir.join(format!("shard-{cell}")));
        }
    }

    /// What a boot finds of one shard. First each whole frame of its root
    /// that no line printed: one in flight at the node's end, in the chain
    /// the cut keeps or behind it. Then what an open would keep: the root's
    /// end, the cut's offset or the file's length where nothing is cut;
    /// the tail's last place that reads; the tail's files; the places
    /// below that end that are gone. A shard with no root and no tail file
    /// is a birth: nothing was kept, and it has no line. A read the judge's
    /// reader refuses cuts nothing, so its root's end is the file's length.
    /// A write no barrier covered is owed no line past the boot: what it
    /// left whole is printed here, and the next barrier is another life's.
    fn boot_read(&mut self, disk: &SimDisk, shard: &Path) {
        let roots = disk.names_where(is_root);
        let root = roots.iter().find(|path| path.parent() == Some(shard));
        let mut root_end = None;
        if let Some((root, bytes)) = root.and_then(|root| Some((root, disk.contents(root)?))) {
            let read = read_root(&bytes);
            let whole = bytes.len() as u64;
            root_end = Some(read.verdict.as_ref().map_or(whole, |scan| scan.end_bytes));
            for (frame, edits) in read.kept.into_iter().chain(read.beyond) {
                self.landed(root, &frame, LandedHow::Boot, edits);
            }
            self.roots.entry(root.clone()).or_default().unsynced.clear();
        }
        let (tail_end, listing, holes) = self.tail_kept(disk, &shard.join("log"));
        if root_end.is_some() || !listing.is_empty() {
            self.push(Observation::Kept { root_end, tail_end, listing, holes });
        }
    }

    /// The tail under `log_dir` as a boot finds it: the last place whose
    /// frame still decodes where the reader placed it, the segment files
    /// listed, and the places below that end whose frame does not. A frame
    /// is read at its own offset, so one behind a lost block still reads.
    fn tail_kept(&self, disk: &SimDisk, log_dir: &Path) -> (u32, Vec<u32>, Vec<u32>) {
        let names = disk.names_where(is_segment);
        let listed = names.iter().filter(|path| path.parent() == Some(log_dir));
        let mut listing: Vec<u32> = listed.filter_map(|path| segment_of(path)).collect();
        listing.sort_unstable();
        let (mut kept, mut gone) = (Vec::new(), Vec::new());
        let mut files: BTreeMap<&Path, Option<Vec<u8>>> = BTreeMap::new();
        let placed = self.tail.frames.iter().filter(|f| f.path.parent() == Some(log_dir));
        for frame in placed {
            let bytes = files.entry(&frame.path).or_insert_with(|| disk.contents(&frame.path));
            let rest = bytes.as_deref().and_then(|bytes| bytes.get(frame.begin_bytes as usize..));
            let found = rest.and_then(|rest| decode_frame(rest, DEFAULT_MAX_FRAME_LEN).ok());
            if found.is_some_and(|(found, _)| found.first_lsn() == frame.first_lsn) {
                kept.extend_from_slice(&frame.places);
            } else {
                gone.extend_from_slice(&frame.places);
            }
        }
        let tail_end = kept.iter().copied().max().unwrap_or(0);
        gone.retain(|place| *place < tail_end);
        gone.sort_unstable();
        (tail_end, listing, gone)
    }

    /// A `landed` line for a whole frame of `root`, unless a line printed
    /// that frame at its offset before.
    fn landed(&mut self, root: &Path, frame: &reader::Frame, how: LandedHow, edits: Vec<EditLine>) {
        let seen = self.roots.entry(root.to_path_buf()).or_default();
        if seen.landed.insert(frame.at, frame.crc) != Some(frame.crc) {
            self.push(Observation::Landed { offset: Some(frame.at), how, edits });
        }
    }

    /// A boot the node refused, by its typed error's kind.
    pub fn boot_refused(&mut self, kind: io::ErrorKind) {
        self.end_owed = false;
        self.take_calls();
        self.life = Life::Ended;
        let class = kebab(&format!("{kind:?}"));
        self.each_cell(|cell| Observation::BootEnd {
            cell,
            outcome: BootOutcome::Refused(class.clone()),
        });
    }

    /// The end of a scheduler step: the calls the disk logged in it, the
    /// boot's end once every cell recovered, and a `rest` once
    /// [`ROOT_TRACE_QUIET_STEPS`] steps in a row logged no call with no
    /// reply unread and no timer due.
    pub fn step(&mut self, facts: StepFacts) {
        self.take_calls();
        if self.life == Life::Booting && facts.ready {
            self.life = Life::Serving;
            self.each_cell(|cell| Observation::BootEnd { cell, outcome: BootOutcome::Ok });
        }
        let quiet = self.step_calls == 0 && self.unanswered == 0 && facts.timers_past;
        self.step_calls = 0;
        if !quiet || self.life != Life::Serving {
            self.quiet_steps = 0;
            self.rested = false;
            return;
        }
        self.quiet_steps = self.quiet_steps.saturating_add(1);
        if self.quiet_steps >= ROOT_TRACE_QUIET_STEPS && !self.rested {
            self.rested = true;
            self.push(Observation::Rest { quiet_steps: self.quiet_steps });
        }
    }

    /// A node dropped. One that neither refused its boot nor stopped was
    /// killed: its line is owed until the next act, since a power cut that
    /// follows with no line between is that end, written `power`.
    pub fn node_gone(&mut self) {
        self.take_calls();
        self.end_owed = self.life == Life::Booting || self.life == Life::Serving;
        self.life = Life::Ended;
        self.unanswered = 0;
    }

    /// A power cut, before the disk performs it. `seed`: the cut's draw.
    pub fn power(&mut self, seed: Option<u64>) {
        let pending = self.disk.as_ref().is_some_and(|(_, cursor, _)| !cursor.peek().is_empty());
        if !pending {
            self.end_owed = false;
        }
        self.take_calls();
        self.each_cell(|cell| Observation::Power { cell, seed });
    }

    /// The graceful stop the harness asks of the node.
    pub fn stop(&mut self) {
        self.take_calls();
        self.each_cell(|cell| Observation::Stop { cell });
    }

    /// The node's return from a stop.
    pub fn stopped(&mut self) {
        self.take_calls();
        self.life = Life::Ended;
        self.each_cell(|cell| Observation::Stopped { cell });
    }

    /// The harness arms the disk to fail `cell`'s next root sync for space.
    pub fn space_fault(&mut self, cell: u16) {
        self.take_calls();
        self.push(Observation::SpaceFault { cell });
    }

    /// The harness arms the disk to fail `cell`'s next tail sync.
    pub fn sync_fault(&mut self, cell: u16) {
        self.take_calls();
        self.push(Observation::SyncFault { cell });
    }

    /// The harness moves `cell`'s clock past a deadline.
    pub fn tick(&mut self, cell: u16) {
        self.take_calls();
        self.push(Observation::Tick { cell });
    }

    /// The harness loses `block` of `file` in `cell`'s shard.
    pub fn rot(&mut self, cell: u16, file: LostFile, block: u32) {
        self.take_calls();
        self.push(Observation::Rot { cell, file, block });
    }

    /// The client's write of a command: its ordinal, from 1, and a write's
    /// place.
    pub fn cmd(&mut self, command: Command, section: Option<u32>, key: Option<u32>) -> CmdSent {
        self.take_calls();
        let place = command.is_write().then(|| {
            self.writes_sent += 1;
            self.writes_sent
        });
        self.sent.push(Sent { command, section, key, place, read: false });
        self.unanswered += 1;
        let ordinal = u32::try_from(self.sent.len()).unwrap_or(u32::MAX);
        self.push(Observation::Cmd { ordinal, command, section, key });
        CmdSent { ordinal, place }
    }

    /// The client's read of command `ordinal`'s reply.
    pub fn reply(&mut self, ordinal: u32, class: ReplyClass) {
        self.take_calls();
        self.unanswered = self.unanswered.saturating_sub(1);
        self.push(Observation::Reply { ordinal, class });
    }

    /// Ends the trace: its text, with the `end` line.
    #[must_use]
    pub fn finish(&mut self) -> String {
        self.take_calls();
        let unlogged = self.disk.as_ref().map_or(0, |(disk, _, _)| disk.calls_unlogged());
        let mut text = format!("irt1 {} {}\n", self.geometry, self.seed);
        for (index, line) in self.lines.iter().enumerate() {
            text.push_str(&format!("{} {} {}\n", index + 1, line.name(), line.fields()));
        }
        text.push_str(&format!("end {} unlogged={unlogged}", self.lines.len()));
        for (kind, lines) in &self.disk_lines {
            text.push_str(&format!(" {kind}={lines}"));
        }
        text.push('\n');
        text
    }

    /// Reads the calls logged since the last take, each into its lines. An
    /// owed `kill` is written first: nothing was logged between the node's
    /// end and the calls taken here but what followed it.
    fn take_calls(&mut self) {
        if self.end_owed {
            self.end_owed = false;
            self.each_cell(|cell| Observation::Kill { cell });
        }
        let Some((disk, cursor, data_dir)) = self.disk.as_mut() else { return };
        let (disk, data_dir, calls) = (disk.clone(), data_dir.clone(), cursor.take());
        self.step_calls += calls.len() as u64;
        self.counts.calls += calls.len() as u64;
        self.take_spans.clear();
        self.take_swaps.clear();
        self.take_root_spans.clear();
        let mut frames = self.new_frames(&disk, &calls);
        for call in &calls {
            let read = |writer: &TraceWriter| {
                let counts = writer.counts;
                writer.lines.len() as u64 + counts.lines_past + counts.calls_unreadable
            };
            let before = read(self);
            self.call_lines(&disk, &data_dir, call, &mut frames);
            if read(self) == before {
                self.counts.calls_unmapped += 1;
            }
        }
    }

    /// The frames the tail's reader reads now and had not placed, by
    /// segment: each frame's end in its file and the places it holds. Read
    /// once for the calls of one take, since the disk stands past them all.
    fn new_frames(&self, disk: &SimDisk, calls: &[LoggedCall]) -> BTreeMap<u32, Vec<Frame>> {
        let mut frames = BTreeMap::new();
        for call in calls {
            let DiskCall::Write { file: DiskFile::Segment, .. } = call.call else { continue };
            let Some(segment) = segment_of(&call.path) else { continue };
            frames.entry(segment).or_insert_with(|| self.read_segment(disk, &call.path, segment));
        }
        frames
    }

    /// Reads `segment`'s file from the last frame placed on: each later
    /// frame, in file order. The loop ends with the file's written part.
    fn read_segment(&self, disk: &SimDisk, path: &Path, segment: u32) -> Vec<Frame> {
        let Some(log_dir) = path.parent() else { return Vec::new() };
        let config = ReaderConfig::default();
        let Ok(mut reader) = SegmentReader::open(disk, log_dir, SegmentId(segment), config) else {
            return Vec::new();
        };
        let from = self.tail.read_to.get(&segment).copied().unwrap_or(0);
        let mut frames = Vec::new();
        loop {
            let base = reader.offset();
            let Ok(Some(frame)) = reader.next_frame() else { break };
            let end_bytes = base.saturating_add(frame.frame_len());
            if end_bytes <= from {
                continue;
            }
            let (mut records, first_lsn) = (Vec::new(), frame.first_lsn());
            for record in frame.records() {
                let Ok((lsn, record)) = record else { break };
                records.push((lsn, RecordRead::of(&record)));
            }
            frames.push(Frame { begin_bytes: base, end_bytes, first_lsn, records });
        }
        frames
    }

    /// One logged call's lines: none, one, or two, a durable write's (the
    /// write and its barrier) or a recycle's (the unlink and the create).
    fn call_lines(
        &mut self,
        disk: &SimDisk,
        data_dir: &Path,
        call: &LoggedCall,
        frames: &mut BTreeMap<u32, Vec<Frame>>,
    ) {
        let result = outcome(call.result);
        match call.call {
            DiskCall::Write { file, offset_bytes, end_bytes, durable, .. } => {
                let length = Some(end_bytes.saturating_sub(offset_bytes));
                let (offset, edits) = (Some(offset_bytes), Vec::new());
                match file {
                    DiskFile::Segment => {
                        self.tail_write(call, result, (offset_bytes, end_bytes), durable, frames);
                    }
                    DiskFile::Root => {
                        self.root_write(disk, call, result, (offset_bytes, end_bytes))
                    }
                    DiskFile::RootStaging => {
                        self.push(Observation::SnapWrite { offset, length, result, edits });
                    }
                    DiskFile::Meta
                    | DiskFile::MetaStaging
                    | DiskFile::Checkpoint
                    | DiskFile::CheckpointStaging
                    | DiskFile::Tier => {}
                }
            }
            DiskCall::Sync { file } => self.sync_line(disk, call, result, file),
            DiskCall::SegmentCreate { .. } => {
                if let Some(id) = segment_of(&call.path) {
                    self.push(Observation::SegmentCreate { id, result });
                }
            }
            DiskCall::DirectorySync => self.directory_lines(call, result),
            DiskCall::Rename => self.rename_lines(disk, data_dir, call, result),
            DiskCall::Remove { file } => self.remove_line(call, result, file),
            DiskCall::CheckpointCreate { .. } => {
                if let Some(name) = image_of(&call.path) {
                    let (object, section) = (ObjectKind::Image, None);
                    self.push(Observation::ObjectCreate { object, name, section, result });
                }
            }
            DiskCall::ManifestRename => self.push(Observation::ManifestSwap { result }),
            // A tier file's calls are no line yet: no run has read one.
            DiskCall::FinalClose
            | DiskCall::UnlinkTier
            | DiskCall::CreateTier { .. }
            | DiskCall::RemoveTier => {}
        }
    }

    /// A tail write's line, with the places it brought into the file. A
    /// write the disk logged durable is its own barrier, so that line
    /// follows. A write through an fd whose file has no name left, or over
    /// bytes an earlier write of this take wrote, cannot be read back.
    fn tail_write(
        &mut self,
        call: &LoggedCall,
        result: Outcome,
        (offset_bytes, end_bytes): (u64, u64),
        durable: bool,
        frames: &mut BTreeMap<u32, Vec<Frame>>,
    ) {
        let Some(segment) = segment_of(&call.path) else {
            self.unreadable("tail-write");
            return;
        };
        let mut places = Vec::new();
        if result == Outcome::Ok {
            let over = |&(other, from, to): &(u32, u64, u64)| {
                other == segment && from < end_bytes && offset_bytes < to
            };
            if self.take_spans.iter().any(over) {
                self.unreadable("tail-write");
                return;
            }
            self.take_spans.push((segment, offset_bytes, end_bytes));
            places = self.place_frames((segment, &call.path), end_bytes, frames);
        }
        let end = places.last().copied().unwrap_or(self.tail.written_end);
        self.push(Observation::TailWrite { segment, end, result, places });
        if durable && result == Outcome::Ok {
            let end = self.tail_synced(segment);
            self.push(Observation::TailSync { segment, end, result });
        }
    }

    /// A root write's line, with the edits of the frame it left at its
    /// offset, read back from the file. Its span is owed a `landed` line at
    /// the next barrier that holds. A write over bytes an earlier write of
    /// this take wrote cannot be read back: the file holds one of the two.
    fn root_write(&mut self, disk: &SimDisk, call: &LoggedCall, result: Outcome, span: (u64, u64)) {
        let mut edits = Vec::new();
        if result == Outcome::Ok {
            let seen = self.roots.entry(call.path.clone()).or_default();
            seen.unsynced.push(span);
            let over = |(path, from, to): &(PathBuf, u64, u64)| {
                *path == call.path && *from < span.1 && span.0 < *to
            };
            if self.take_root_spans.iter().any(over) {
                self.unreadable("root-write");
                return;
            }
            self.take_root_spans.push((call.path.clone(), span.0, span.1));
            let read = disk.contents(&call.path).and_then(|bytes| frame_at(&bytes, span.0));
            edits = read.map(|(_, edits)| edits).unwrap_or_default();
        }
        let (offset, length) = (Some(span.0), Some(span.1.saturating_sub(span.0)));
        self.push(Observation::RootWrite { offset, length, result, edits });
    }

    /// A root's barrier that held: a `landed` line for each whole frame in
    /// a span written since the last one that held. A frame is read at its
    /// write's own offset, so one written below the end the reader last
    /// read is printed there.
    fn root_synced(&mut self, disk: &SimDisk, root: &Path) {
        let seen = self.roots.entry(root.to_path_buf()).or_default();
        let spans = std::mem::take(&mut seen.unsynced);
        let bytes = disk.contents(root).unwrap_or_default();
        for (from, to) in spans {
            let mut at = from;
            // Each turn passes one whole frame of the span, or ends.
            while at < to {
                let Some((frame, edits)) = frame_at(&bytes, at) else {
                    self.counts.frames_unread += 1;
                    break;
                };
                at = frame.end_bytes();
                self.landed(root, &frame, LandedHow::Sync, edits);
            }
        }
    }

    /// A logged call whose line cannot be read back from the disk: it is
    /// counted under its kind on the `end` line and written as no line, so
    /// the trace's lines of that kind are fewer than the log's entries.
    fn unreadable(&mut self, kind: &'static str) {
        if self.lines.len() > ROOT_TRACE_STEPS_MAX {
            return;
        }
        self.counts.calls_unreadable += 1;
        *self.disk_lines.entry(kind).or_insert(0) += 1;
    }

    /// The places of `segment`'s unplaced frames that end at or below
    /// `end_bytes`: the records this write brought into the file at `path`.
    fn place_frames(
        &mut self,
        (segment, path): (u32, &Path),
        end_bytes: u64,
        frames: &mut BTreeMap<u32, Vec<Frame>>,
    ) -> Vec<u32> {
        let mut places = Vec::new();
        let Some(unplaced) = frames.get_mut(&segment) else { return places };
        let covered = unplaced.iter().take_while(|f| u64::from(f.end_bytes) <= end_bytes).count();
        for frame in unplaced.drain(..covered) {
            self.tail.read_to.insert(segment, frame.end_bytes);
            let first = places.len();
            for (lsn, record) in frame.records {
                if let Some(place) = self.place_record(record) {
                    self.tail.placed.push((lsn, place));
                    places.push(place);
                }
            }
            if places.len() > first {
                let (path, begin_bytes, first_lsn) =
                    (path.to_path_buf(), frame.begin_bytes, frame.first_lsn);
                let places = places[first..].to_vec();
                self.tail.frames.push(PlacedFrame { path, begin_bytes, first_lsn, places });
            }
        }
        if let Some(&last) = places.last() {
            self.tail.written_end = self.tail.written_end.max(last);
            self.tail.file_end.insert(segment, last);
        }
        places
    }

    /// The place of one record read from the tail: the `set` its value
    /// names, or the first `del` sent to its section and key that no
    /// record was read for. A record that is neither is counted.
    fn place_record(&mut self, record: RecordRead) -> Option<u32> {
        let found = match record {
            RecordRead::Other => {
                self.counts.records_other += 1;
                return None;
            }
            RecordRead::Set { ns, key, place } => {
                let (section, at) = (self.section_of(ns), place);
                self.sent.iter_mut().find(|sent| {
                    let set = sent.command == Command::Set || sent.command == Command::SetEx;
                    set && sent.place == at && sent.section == section && sent.key == key
                })
            }
            RecordRead::Del { ns, key } => {
                let section = self.section_of(ns);
                self.sent.iter_mut().find(|sent| {
                    let del = sent.command == Command::Del && !sent.read;
                    del && sent.section == section && sent.key == key
                })
            }
        };
        let Some(sent) = found.filter(|sent| !sent.read) else {
            self.counts.records_unplaced += 1;
            return None;
        };
        sent.read = true;
        sent.place
    }

    fn section_of(&self, ns: u32) -> Option<u32> {
        self.section_ns.iter().find(|&(_, &id)| id == ns).map(|(&section, _)| section)
    }

    /// A barrier on `segment`'s file: the tail's durable end after it.
    fn tail_synced(&mut self, segment: u32) -> u32 {
        let file_end = self.tail.file_end.get(&segment).copied().unwrap_or(0);
        self.tail.durable_end = self.tail.durable_end.max(file_end);
        self.tail.durable_end
    }

    fn sync_line(&mut self, disk: &SimDisk, call: &LoggedCall, result: Outcome, file: DiskFile) {
        match file {
            DiskFile::Segment => {
                let Some(segment) = segment_of(&call.path) else {
                    self.unreadable("tail-sync");
                    return;
                };
                let end = match result {
                    Outcome::Ok => self.tail_synced(segment),
                    Outcome::Failed(_) => self.tail.written_end,
                };
                self.push(Observation::TailSync { segment, end, result });
            }
            DiskFile::CheckpointStaging => self.image_close(disk, call, result),
            DiskFile::Root => {
                self.push(Observation::RootSync { result });
                if result == Outcome::Ok {
                    self.root_synced(disk, &call.path);
                }
            }
            DiskFile::RootStaging => self.push(Observation::SnapSync { result }),
            DiskFile::Meta | DiskFile::MetaStaging | DiskFile::Checkpoint | DiskFile::Tier => {}
        }
    }

    /// An image's close: the barrier on its staging file, after which its
    /// bytes are whole. Its entries are read back from the file; its end
    /// is the last place the tail's reader read below the image's begin.
    fn image_close(&mut self, disk: &SimDisk, call: &LoggedCall, result: Outcome) {
        let Some(name) = image_of(&call.path) else { return };
        let (mut places, mut end) = (Vec::new(), 0);
        if result == Outcome::Ok {
            // The take reads after the step's later calls: an image renamed
            // since its barrier is read under its final name, the same bytes.
            let renamed = call.path.with_extension("");
            let path = if disk.contents(&call.path).is_some() { &call.path } else { &renamed };
            let read = read_ick(disk, path, IckReaderConfig::default(), |record| {
                if let RecordRead::Set { place: Some(place), .. } = RecordRead::of(&record) {
                    places.push(place);
                }
                Ok::<(), ()>(())
            });
            if let Ok((info, _)) = read {
                let below = self.tail.placed.iter().filter(|(lsn, _)| *lsn < info.begin_lsn);
                end = below.map(|&(_, place)| place).max().unwrap_or(0);
            }
        }
        let (object, section) = (ObjectKind::Image, None);
        self.push(Observation::ObjectClose { object, name, section, result, end, places });
    }

    /// A directory's barrier: an `object-name-sync` for each object whose
    /// final name it covers, else the directory's own line.
    fn directory_lines(&mut self, call: &LoggedCall, result: Outcome) {
        let owed: Vec<_> = self.names_owed.iter().filter(|o| o.0 == call.path).cloned().collect();
        if result == Outcome::Ok {
            self.names_owed.retain(|owed| owed.0 != call.path);
        }
        for (_, object, name) in &owed {
            self.push(Observation::ObjectNameSync { object: *object, name: *name, result });
        }
        if !owed.is_empty() {
            return;
        }
        let name = call.path.file_name().and_then(|name| name.to_str()).unwrap_or_default();
        if name == "log" {
            self.push(Observation::DirectorySync { directory: Directory::Tail, result });
        } else if name.starts_with("shard-") {
            self.push(Observation::DirectorySync { directory: Directory::Shard, result });
        }
    }

    /// A rename's lines, by the names it moves between: a recycled
    /// segment's old and new, the catalog's swap, the root's swap, an
    /// image's final name, whose barrier is then owed.
    fn rename_lines(
        &mut self,
        disk: &SimDisk,
        data_dir: &Path,
        call: &LoggedCall,
        result: Outcome,
    ) {
        let (source, held) = (call.source.as_deref(), result == Outcome::Ok);
        if let Some(id) = source.and_then(segment_of) {
            self.push(Observation::SegmentUnlink { id, result });
        }
        match DiskFile::of(&call.path) {
            Some(DiskFile::Segment) => {
                if let Some(id) = segment_of(&call.path) {
                    self.push(Observation::SegmentCreate { id, result });
                }
            }
            // A second swap that held in one take would read back the same
            // catalog. One that failed moved none: it is read back by no
            // one, so it is its own line and hides no other.
            Some(DiskFile::Meta) if held && self.take_swaps.contains(&call.path) => {
                self.unreadable("meta-swap");
            }
            Some(DiskFile::Meta) => {
                if held {
                    self.take_swaps.push(call.path.clone());
                }
                self.meta_swap(disk, data_dir, result);
            }
            // A swap that held begins another file: its offsets are its own.
            Some(DiskFile::Root) => {
                self.push(Observation::RootSwap { result });
                if result == Outcome::Ok {
                    self.roots.remove(&call.path);
                }
            }
            Some(DiskFile::Checkpoint) => {
                let (name, dir) = (image_of(&call.path), call.path.parent());
                if let (Outcome::Ok, Some(name), Some(dir)) = (result, name, dir) {
                    self.names_owed.push((dir.to_path_buf(), ObjectKind::Image, name));
                }
            }
            Some(
                DiskFile::RootStaging
                | DiskFile::MetaStaging
                | DiskFile::CheckpointStaging
                | DiskFile::Tier,
            )
            | None => {}
        }
    }

    /// The catalog's swap, with the sections it names and the ones it
    /// holds dropped, read back from `META`.
    fn meta_swap(&mut self, disk: &SimDisk, data_dir: &Path, result: Outcome) {
        let catalog = match result {
            Outcome::Ok => load_catalog_from(disk, data_dir).ok().flatten(),
            Outcome::Failed(_) => None,
        };
        let Some(catalog) = catalog else {
            self.push(Observation::MetaSwap { result, names: None, tombstones: None });
            return;
        };
        let mut names = Vec::new();
        for spec in &catalog.entries {
            if let Some(section) = section_of_name(&spec.name) {
                self.section_ns.insert(section, spec.id.0);
                names.push(section);
            }
        }
        names.sort_unstable();
        let mut tombstones: Vec<u32> =
            catalog.dropped.iter().filter_map(|&id| self.section_of(id)).collect();
        tombstones.sort_unstable();
        let (names, tombstones) = (Some(names), Some(tombstones));
        self.push(Observation::MetaSwap { result, names, tombstones });
    }

    fn remove_line(&mut self, call: &LoggedCall, result: Outcome, file: DiskFile) {
        match file {
            DiskFile::Segment => {
                if let Some(id) = segment_of(&call.path) {
                    self.push(Observation::SegmentUnlink { id, result });
                }
            }
            DiskFile::Checkpoint | DiskFile::CheckpointStaging => {
                if let Some(name) = image_of(&call.path) {
                    let object = ObjectKind::Image;
                    self.names_owed.retain(|owed| (owed.1, owed.2) != (object, name));
                    self.push(Observation::ObjectUnlink { object, name, result });
                }
            }
            DiskFile::Root
            | DiskFile::RootStaging
            | DiskFile::Meta
            | DiskFile::MetaStaging
            | DiskFile::Tier => {}
        }
    }
}

/// What [`TraceWriter::cmd`] gives the client: the command's ordinal, and
/// the place a write's value carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CmdSent {
    pub ordinal: u32,
    pub place: Option<u32>,
}

/// One frame read from a tail file: where it lies and its records.
#[derive(Debug)]
struct Frame {
    begin_bytes: u32,
    end_bytes: u32,
    first_lsn: Lsn,
    records: Vec<(Lsn, RecordRead)>,
}

/// A tail or image record as the trace reads it.
#[derive(Clone, Copy, Debug)]
enum RecordRead {
    Set {
        ns: u32,
        key: Option<u32>,
        place: Option<u32>,
    },
    Del {
        ns: u32,
        key: Option<u32>,
    },
    /// No write of a program.
    Other,
}

impl RecordRead {
    fn of(record: &RecordView<'_>) -> RecordRead {
        match *record {
            RecordView::StringPostImage { ns, key, value } => {
                RecordRead::Set { ns: ns.0, key: key_of_bytes(key), place: place_of_value(value) }
            }
            RecordView::Delete { ns, key } => RecordRead::Del { ns: ns.0, key: key_of_bytes(key) },
            RecordView::ExpireAt { .. }
            | RecordView::NsOp { .. }
            | RecordView::CkptBegin { .. }
            | RecordView::DocDelta { .. }
            | RecordView::DocFull { .. }
            | RecordView::ColdDisplace { .. }
            | RecordView::StringExtentRef { .. } => RecordRead::Other,
        }
    }
}

/// A variant's name in the trace's words: `InvalidData` is `invalid-data`.
fn kebab(name: &str) -> String {
    let mut word = String::new();
    for letter in name.chars() {
        if letter.is_ascii_uppercase() && !word.is_empty() {
            word.push('-');
        }
        word.push(letter.to_ascii_lowercase());
    }
    word
}

fn is_root(path: &Path) -> bool {
    DiskFile::of(path) == Some(DiskFile::Root)
}

fn is_segment(path: &Path) -> bool {
    DiskFile::of(path) == Some(DiskFile::Segment)
}

/// The id a tail segment's path names.
fn segment_of(path: &Path) -> Option<u32> {
    parse_segment_file_name(path.file_name()?.to_str()?).map(|id| id.0)
}

/// The name an image's path gives it, staged or final: its number, and no
/// epoch.
fn image_of(path: &Path) -> Option<ObjectName> {
    let name = path.file_name()?.to_str()?;
    let counter = parse_ick_file_name(name.strip_suffix(".new").unwrap_or(name))?;
    Some(ObjectName { epoch: 0, counter })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    fn text(observation: &Observation) -> String {
        format!("{} {}", observation.name(), observation.fields())
    }

    /// The trace's lines after its head, joined.
    fn body(writer: &mut TraceWriter) -> String {
        writer.finish().lines().skip(1).collect::<Vec<_>>().join("; ")
    }

    fn rests(writer: &TraceWriter) -> Vec<u32> {
        let rest = |line: &Observation| match line {
            Observation::Rest { quiet_steps } => Some(*quiet_steps),
            _ => None,
        };
        writer.lines().iter().filter_map(rest).collect()
    }

    /// One row a line of the grammar, every kind among them: a field out
    /// of its place, a value with no `-` or a kind with no row turns it.
    #[test]
    fn each_kind_prints_its_fields_in_the_grammars_order() {
        let (ok, cell) = (Outcome::Ok, 0);
        let (image, name) = (ObjectKind::Image, ObjectName { epoch: 1, counter: 2 });
        let own = || vec![EditLine::Own { epoch: 1 }];
        let refused = BootOutcome::Refused("lost-block".to_owned());
        let set = Command::Set;
        let rows = vec![
            (Observation::Boot { cell }, "boot 0"),
            (Observation::BootEnd { cell, outcome: BootOutcome::Ok }, "boot-end 0 ok"),
            (Observation::BootEnd { cell, outcome: refused }, "boot-end 0 lost-block"),
            (Observation::Stopped { cell }, "stopped 0"),
            (Observation::Kill { cell }, "kill 0"),
            (Observation::Power { cell, seed: Some(7) }, "power 0 7"),
            (Observation::Power { cell, seed: None }, "power 0 -"),
            (Observation::Tick { cell }, "tick 0"),
            (Observation::Rot { cell, file: LostFile::Tail, block: 2 }, "rot 0 tail 2"),
            (Observation::Rot { cell, file: LostFile::Root, block: 0 }, "rot 0 root 0"),
            (Observation::Stop { cell }, "stop 0"),
            (Observation::SpaceFault { cell }, "spacefault 0"),
            (Observation::SyncFault { cell }, "syncfault 0"),
            (
                Observation::Cmd { ordinal: 1, command: set, section: Some(0), key: Some(1) },
                "cmd 1 set 0 1",
            ),
            (
                Observation::Cmd {
                    ordinal: 2,
                    command: Command::Drop,
                    section: Some(1),
                    key: None,
                },
                "cmd 2 drop 1 -",
            ),
            (Observation::Reply { ordinal: 1, class: ReplyClass::Ok }, "reply 1 ok"),
            (Observation::Reply { ordinal: 2, class: ReplyClass::Refused }, "reply 2 refused"),
            (Observation::Rest { quiet_steps: 64 }, "rest 64"),
            (
                Observation::RootWrite {
                    offset: Some(8),
                    length: Some(64),
                    result: ok,
                    edits: own(),
                },
                "root-write 8 64 ok own:e=1",
            ),
            (Observation::RootSync { result: Outcome::Failed("ENOSPC") }, "root-sync ENOSPC"),
            (
                Observation::SnapWrite {
                    offset: None,
                    length: None,
                    result: ok,
                    edits: Vec::new(),
                },
                "snap-write - - ok",
            ),
            (Observation::SnapSync { result: ok }, "snap-sync ok"),
            (Observation::RootSwap { result: ok }, "root-swap ok"),
            (
                Observation::TailWrite { segment: 0, end: 2, result: ok, places: vec![1, 2] },
                "tail-write 0 2 ok 1,2",
            ),
            (
                Observation::TailWrite { segment: 1, end: 2, result: ok, places: Vec::new() },
                "tail-write 1 2 ok -",
            ),
            (
                Observation::TailSync { segment: 0, end: 2, result: Outcome::Failed("FAILED") },
                "tail-sync 0 2 FAILED",
            ),
            (Observation::SegmentCreate { id: 1, result: ok }, "segment-create 1 ok"),
            (Observation::SegmentUnlink { id: 0, result: ok }, "segment-unlink 0 ok"),
            (
                Observation::DirectorySync { directory: Directory::Tail, result: ok },
                "directory-sync tail ok",
            ),
            (
                Observation::DirectorySync { directory: Directory::Shard, result: ok },
                "directory-sync shard ok",
            ),
            (
                Observation::ObjectCreate { object: image, name, section: None, result: ok },
                "object-create i 1.2 - ok",
            ),
            (
                Observation::ObjectClose {
                    object: ObjectKind::TierFile,
                    name,
                    section: Some(0),
                    result: ok,
                    end: 3,
                    places: vec![3],
                },
                "object-close f 1.2 0 ok 3 3",
            ),
            (
                Observation::ObjectNameSync { object: image, name, result: ok },
                "object-name-sync i 1.2 ok",
            ),
            (
                Observation::ObjectUnlink { object: image, name, result: ok },
                "object-unlink i 1.2 ok",
            ),
            (
                Observation::MetaSwap {
                    result: ok,
                    names: Some(vec![0, 1]),
                    tombstones: Some(vec![]),
                },
                "meta-swap ok 0,1 -",
            ),
            (
                Observation::MetaSwap {
                    result: Outcome::Failed("INJECTED"),
                    names: None,
                    tombstones: None,
                },
                "meta-swap INJECTED - -",
            ),
            (Observation::ManifestSwap { result: ok }, "manifest-swap ok"),
            (
                Observation::Landed { offset: None, how: LandedHow::Sync, edits: own() },
                "landed - sync own:e=1",
            ),
            (
                Observation::Landed { offset: Some(64), how: LandedHow::Boot, edits: own() },
                "landed 64 boot own:e=1",
            ),
            (
                Observation::Kept { root_end: None, tail_end: 2, listing: vec![], holes: vec![] },
                "kept - 2 -",
            ),
            (
                Observation::Kept {
                    root_end: Some(128),
                    tail_end: 3,
                    listing: vec![0, 1],
                    holes: vec![2],
                },
                "kept 128 3 0,1 2",
            ),
        ];
        for (observation, line) in &rows {
            assert_eq!(text(observation), *line);
        }
        let kinds: BTreeSet<_> = rows.iter().map(|(observation, _)| observation.name()).collect();
        assert_eq!(kinds.len(), 31, "each kind of step has a row here");
    }

    /// At the cap less one, at it, one past it and two past it: the line
    /// that crosses is kept and the next is counted.
    #[test]
    fn the_line_that_crosses_the_cap_is_kept_and_the_next_counted() {
        let cap = ROOT_TRACE_STEPS_MAX;
        for (acts, kept, past) in
            [(cap - 1, cap - 1, 0), (cap, cap, 0), (cap + 1, cap + 1, 0), (cap + 2, cap + 1, 1)]
        {
            let mut writer = TraceWriter::new("node", 7);
            for _ in 0..acts {
                writer.tick(0);
            }
            assert_eq!((writer.lines().len(), writer.counts().lines_past), (kept, past));
            assert!(writer.finish().ends_with(&format!("\nend {kept} unlogged=0\n")));
        }
    }

    /// A node dropped while it lives was killed; a cut that follows with
    /// no line between is that end; a refused boot and a stop end a life
    /// in their own lines, and the drop after them writes none.
    #[test]
    fn a_nodes_end_is_a_kill_a_cut_its_refusal_or_its_stop() {
        let (disk, dir) = (SimDisk::new(), Path::new("node"));
        let booted = || {
            let mut writer = TraceWriter::new("node", 7);
            writer.boot(&disk, dir, 1);
            writer
        };
        let mut killed = booted();
        killed.node_gone();
        assert_eq!(body(&mut killed), "1 boot 0; 2 kill 0; end 2 unlogged=0");
        let mut cut = booted();
        cut.node_gone();
        cut.power(Some(9));
        assert_eq!(body(&mut cut), "1 boot 0; 2 power 0 9; end 2 unlogged=0");
        let mut refused = booted();
        refused.node_gone();
        refused.boot_refused(io::ErrorKind::InvalidData);
        assert_eq!(body(&mut refused), "1 boot 0; 2 boot-end 0 invalid-data; end 2 unlogged=0");
        let mut stopped = booted();
        stopped.stop();
        stopped.stopped();
        stopped.node_gone();
        assert_eq!(body(&mut stopped), "1 boot 0; 2 stop 0; 3 stopped 0; end 3 unlogged=0");
        let mut again = booted();
        again.node_gone();
        again.boot(&disk, dir, 1);
        assert_eq!(body(&mut again), "1 boot 0; 2 kill 0; 3 boot 0; end 3 unlogged=0");
    }

    /// A rest is written at the quiet steps' count, once; a command with
    /// no reply and a timer due each hold it, and the count starts again.
    #[test]
    fn a_rest_is_written_once_after_the_quiet_steps_and_held_by_a_reply_or_a_timer() {
        let (quiet, due) = (
            StepFacts { ready: true, timers_past: true },
            StepFacts { ready: true, timers_past: false },
        );
        let steps = |writer: &mut TraceWriter, count: u32, facts: StepFacts| {
            for _ in 0..count {
                writer.step(facts);
            }
        };
        let mut writer = TraceWriter::new("node", 7);
        writer.boot(&SimDisk::new(), Path::new("node"), 1);
        steps(&mut writer, ROOT_TRACE_QUIET_STEPS - 1, quiet);
        assert_eq!(rests(&writer), [0; 0], "one step short of a rest");
        steps(&mut writer, 1, quiet);
        steps(&mut writer, ROOT_TRACE_QUIET_STEPS, quiet);
        assert_eq!(rests(&writer), [ROOT_TRACE_QUIET_STEPS], "one rest a quiet stretch");
        let sent = writer.cmd(Command::Checkpoint, None, None);
        steps(&mut writer, ROOT_TRACE_QUIET_STEPS, quiet);
        assert_eq!(rests(&writer).len(), 1, "a reply unread holds the rest");
        writer.reply(sent.ordinal, ReplyClass::Ok);
        steps(&mut writer, ROOT_TRACE_QUIET_STEPS, quiet);
        assert_eq!(rests(&writer).len(), 2, "the reply read, the node rests again");
        steps(&mut writer, 1, due);
        steps(&mut writer, ROOT_TRACE_QUIET_STEPS - 1, quiet);
        assert_eq!(rests(&writer).len(), 2, "a timer due starts the count again");
        steps(&mut writer, 1, quiet);
        assert_eq!(rests(&writer).len(), 3);
    }

    /// Two swaps of the catalog in one take read back one catalog: the
    /// second is no line, and the `end` line counts both.
    #[test]
    fn a_second_swap_of_one_take_is_counted_and_is_no_line() {
        use inf_log::fs::SegmentFs;
        let (disk, dir) = (SimDisk::new(), Path::new("node"));
        disk.create_dir_all(dir).expect("the data directory");
        let mut writer = TraceWriter::new("node", 7);
        writer.boot(&disk, dir, 1);
        for _ in 0..2 {
            drop(disk.create_meta(&dir.join("META.new")).expect("the staged catalog"));
            disk.rename(&dir.join("META.new"), &dir.join("META")).expect("the swap");
        }
        let text = body(&mut writer);
        assert_eq!(text, "1 boot 0; 2 meta-swap ok - -; end 2 unlogged=0 meta-swap=2");
        assert_eq!(writer.counts().calls_unreadable, 1);
    }

    /// A swap that failed moved no catalog, so it hides no swap of its take
    /// and none hides it: the swap that held between two that failed is
    /// read back, and each of the three is a line.
    #[test]
    fn a_failed_swap_hides_no_swap_of_its_take() {
        use inf_log::fs::SegmentFs;
        let (disk, dir) = (SimDisk::new(), Path::new("node"));
        disk.create_dir_all(dir).expect("the data directory");
        let mut writer = TraceWriter::new("node", 7);
        writer.boot(&disk, dir, 1);
        let swap = || disk.rename(&dir.join("META.new"), &dir.join("META"));
        swap().expect_err("no staged catalog");
        drop(disk.create_meta(&dir.join("META.new")).expect("the staged catalog"));
        swap().expect("the swap");
        swap().expect_err("no staged catalog");
        let text = body(&mut writer);
        let wanted = "1 boot 0; 2 meta-swap ENOENT - -; 3 meta-swap ok - -; \
                      4 meta-swap ENOENT - -; end 4 unlogged=0 meta-swap=3";
        assert_eq!(text, wanted);
        assert_eq!(writer.counts().calls_unreadable, 0);
    }

    use inf_log::fs::{SegmentFile, SegmentFs};
    use inf_log::{FRAME_HEADER_LEN, FrameBuilder, FrameLayout, FrameStamp, NsId};

    use super::super::fold::encode_frame;
    use super::super::reader::{Edit, FORMAT_EPOCH};

    fn own(epoch: u32) -> Edit {
        Edit::Own { epoch, nonce: [7; 16], format: FORMAT_EPOCH, key_hash: 9 }
    }

    /// A booted writer over an empty shard, and its `ROOT`, open.
    fn rooted() -> (SimDisk, TraceWriter, <SimDisk as SegmentFs>::File) {
        let (disk, dir) = (SimDisk::new(), Path::new("node"));
        disk.create_dir_all(&dir.join("shard-0/log")).expect("the shard");
        let mut writer = TraceWriter::new("node", 7);
        writer.boot(&disk, dir, 1);
        let root = disk.create_meta(&dir.join("shard-0/ROOT")).expect("the root");
        (disk, writer, root)
    }

    /// Writes one frame of `edits` at `at`; the frame's length.
    fn send(root: &mut impl SegmentFile, at: u64, epoch: u32, edits: &[Edit]) -> u64 {
        let frame = encode_frame(at, epoch, edits).expect("a frame");
        root.write_at(at, &frame).expect("the root's write");
        frame.len() as u64
    }

    /// A frame is landed by the barrier that covers its write, once: the
    /// write's line holds its edits, a barrier with nothing written lands
    /// nothing, and the same bytes written again are no second landing.
    #[test]
    fn a_frame_lands_at_the_barrier_that_covers_its_write() {
        let (_disk, mut writer, mut root) = rooted();
        let birth = send(&mut root, 0, 1, &[own(1)]);
        root.sync_data().expect("the barrier");
        root.sync_data().expect("a barrier over nothing");
        let create = Edit::Create { section: 0, start: 1, namespace: 16, partition: 0 };
        send(&mut root, birth, 1, &[Edit::Counted { epoch: 0, end: 0 }, create]);
        writer.tick(0);
        root.sync_data().expect("the batch's barrier");
        send(&mut root, 0, 1, &[own(1)]);
        root.sync_data().expect("the same bytes again");
        let wanted = "1 boot 0; 2 root-write 0 65 ok own:e=1; 3 root-sync ok; \
                      4 landed 0 sync own:e=1; 5 root-sync ok; \
                      6 root-write 65 74 ok counted:e=0:end=0 create:s=0:start=1; \
                      7 tick 0; 8 root-sync ok; \
                      9 landed 65 sync counted:e=0:end=0 create:s=0:start=1; \
                      10 root-write 0 65 ok own:e=1; 11 root-sync ok; \
                      end 11 unlogged=0 root-sync=4 root-write=3";
        assert_eq!(body(&mut writer), wanted);
        assert_eq!(writer.counts().frames_unread, 0);
    }

    /// A frame written below the root's end is landed at its own write's
    /// offset; a write that leaves no whole frame lands nothing and is
    /// counted; a second write over one span in one take is no line, and
    /// the first's line reads the bytes the second left, a frame of an
    /// epoch that is not its owner's.
    #[test]
    fn a_frame_below_the_end_lands_at_its_writes_offset() {
        let (_disk, mut writer, mut root) = rooted();
        let birth = send(&mut root, 0, 1, &[own(1)]);
        let second = birth + send(&mut root, birth, 2, &[own(2)]);
        root.sync_data().expect("the barrier");
        writer.tick(0);
        send(&mut root, birth, 1, &[Edit::Yield { epoch: 1 }]);
        root.write_at(second, b"no frame").expect("a write of no frame");
        root.sync_data().expect("the barrier");
        writer.tick(0);
        send(&mut root, second, 2, &[Edit::Yield { epoch: 2 }]);
        send(&mut root, second, 2, &[Edit::Segment { upto: 4 }]);
        let wanted = "1 boot 0; 2 root-write 0 65 ok own:e=1; 3 root-write 65 65 ok own:e=2; \
                      4 root-sync ok; 5 landed 0 sync own:e=1; 6 landed 65 sync own:e=2; 7 tick 0; \
                      8 root-write 65 37 ok yield; 9 root-write 130 8 ok; 10 root-sync ok; \
                      11 landed 65 sync yield; 12 tick 0; 13 root-write 130 37 ok segment; \
                      end 13 unlogged=0 root-sync=2 root-write=6";
        assert_eq!(body(&mut writer), wanted);
        assert_eq!((writer.counts().frames_unread, writer.counts().calls_unreadable), (1, 1));
    }

    /// A boot prints the frames no line printed, then what it keeps. Of a
    /// first life whose batch was written and never synced: the batch,
    /// found at the boot. Of a file torn at its end: the cut's offset. Of
    /// a frame lost under a later one: the file's length, nothing cut. A
    /// shard with no root and no tail file has no `kept` line.
    #[test]
    fn a_boot_prints_the_frames_first_seen_and_what_it_keeps() {
        let (disk, mut writer, mut root) = rooted();
        let dir = Path::new("node");
        let birth = send(&mut root, 0, 1, &[own(1)]);
        root.sync_data().expect("the barrier");
        let batch = birth + send(&mut root, birth, 1, &[Edit::Counted { epoch: 0, end: 0 }]);
        writer.node_gone();
        writer.boot(&disk, dir, 1);
        root.write_at(batch, &[b'I'; 30]).expect("a torn frame");
        writer.node_gone();
        writer.boot(&disk, dir, 1);
        let third = batch + send(&mut root, batch, 2, &[own(2)]);
        root.write_at(birth + 20, &[0xFF]).expect("a lost block");
        writer.node_gone();
        writer.boot(&disk, dir, 1);
        let wanted = format!(
            "1 boot 0; 2 root-write 0 65 ok own:e=1; 3 root-sync ok; 4 landed 0 sync own:e=1; \
             5 root-write 65 45 ok counted:e=0:end=0; 6 kill 0; 7 boot 0; \
             8 landed 65 boot counted:e=0:end=0; 9 kept {batch} 0 -; \
             10 root-write {batch} 30 ok; 11 kill 0; 12 boot 0; 13 kept {batch} 0 -; \
             14 root-write {batch} 65 ok own:e=2; 15 root-write 85 1 ok; 16 kill 0; 17 boot 0; \
             18 kept {third} 0 -; end 18 unlogged=0 root-sync=1 root-write=5"
        );
        assert_eq!(body(&mut writer), wanted);
    }

    /// A write no barrier covered is owed no line past the next boot: the
    /// next life's barrier lands nothing of it and counts nothing unread.
    /// A swap that held begins another file: a frame at an offset the old
    /// file's line printed is landed again.
    #[test]
    fn a_boot_and_a_swap_each_begin_the_roots_lines_again() {
        let (disk, mut writer, mut root) = rooted();
        let shard = Path::new("node/shard-0");
        root.write_at(0, b"no frame").expect("a write of no frame");
        writer.node_gone();
        writer.boot(&disk, Path::new("node"), 1);
        root.sync_data().expect("the next life's barrier");
        writer.tick(0);
        assert_eq!(writer.counts().frames_unread, 0);
        send(&mut root, 0, 1, &[own(1)]);
        root.sync_data().expect("the birth's barrier");
        writer.tick(0);
        let mut staged = disk.create_meta(&shard.join("ROOT.new")).expect("a second file");
        send(&mut staged, 0, 1, &[own(1)]);
        disk.rename(&shard.join("ROOT.new"), &shard.join("ROOT")).expect("the swap");
        writer.tick(0);
        send(&mut staged, 0, 1, &[own(1)]);
        staged.sync_data().expect("the new file's barrier");
        let wanted = "1 boot 0; 2 root-write 0 8 ok; 3 kill 0; 4 boot 0; 5 kept 0 0 -; \
                      6 root-sync ok; 7 tick 0; 8 root-write 0 65 ok own:e=1; 9 root-sync ok; \
                      10 landed 0 sync own:e=1; 11 tick 0; 12 snap-write 0 65 ok; \
                      13 root-swap ok; 14 tick 0; 15 root-write 0 65 ok own:e=1; \
                      16 root-sync ok; 17 landed 0 sync own:e=1; \
                      end 17 unlogged=0 root-swap=1 root-sync=3 root-write=3 snap-write=1";
        assert_eq!(body(&mut writer), wanted);
    }

    /// The tail a boot finds: three frames placed, the second lost. The
    /// end is the third's place, a record behind the lost block; the hole
    /// is named; the listing is the directory's. With the third lost too,
    /// the end is the first's and nothing below it is gone.
    #[test]
    fn a_kept_line_names_the_tails_end_its_files_and_its_holes() {
        let disk = SimDisk::new();
        let log = Path::new("node/shard-0/log");
        disk.create_dir_all(log).expect("the shard");
        let mut writer = TraceWriter::new("node", 7);
        writer.boot(&disk, Path::new("node"), 1);
        let path = log.join(inf_log::segment_file_name(SegmentId(0)));
        let mut file = disk.create_segment(&path, 0).expect("a tail file");
        let mut begins = Vec::new();
        for place in 1..=3_u32 {
            let begin_bytes = u32::try_from(file.file_size().expect("a size")).expect("a segment");
            // A frame states its first record's cursor, one header past its base.
            let first_lsn = Lsn::new(SegmentId(0), begin_bytes + FRAME_HEADER_LEN as u32);
            let mut builder = FrameBuilder::new();
            let (key, value) = (key_bytes(0), value_bytes(place));
            builder.append(&RecordView::StringPostImage { ns: NsId(16), key: &key, value: &value });
            let stamp = FrameStamp { epoch: 1, seq: u64::from(place), covered_lsn: 0 };
            let frame = builder.finalize(first_lsn, stamp, FrameLayout::Packed).to_vec();
            file.write_at(u64::from(begin_bytes), &frame).expect("a tail write");
            let (path, places) = (path.clone(), vec![place]);
            writer.tail.frames.push(PlacedFrame { path, begin_bytes, first_lsn, places });
            begins.push(u64::from(begin_bytes));
        }
        assert_eq!(writer.tail_kept(&disk, log), (3, vec![0], vec![]));
        file.write_at(begins[1] + 12, &[0xFF; 4]).expect("a lost block");
        assert_eq!(writer.tail_kept(&disk, log), (3, vec![0], vec![2]));
        file.write_at(begins[2] + 12, &[0xFF; 4]).expect("a second");
        assert_eq!(writer.tail_kept(&disk, log), (1, vec![0], vec![]));
        assert_eq!(writer.tail_kept(&disk, Path::new("node/shard-1/log")), (0, vec![], vec![]));
        let kept =
            Observation::Kept { root_end: None, tail_end: 1, listing: vec![0], holes: vec![] };
        writer.node_gone();
        writer.boot(&disk, Path::new("node"), 1);
        assert_eq!(writer.lines().last(), Some(&kept), "a tail file and no root");
    }
}
