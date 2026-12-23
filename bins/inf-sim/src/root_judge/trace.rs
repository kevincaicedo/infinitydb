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
//! file and did not read before it, one read again in a rewrite among them;
//! its end is the last of them, else the last place in the tail. A
//! `tail-sync`'s end is the tail's durable end after it: the last place with
//! no record at or before it, in any file, that is under no barrier.
//!
//! The `end` line counts the lines the grammar owes each logged call, read
//! off the entry alone, never the lines written: a call whose line cannot
//! be read back, or that the writer dropped, is a trace with fewer lines of
//! that kind than its `end` states.
//!
//! What the tree does not know is not guessed. An image's path names a
//! number and no epoch, so its name's epoch prints 0; an image is its
//! cell's, so its section prints `-`. A call that failed prints an errno's
//! name where its error kind has one, else `FAILED`, and `INJECTED` where
//! a fault point fired in it.

use std::collections::BTreeMap;
use std::io;
use std::ops::Bound;
use std::path::{Path, PathBuf};

use inf_log::ckpt::{IckReaderConfig, parse_ick_file_name, read_ick};
use inf_log::fs::sim::{CallCursor, CallResult, DiskCall, DiskFile, Layer, LoggedCall};
use inf_log::{
    DEFAULT_MAX_FRAME_LEN, Lsn, ReadError, ReaderConfig, RecordView, SegmentId, SegmentReader,
    decode_frame, parse_segment_file_name,
};
use inf_server::{SimDisk, load_catalog_from};

use super::fold::{EditLine, FrameLines, RootFold, read_root};
use super::reader::{self, FrameRead, read_frame};
use crate::limits::{ROOT_JUDGE_LINES_HELD_MAX, ROOT_TRACE_QUIET_STEPS, ROOT_TRACE_STEPS_MAX};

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

/// A tail file as the trace has read it.
#[derive(Debug, Default)]
struct TailFile {
    path: PathBuf,
    /// The byte offset past the last frame placed.
    read_to: u64,
    /// The spans no barrier covers, in no order: a write the disk logged
    /// durable takes its own span out.
    volatile: Vec<Span>,
}

/// A byte span of one file, `[begin, end)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Span {
    begin: u64,
    end: u64,
}

impl Span {
    fn meets(self, other: Span) -> bool {
        self.begin < other.end && other.begin < self.end
    }
}

impl TailFile {
    /// A barrier on the file ended: of what was volatile, only what lies in
    /// the span it left stays so.
    fn synced(&mut self, left: Option<Span>) {
        self.volatile.retain_mut(|span| {
            let Some(left) = left.filter(|left| left.meets(*span)) else { return false };
            *span = Span { begin: span.begin.max(left.begin), end: span.end.min(left.end) };
            true
        });
    }

    fn wrote(&mut self, span: Span, durable: bool) {
        let mut kept = Vec::new();
        for old in self.volatile.drain(..) {
            if !old.meets(span) {
                kept.push(old);
                continue;
            }
            let head = Span { begin: old.begin, end: span.begin };
            let tail = Span { begin: span.end, end: old.end };
            kept.extend([head, tail].into_iter().filter(|piece| piece.begin < piece.end));
        }
        // A write that follows the last one's end extends it: a file
        // written in order holds one span.
        match kept.last_mut().filter(|last| !durable && last.end == span.begin) {
            Some(last) => last.end = span.end,
            None if durable => {}
            None => kept.push(span),
        }
        self.volatile = kept;
    }
}

/// A placed record: its place, and the bytes of the frame that holds it.
#[derive(Clone, Copy, Debug)]
struct Placed {
    place: u32,
    frame: Span,
}

/// What the tail's reader has read: each file, and each placed record by
/// its address, which orders them as the tail does.
#[derive(Debug, Default)]
struct TailRead {
    files: BTreeMap<u32, TailFile>,
    placed: BTreeMap<Lsn, Placed>,
    /// The last record of the tail's durable prefix.
    durable_to: Option<Lsn>,
    /// The last place in a file that lost its name ([`Self::retired`]).
    retired_to: u32,
}

impl TailRead {
    /// The place of the tail's last record.
    fn written_end(&self) -> u32 {
        self.placed.last_key_value().map_or(self.retired_to, |(_, placed)| placed.place)
    }

    /// The place of the last record behind which, in every file, no record
    /// is under no barrier: a later file's barrier proves nothing about an
    /// earlier one's bytes.
    fn durable_end(&mut self) -> u32 {
        let from = self.durable_to.map_or(Bound::Unbounded, Bound::Excluded);
        for (&lsn, placed) in self.placed.range((from, Bound::Unbounded)) {
            let file = self.files.get(&lsn.segment.0);
            if file.is_some_and(|f| f.volatile.iter().any(|span| span.meets(placed.frame))) {
                break;
            }
            self.durable_to = Some(lsn);
        }
        let last = self.durable_to.and_then(|lsn| self.placed.get(&lsn));
        last.map_or(self.retired_to, |placed| placed.place)
    }

    /// Drops `segment`'s records `gone` accepts: their bytes are no longer
    /// in the file. The durable prefix is walked again from its start.
    fn forget(&mut self, segment: u32, gone: impl Fn(&Lsn, &Placed) -> bool) {
        self.placed.retain(|lsn, placed| lsn.segment.0 != segment || !gone(lsn, placed));
        self.durable_to = None;
    }

    /// `segment`'s file lost its name, unlinked or recycled: its durable
    /// records are behind every live start, so none is a hole at a later
    /// boot and the tail's ends are no lower than theirs. A record under no
    /// barrier stays placed, and a boot names it.
    fn retired(&mut self, segment: u32) {
        self.durable_end();
        let durable = self.durable_to;
        let gone = |lsn: &Lsn| lsn.segment.0 == segment && Some(*lsn) <= durable;
        let last = self.placed.iter().filter(|(lsn, _)| gone(lsn)).map(|(_, held)| held.place);
        self.retired_to = last.max().map_or(self.retired_to, |last| last.max(self.retired_to));
        self.placed.retain(|lsn, _| !gone(lsn));
        self.durable_to = None;
    }

    /// `segment`'s name reaches a new file: nothing of an older one is in it.
    fn renewed(&mut self, segment: u32) {
        self.files.remove(&segment);
        self.forget(segment, |_, _| true);
    }
}

/// The fold of one root file's whole frames below an offset, kept from read
/// to read: a file read frame by frame in rising order is folded once.
#[derive(Debug, Default)]
struct RootCursor {
    fold: RootFold,
    to: u64,
}

impl RootCursor {
    /// The whole frame at `at` of a root file's `bytes`, with its edits'
    /// words as the fold of the whole frames ahead of it reads them; `None`
    /// where that place holds no whole frame. A read below the fold begins
    /// it again.
    fn frame_at(&mut self, bytes: &[u8], at: u64) -> Option<FrameLines> {
        if at < self.to {
            *self = RootCursor::default();
        }
        // Each turn passes one whole frame below `at`, or ends.
        while self.to < at {
            let rest = bytes.get(usize::try_from(self.to).ok()?..)?;
            let FrameRead::Whole(frame) = read_frame(rest, self.to) else { break };
            if self.fold.land(&frame).is_err() {
                break;
            }
            self.to = frame.end_bytes();
        }
        let rest = bytes.get(usize::try_from(at).ok()?..)?;
        let FrameRead::Whole(frame) = read_frame(rest, at) else { return None };
        let lines = self.fold.lines(&frame);
        Some((frame, lines))
    }

    /// A write at `at`: bytes under the fold changed, and it begins again.
    fn wrote(&mut self, at: u64) {
        if at < self.to {
            *self = RootCursor::default();
        }
    }
}

/// What the root's reader has printed of one `ROOT` file.
#[derive(Debug, Default)]
struct RootSeen {
    /// Each landed frame's offset and `crc`: a frame is printed once while
    /// the file holds it. A boot keeps the ones it read.
    landed: BTreeMap<u64, u32>,
    /// The spans written since the last barrier that held.
    unsynced: Vec<(u64, u64)>,
    /// The fold below the last write read back, and below the last frame a
    /// barrier landed: each reads the file in rising order.
    written: RootCursor,
    synced: RootCursor,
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

/// One line of the stream a judge reads, and the shard it is of: a cell's
/// own act, a call in the shard's directory, a read of its files. `None`
/// for the node's: a command, a reply, a rest, the data directory's swaps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Judged {
    pub shard: Option<u16>,
    pub line: Observation,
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
    /// Logged calls the grammar gives no line: a staging name's rename,
    /// barrier or sweep, a barrier on a directory that is neither a
    /// shard's, its tail's nor one with an object's name owed.
    pub calls_unmapped: u64,
    /// Logged calls with fewer lines than the grammar owes them: a second
    /// swap of one name or a second write over one span in one take, a tail
    /// call on a file with no name left, bytes the file's own reader
    /// refuses, a record no command sent, a tier file's call. The `end` line
    /// counts each under its kind.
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
    /// The lines an armed judge has not drained: every line, the ones past
    /// the text's cap among them.
    judged: Option<Vec<Judged>>,
    /// The shard of the call, the file or the cell whose lines are written.
    shard: Option<u16>,
    /// The disk's lines written, kept or past the cap.
    disk_lines: u64,
    /// The disk's lines owed, by kind: [`Self::kinds_owed`] of each call.
    owed: BTreeMap<&'static str, u64>,
    /// The disk's lines past the cap, by kind.
    past: BTreeMap<&'static str, u64>,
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
    /// The section of every namespace id a catalog has named, dropped ones
    /// among them.
    ns_section: BTreeMap<u32, u32>,
    /// Objects under their final name whose directory's barrier is owed.
    names_owed: Vec<(PathBuf, ObjectKind, ObjectName)>,
    /// The disk was cut since the last take: what the writer has read of
    /// the tail and the names is read again.
    cut: bool,
    /// The tail spans written and the names swapped in the take under
    /// way: a second one over either reads back what the first does.
    take_spans: Vec<(u32, Span)>,
    take_swaps: Vec<PathBuf>,
    /// The root spans written in the take under way, by file.
    take_root_spans: Vec<(PathBuf, u64, u64)>,
    /// The root files read in the take under way: one read a file.
    take_roots: BTreeMap<PathBuf, Vec<u8>>,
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
            judged: None,
            shard: None,
            disk_lines: 0,
            owed: BTreeMap::new(),
            past: BTreeMap::new(),
            disk: None,
            cells: 0,
            life: Life::None,
            end_owed: false,
            sent: Vec::new(),
            writes_sent: 0,
            unanswered: 0,
            tail: TailRead::default(),
            section_ns: BTreeMap::new(),
            ns_section: BTreeMap::new(),
            names_owed: Vec::new(),
            cut: false,
            take_spans: Vec::new(),
            take_swaps: Vec::new(),
            take_root_spans: Vec::new(),
            take_roots: BTreeMap::new(),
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

    /// Arms the judge's stream: from here every line is held for
    /// [`Self::drain_judged`], whatever the text's cap. The cap bounds the
    /// text a replay reads; a judge reads the run whole.
    pub fn arm_judge(&mut self) {
        self.judged.get_or_insert_with(Vec::new);
    }

    /// The lines written since the last drain, each with its shard; none
    /// where no judge is armed.
    pub fn drain_judged(&mut self) -> Vec<Judged> {
        self.judged.as_mut().map(std::mem::take).unwrap_or_default()
    }

    /// Appends one line. The line that crosses [`ROOT_TRACE_STEPS_MAX`] is
    /// kept, so a reader sees the trace past its cap; every later one is
    /// counted and not kept, and the `end` line counts no line it lacks.
    /// An armed judge is given the line first: the cap is the text's.
    ///
    /// # Panics
    /// When an armed judge holds [`ROOT_JUDGE_LINES_HELD_MAX`] lines: it
    /// did not drain, and a line dropped for it is a run judged blind.
    fn push(&mut self, observation: Observation) {
        self.disk_lines += u64::from(observation.source() == Source::Disk);
        if let Some(judged) = self.judged.as_mut() {
            assert!(judged.len() < ROOT_JUDGE_LINES_HELD_MAX, "the judge did not drain its lines");
            judged.push(Judged { shard: self.shard, line: observation.clone() });
        }
        if self.lines.len() > ROOT_TRACE_STEPS_MAX {
            self.counts.lines_past += 1;
            if observation.source() == Source::Disk {
                *self.past.entry(observation.name()).or_insert(0) += 1;
            }
            return;
        }
        self.lines.push(observation);
    }

    /// Whether a line pushed now reaches a reader: the text under its cap,
    /// or an armed judge. A line that reaches neither is read back from no
    /// file.
    fn reads_on(&self) -> bool {
        self.judged.is_some() || self.lines.len() <= ROOT_TRACE_STEPS_MAX
    }

    /// Appends one line of `shard`'s.
    fn push_in(&mut self, shard: u16, observation: Observation) {
        let outer = self.shard.replace(shard);
        self.push(observation);
        self.shard = outer;
    }

    fn each_cell(&mut self, line: impl Fn(u16) -> Observation) {
        for cell in 0..self.cells {
            self.push_in(cell, line(cell));
        }
    }

    /// A node's boot, before any cell exists: the first opens the cursor
    /// the run reads the disk's log through. The first shard is read as the
    /// last life left it, before the open writes a byte.
    ///
    /// # Panics
    /// When the last node lives: two nodes' calls are one log's.
    pub fn boot(&mut self, disk: &SimDisk, data_dir: &Path, cells: u16) {
        assert!(
            self.life == Life::None || self.life == Life::Ended,
            "a node booted beside a live one"
        );
        if self.disk.is_none() {
            self.disk = Some((disk.clone(), disk.call_cursor_oldest(), data_dir.to_path_buf()));
        }
        self.cells = cells;
        self.take_calls();
        self.life = Life::Booting;
        self.each_cell(|cell| Observation::Boot { cell });
        // A `landed` and a `kept` name no shard, as a call's line names none.
        self.shard = Some(0);
        self.boot_read(disk, &data_dir.join("shard-0"));
        self.shard = None;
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
    /// A frame the file no longer holds is printed again if it returns.
    fn boot_read(&mut self, disk: &SimDisk, shard: &Path) {
        let roots = disk.names_where(is_root);
        let root = roots.iter().find(|path| path.parent() == Some(shard));
        let mut root_end = None;
        if let Some((root, bytes)) = root.and_then(|root| Some((root, disk.contents(root)?))) {
            let read = read_root(&bytes);
            let whole = bytes.len() as u64;
            root_end = Some(read.verdict.as_ref().map_or(whole, |scan| scan.end_bytes));
            let mut found = BTreeMap::new();
            for (frame, edits) in read.kept.into_iter().chain(read.beyond) {
                found.insert(frame.at, frame.crc);
                self.landed(root, &frame, LandedHow::Boot, edits);
            }
            self.roots.insert(root.clone(), RootSeen { landed: found, ..RootSeen::default() });
        } else {
            self.roots.retain(|path, _| path.parent() != Some(shard));
        }
        let (tail_end, holes) = self.tail_kept(disk, &[]);
        let (names, log_dir) = (disk.names_where(is_segment), shard.join("log"));
        let listed = names.iter().filter(|path| path.parent() == Some(&*log_dir));
        let mut listing: Vec<u32> = listed.filter_map(|path| segment_of(path)).collect();
        listing.sort_unstable();
        if root_end.is_some() || !listing.is_empty() {
            self.push(Observation::Kept { root_end, tail_end, listing, holes });
        }
    }

    /// The tail as it reads now, and the writer's ends lowered to it: the
    /// last place that reads, and the holes, the places below it of which
    /// no copy reads. Each placed record is read where it was placed, at its
    /// own frame's offset, so one behind a lost block still reads. A hole
    /// stays placed, named at each boot. Every other record that no longer
    /// reads was taken, by a cut or a lost block: it is placed no more, so
    /// the written and the durable end are what reads, and the next write at
    /// its offset is read as any write below the end last read. A place in a
    /// file that lost its name is no hole, and holds the end up. A frame a
    /// write of `calls` reached is that write's to place.
    fn tail_kept(&mut self, disk: &SimDisk, calls: &[LoggedCall]) -> (u32, Vec<u32>) {
        let mut files = BTreeMap::new();
        for (&segment, file) in &self.tail.files {
            let writes = tail_writes(calls, segment);
            let first = writes.iter().map(|(_, span)| span.begin).min().unwrap_or(u64::MAX);
            files.insert(segment, (disk.contents(&file.path), first));
        }
        let reads = |(lsn, placed): &(Lsn, Placed)| {
            let Some((Some(bytes), first)) = files.get(&lsn.segment.0) else { return false };
            placed.frame.end <= *first && holds_record(bytes, placed.frame.begin, *lsn)
        };
        let placed = self.tail.placed.iter().map(|(&lsn, &placed)| (lsn, placed));
        let (kept, gone): (Vec<_>, Vec<_>) = placed.partition(reads);
        let read = kept.iter().map(|(_, placed)| placed.place);
        let end = read.fold(self.tail.retired_to, u32::max);
        let mut holes = Vec::new();
        for (lsn, placed) in gone {
            let copy = kept.iter().any(|(_, other)| other.place == placed.place);
            if placed.place < end && !copy {
                holes.push(placed.place);
                continue;
            }
            self.tail.placed.remove(&lsn);
        }
        self.tail.durable_to = None;
        holes.sort_unstable();
        holes.dedup();
        (end, holes)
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
        self.cut = true;
    }

    /// The harness's act on a node: the calls before it, then a count of
    /// quiet steps from 0, so a node that does nothing about the act is
    /// judged at a rest behind it.
    fn act(&mut self) {
        self.take_calls();
        self.quiet_steps = 0;
        self.rested = false;
    }

    /// The graceful stop the harness asks of the node.
    pub fn stop(&mut self) {
        self.act();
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
        self.act();
        self.push_in(cell, Observation::SpaceFault { cell });
    }

    /// The harness arms the disk to fail `cell`'s next tail sync.
    pub fn sync_fault(&mut self, cell: u16) {
        self.act();
        self.push_in(cell, Observation::SyncFault { cell });
    }

    /// The harness moves `cell`'s clock past a deadline.
    pub fn tick(&mut self, cell: u16) {
        self.act();
        self.push_in(cell, Observation::Tick { cell });
    }

    /// The harness loses `block` of `file` in `cell`'s shard.
    pub fn rot(&mut self, cell: u16, file: LostFile, block: u32) {
        self.act();
        self.push_in(cell, Observation::Rot { cell, file, block });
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
        for (kind, owed) in &self.owed {
            let lines = owed.saturating_sub(self.past.get(kind).copied().unwrap_or(0));
            if lines > 0 {
                text.push_str(&format!(" {kind}={lines}"));
            }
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
        self.take_roots.clear();
        if std::mem::take(&mut self.cut) {
            self.read_after_cut(&disk, &calls);
        }
        let mut tails = self.new_frames(&disk, &calls);
        for (at, call) in calls.iter().enumerate() {
            let owed = self.kinds_owed(&disk, call);
            for &kind in &owed {
                *self.owed.entry(kind).or_insert(0) += 1;
            }
            self.counts.calls_unmapped += u64::from(owed.is_empty());
            let before = self.disk_lines;
            if in_shard_0(&call.path) {
                self.shard = shard_of(&call.path);
                self.call_lines(&disk, &data_dir, (at, call), &mut tails);
                self.shard = None;
            }
            if self.disk_lines - before < owed.len() as u64 {
                self.counts.calls_unreadable += 1;
            }
        }
    }

    /// The lines the grammar owes one logged call, by kind, read off its
    /// entry alone. None is owed a call the grammar gives no line; each of
    /// those is named here. A call that no design makes is owed the line of
    /// its file's kind, which no arm writes.
    fn kinds_owed(&self, disk: &SimDisk, call: &LoggedCall) -> Vec<&'static str> {
        let ok = call.result == CallResult::Ok;
        match call.call {
            DiskCall::Write { file, durable, .. } => match file {
                DiskFile::Segment if durable && ok => vec!["tail-write", "tail-sync"],
                DiskFile::Segment => vec!["tail-write"],
                DiskFile::Root => vec!["root-write"],
                DiskFile::RootStaging => vec!["snap-write"],
                DiskFile::Meta
                | DiskFile::MetaStaging
                | DiskFile::Checkpoint
                | DiskFile::CheckpointStaging
                | DiskFile::Tier => Vec::new(),
            },
            DiskCall::Sync { file, .. } => match file {
                DiskFile::Segment => vec!["tail-sync"],
                DiskFile::CheckpointStaging | DiskFile::Tier => vec!["object-close"],
                DiskFile::Root => vec!["root-sync"],
                DiskFile::RootStaging => vec!["snap-sync"],
                // The catalog's barrier ahead of its swap, and one on an
                // image already named, whose close is its staged barrier.
                DiskFile::Meta | DiskFile::MetaStaging | DiskFile::Checkpoint => Vec::new(),
            },
            DiskCall::SegmentCreate { .. } => vec!["segment-create"],
            DiskCall::CheckpointCreate { .. } | DiskCall::CreateTier { .. } => {
                vec!["object-create"]
            }
            DiskCall::UnlinkTier | DiskCall::RemoveTier => vec!["object-unlink"],
            DiskCall::ManifestRename => vec!["manifest-swap"],
            DiskCall::FinalClose => Vec::new(),
            DiskCall::DirectorySync => {
                let names = self.names_covered(disk, call).count();
                match directory_of(&call.path) {
                    _ if names > 0 => vec!["object-name-sync"; names],
                    Some(_) => vec!["directory-sync"],
                    // The data directory's, and an images' directory with
                    // no name owed.
                    None => Vec::new(),
                }
            }
            DiskCall::Remove { file } => match file {
                DiskFile::Segment => vec!["segment-unlink"],
                DiskFile::Checkpoint | DiskFile::CheckpointStaging | DiskFile::Tier => {
                    vec!["object-unlink"]
                }
                DiskFile::Root => vec!["root-swap"],
                DiskFile::Meta => vec!["meta-swap"],
                // A staged file's sweep ahead of its next create.
                DiskFile::RootStaging | DiskFile::MetaStaging => Vec::new(),
            },
            DiskCall::Rename => renames_owed(call),
        }
    }

    /// The objects whose final name `barrier`, a directory's, covers: not one
    /// that took it while the barrier was at the device. One that failed is
    /// read as having been owed them all.
    fn names_covered<'a>(
        &'a self,
        disk: &'a SimDisk,
        barrier: &'a LoggedCall,
    ) -> impl Iterator<Item = &'a (PathBuf, ObjectKind, ObjectName)> {
        self.names_owed.iter().filter(move |(name, ..)| {
            name.parent() == Some(&*barrier.path)
                && (barrier.result != CallResult::Ok || disk.name_durable(name))
        })
    }

    /// After a power cut: an object's name the cut took is owed no barrier,
    /// what a file still holds is durable, and the tail is what still reads
    /// ([`Self::tail_kept`]). The next life writes at the offsets of the
    /// records taken.
    fn read_after_cut(&mut self, disk: &SimDisk, calls: &[LoggedCall]) {
        self.names_owed.retain(|owed| disk.contents(&owed.0).is_some());
        for file in self.tail.files.values_mut() {
            file.volatile.clear();
        }
        self.tail_kept(disk, calls);
    }

    /// What the tail's reader reads now in each file a call of this take
    /// wrote, past the frames placed. Read once for the calls of one take,
    /// since the disk stands past them all. A frame is in the file from the
    /// last call that wrote one of its bytes, and is read no earlier than
    /// every frame ahead of it.
    fn new_frames(&self, disk: &SimDisk, calls: &[LoggedCall]) -> BTreeMap<u32, TailNow> {
        let mut tails = BTreeMap::new();
        for call in calls {
            let DiskCall::Write { file: DiskFile::Segment, .. } = call.call else { continue };
            let Some(segment) = segment_of(&call.path).filter(|_| in_shard_0(&call.path)) else {
                continue;
            };
            if tails.contains_key(&segment) {
                continue;
            }
            let writes = tail_writes(calls, segment);
            let read_to = self.tail.files.get(&segment).map_or(0, |file| file.read_to);
            let first = writes.iter().map(|(_, span)| span.begin).min().unwrap_or(read_to);
            let Some(mut now) = read_segment(disk, &call.path, segment) else { continue };
            now.frames.retain(|frame| frame.span.end > read_to.min(first));
            let mut from = 0;
            for frame in &mut now.frames {
                let last = writes.iter().rfind(|(_, span)| span.meets(frame.span));
                from = last.map_or(from, |&(at, _)| from.max(at));
                frame.from = from;
            }
            tails.insert(segment, now);
        }
        tails
    }

    /// One logged call's lines: none, one, or two, a durable write's (the
    /// write and its barrier) or a recycle's (the unlink and the create).
    fn call_lines(
        &mut self,
        disk: &SimDisk,
        data_dir: &Path,
        (at, call): (usize, &LoggedCall),
        tails: &mut BTreeMap<u32, TailNow>,
    ) {
        let result = outcome(call.result);
        match call.call {
            DiskCall::Write { file, offset_bytes, end_bytes, durable, .. } => {
                let length = Some(end_bytes.saturating_sub(offset_bytes));
                let (offset, edits) = (Some(offset_bytes), Vec::new());
                match file {
                    DiskFile::Segment => {
                        let span = Span { begin: offset_bytes, end: end_bytes };
                        self.tail_write((at, call), span, durable, tails);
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
            DiskCall::Sync { file, left_bytes } => {
                self.sync_line(disk, call, result, (file, left_bytes));
            }
            DiskCall::SegmentCreate { .. } => {
                if let Some(id) = segment_of(&call.path) {
                    self.segment_made(id, result);
                }
            }
            DiskCall::DirectorySync => self.directory_lines(disk, call, result),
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

    /// A segment's name given to a file, made or renamed.
    fn segment_made(&mut self, id: u32, result: Outcome) {
        if result == Outcome::Ok {
            self.tail.renewed(id);
        }
        self.push(Observation::SegmentCreate { id, result });
    }

    /// A segment's name taken from a file, unlinked or renamed away.
    fn segment_unlinked(&mut self, id: u32, result: Outcome) {
        if result == Outcome::Ok {
            self.tail.retired(id);
        }
        self.push(Observation::SegmentUnlink { id, result });
    }

    /// A tail write's line, with the places it brought into the file. A
    /// write the disk logged durable is its own barrier, so that line
    /// follows. No line is written, and one is owed, for a write through an
    /// fd whose file has no name left, one over bytes an earlier write of
    /// this take wrote, one into a file that cannot be read, one whose bytes
    /// the tail's reader refuses, and one that brings a record no command
    /// sent.
    fn tail_write(
        &mut self,
        (at, call): (usize, &LoggedCall),
        span: Span,
        durable: bool,
        tails: &mut BTreeMap<u32, TailNow>,
    ) {
        let result = outcome(call.result);
        let Some(segment) = segment_of(&call.path) else { return };
        let mut places = Vec::new();
        if result == Outcome::Ok {
            if self.take_spans.iter().any(|&(other, with)| other == segment && with.meets(span)) {
                return;
            }
            self.take_spans.push((segment, span));
            let file = self.tail.files.entry(segment).or_default();
            file.path.clone_from(&call.path);
            file.wrote(span, durable);
            if span.begin < file.read_to {
                file.read_to = span.begin;
                self.tail.forget(segment, |_, placed| placed.frame.end > span.begin);
            }
            let Some(now) = tails.get_mut(&segment) else { return };
            if now.refused_at.is_some_and(|at| span.begin <= at && at < span.end) {
                return;
            }
            let Some(brought) = self.place_frames(segment, at, now) else { return };
            places = brought;
        }
        let end = places.last().copied().unwrap_or(self.tail.written_end());
        self.push(Observation::TailWrite { segment, end, result, places });
        if durable && result == Outcome::Ok {
            let end = self.tail.durable_end();
            self.push(Observation::TailSync { segment, end, result });
        }
    }

    /// A root write's line, with the edits of the frame it left at its
    /// offset, read back from the file. Its span is owed a `landed` line at
    /// the next barrier that holds. A write over bytes an earlier write of
    /// this take wrote cannot be read back, the file holding one of the two:
    /// its line is owed and not written.
    fn root_write(&mut self, disk: &SimDisk, call: &LoggedCall, result: Outcome, span: (u64, u64)) {
        let mut edits = Vec::new();
        if result == Outcome::Ok {
            let seen = self.roots.entry(call.path.clone()).or_default();
            seen.unsynced.push(span);
            seen.written.wrote(span.0);
            seen.synced.wrote(span.0);
            let over = |(path, from, to): &(PathBuf, u64, u64)| {
                *path == call.path && *from < span.1 && span.0 < *to
            };
            if self.take_root_spans.iter().any(over) {
                return;
            }
            self.take_root_spans.push((call.path.clone(), span.0, span.1));
            if self.reads_on() {
                let read = || disk.contents(&call.path).unwrap_or_default();
                let bytes = self.take_roots.entry(call.path.clone()).or_insert_with(read);
                let seen = self.roots.get_mut(&call.path);
                let frame = seen.and_then(|seen| seen.written.frame_at(bytes, span.0));
                edits = frame.map(|(_, edits)| edits).unwrap_or_default();
            }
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
        if !self.reads_on() {
            return;
        }
        let read = self.take_roots.remove(root);
        let bytes = read.unwrap_or_else(|| disk.contents(root).unwrap_or_default());
        for (from, to) in spans {
            let mut at = from;
            // Each turn passes one whole frame of the span, or ends.
            while at < to {
                let seen = self.roots.get_mut(root);
                let Some((frame, edits)) = seen.and_then(|seen| seen.synced.frame_at(&bytes, at))
                else {
                    self.counts.frames_unread += 1;
                    break;
                };
                at = frame.end_bytes();
                self.landed(root, &frame, LandedHow::Sync, edits);
            }
        }
        self.take_roots.insert(root.to_path_buf(), bytes);
    }

    /// The places of the frames in `segment`'s file from call `at` of the
    /// take on: the records this write brought. `None` where one of them is
    /// a record no command sent.
    fn place_frames(&mut self, segment: u32, at: usize, now: &mut TailNow) -> Option<Vec<u32>> {
        let (mut places, mut sent) = (Vec::new(), true);
        let here = now.frames.iter().take_while(|frame| frame.from <= at).count();
        for frame in now.frames.drain(..here) {
            if let Some(file) = self.tail.files.get_mut(&segment) {
                file.read_to = frame.span.end;
            }
            for (lsn, record) in frame.records {
                match self.place_record(record) {
                    Ok(None) => {}
                    Ok(Some(place)) => {
                        self.tail.placed.insert(lsn, Placed { place, frame: frame.span });
                        places.push(place);
                    }
                    Err(Unsent) => sent = false,
                }
            }
        }
        sent.then_some(places)
    }

    /// The place of one record read from the tail: the `set` its value
    /// names, or the first `del` sent to its section and key that no record
    /// was read for, else the last one read: a record written again has the
    /// place it had. `None` for a record that is no write of a program.
    fn place_record(&mut self, record: RecordRead) -> Result<Option<u32>, Unsent> {
        let found = match record {
            RecordRead::Other => {
                self.counts.records_other += 1;
                return Ok(None);
            }
            RecordRead::Set { ns, key, place } => self.set_sent(ns, key, place),
            RecordRead::Del { ns, key } => {
                let section = self.section_of(ns);
                let del = |sent: &Sent| {
                    sent.command == Command::Del && sent.section == section && sent.key == key
                };
                let first = self.sent.iter().position(|sent| del(sent) && !sent.read);
                first.or_else(|| self.sent.iter().rposition(del))
            }
        };
        let Some(sent) = found.and_then(|at| self.sent.get_mut(at)) else {
            self.counts.records_unplaced += 1;
            return Err(Unsent);
        };
        sent.read = true;
        Ok(sent.place)
    }

    /// The `set` sent to `key` of `ns`'s section with `place` as its value.
    fn set_sent(&self, ns: u32, key: Option<u32>, place: Option<u32>) -> Option<usize> {
        let section = self.section_of(ns)?;
        self.sent.iter().position(|sent| {
            let set = sent.command == Command::Set || sent.command == Command::SetEx;
            set && sent.place == place && sent.section == Some(section) && sent.key == key
        })
    }

    fn section_of(&self, ns: u32) -> Option<u32> {
        self.section_ns.iter().find(|&(_, &id)| id == ns).map(|(&section, _)| section)
    }

    fn sync_line(
        &mut self,
        disk: &SimDisk,
        call: &LoggedCall,
        result: Outcome,
        (file, left_bytes): (DiskFile, Option<(u64, u64)>),
    ) {
        match file {
            DiskFile::Segment => {
                let Some(segment) = segment_of(&call.path) else { return };
                let end = match result {
                    Outcome::Ok => {
                        if let Some(file) = self.tail.files.get_mut(&segment) {
                            file.synced(left_bytes.map(|(begin, end)| Span { begin, end }));
                        }
                        self.tail.durable_end()
                    }
                    Outcome::Failed(_) => self.tail.written_end(),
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
    /// bytes are whole. Its entries are read back from what the file holds
    /// durable, each the write a command sent to its key; its end is the last place the
    /// tail's reader read below the image's begin. An image its own reader
    /// refuses, or one with an entry no command sent, is owed its line and
    /// has none.
    fn image_close(&mut self, disk: &SimDisk, call: &LoggedCall, result: Outcome) {
        let Some(name) = image_of(&call.path) else { return };
        let (mut places, mut end) = (Vec::new(), 0);
        if result == Outcome::Ok {
            // The take reads after the step's later calls: an image renamed
            // since its barrier is read under its final name, the same bytes.
            let renamed = call.path.with_extension("");
            let path = if disk.contents(&call.path).is_some() { &call.path } else { &renamed };
            let read = disk.read_back(Layer::Durable, |disk| {
                read_ick(disk, path, IckReaderConfig::default(), |record| {
                    match RecordRead::of(&record) {
                        RecordRead::Set { ns, key, place } => {
                            self.set_sent(ns, key, place).ok_or(Unsent)?;
                            places.extend(place);
                        }
                        RecordRead::Del { .. } => return Err(Unsent),
                        RecordRead::Other => {}
                    }
                    Ok(())
                })
            });
            let Ok((info, _)) = read else { return };
            let below = self.tail.placed.range(..info.begin_lsn).next_back();
            end = below.map_or(self.tail.retired_to, |(_, placed)| placed.place);
        }
        let (object, section) = (ObjectKind::Image, None);
        self.push(Observation::ObjectClose { object, name, section, result, end, places });
    }

    /// A directory's barrier: an `object-name-sync` for each object whose
    /// final name it covers, else the directory's own line.
    fn directory_lines(&mut self, disk: &SimDisk, call: &LoggedCall, result: Outcome) {
        let owed: Vec<_> = self.names_covered(disk, call).cloned().collect();
        if result == Outcome::Ok {
            self.names_owed.retain(|name| !owed.contains(name));
        }
        for (_, object, name) in &owed {
            self.push(Observation::ObjectNameSync { object: *object, name: *name, result });
        }
        if !owed.is_empty() {
            return;
        }
        if let Some(directory) = directory_of(&call.path) {
            self.push(Observation::DirectorySync { directory, result });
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
            self.segment_unlinked(id, result);
        }
        match DiskFile::of(&call.path) {
            Some(DiskFile::Segment) => {
                if let Some(id) = segment_of(&call.path) {
                    self.segment_made(id, result);
                }
            }
            // A second swap that held in one take would read back the same
            // catalog: its line is owed and not written. One that failed
            // moved none and is read back by no one, so it is its own line
            // and hides no other.
            Some(DiskFile::Meta) if held && self.take_swaps.contains(&call.path) => {}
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
                if let (Outcome::Ok, Some(name)) = (result, image_of(&call.path)) {
                    self.names_owed.push((call.path.clone(), ObjectKind::Image, name));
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
    /// holds dropped, read back from what `META` holds durable: a swap of a
    /// file under no barrier names nothing. One that names a section or a
    /// dropped id the client's convention has no number for is owed its line
    /// and has none.
    fn meta_swap(&mut self, disk: &SimDisk, data_dir: &Path, result: Outcome) {
        let catalog = match result {
            Outcome::Ok => disk
                .read_back(Layer::Durable, |disk| load_catalog_from(disk, data_dir))
                .ok()
                .flatten(),
            Outcome::Failed(_) => None,
        };
        let Some(catalog) = catalog else {
            self.push(Observation::MetaSwap { result, names: None, tombstones: None });
            return;
        };
        let mut names = Vec::new();
        for spec in &catalog.entries {
            let Some(section) = section_of_name(&spec.name) else { return };
            // An id names one section: a swap a cut took gave it to another.
            self.section_ns.retain(|_, id| *id != spec.id.0);
            self.section_ns.insert(section, spec.id.0);
            self.ns_section.insert(spec.id.0, section);
            names.push(section);
        }
        names.sort_unstable();
        let dropped = catalog.dropped.iter().map(|id| self.ns_section.get(id).copied());
        let Some(mut tombstones) = dropped.collect::<Option<Vec<u32>>>() else { return };
        tombstones.sort_unstable();
        tombstones.dedup();
        let (names, tombstones) = (Some(names), Some(tombstones));
        self.push(Observation::MetaSwap { result, names, tombstones });
    }

    fn remove_line(&mut self, call: &LoggedCall, result: Outcome, file: DiskFile) {
        match file {
            DiskFile::Segment => {
                if let Some(id) = segment_of(&call.path) {
                    self.segment_unlinked(id, result);
                }
            }
            DiskFile::Checkpoint | DiskFile::CheckpointStaging => {
                if let Some(name) = image_of(&call.path) {
                    let object = ObjectKind::Image;
                    if result == Outcome::Ok {
                        self.names_owed.retain(|owed| owed.0 != call.path);
                    }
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

/// One frame read from a tail file: its bytes, its records, and the call
/// of the take from which it can be read.
#[derive(Debug)]
struct Frame {
    span: Span,
    records: Vec<(Lsn, RecordRead)>,
    from: usize,
}

/// A tail file as its reader reads it now: its frames, and where the reader
/// refused what follows them; `None` where the written part ended.
#[derive(Debug)]
struct TailNow {
    frames: Vec<Frame>,
    refused_at: Option<u64>,
}

/// A record or an entry that is no write a command sent.
#[derive(Clone, Copy, Debug)]
struct Unsent;

/// Reads `segment`'s file whole, in file order; `None` where it cannot be
/// opened or read. The loop ends with the file's written part.
fn read_segment(disk: &SimDisk, path: &Path, segment: u32) -> Option<TailNow> {
    let (log_dir, config) = (path.parent()?, ReaderConfig::default());
    disk.read_back(Layer::Written, |disk| {
        let mut reader = SegmentReader::open(disk, log_dir, SegmentId(segment), config).ok()?;
        let mut frames = Vec::new();
        loop {
            let begin = u64::from(reader.offset());
            let frame = match reader.next_frame() {
                Ok(Some(frame)) => frame,
                Ok(None) => return Some(TailNow { frames, refused_at: None }),
                Err(ReadError::Io { .. }) => return None,
                Err(_) => return Some(TailNow { frames, refused_at: Some(begin) }),
            };
            let span = Span { begin, end: begin + u64::from(frame.frame_len()) };
            let mut records = Vec::new();
            for record in frame.records() {
                let Ok((lsn, record)) = record else {
                    return Some(TailNow { frames, refused_at: Some(begin) });
                };
                records.push((lsn, RecordRead::of(&record)));
            }
            frames.push(Frame { span, records, from: 0 });
        }
    })
}

/// Whether a frame decodes at `begin` of a tail file's bytes and holds a
/// record at `lsn`.
fn holds_record(bytes: &[u8], begin: u64, lsn: Lsn) -> bool {
    let rest = usize::try_from(begin).ok().and_then(|begin| bytes.get(begin..));
    let frame = rest.and_then(|rest| decode_frame(rest, DEFAULT_MAX_FRAME_LEN).ok());
    frame.is_some_and(|(frame, _)| frame.records().any(|record| record.is_ok_and(|r| r.0 == lsn)))
}

/// `segment`'s writes among `calls` that landed: each one's index and span.
fn tail_writes(calls: &[LoggedCall], segment: u32) -> Vec<(usize, Span)> {
    let mut writes = Vec::new();
    for (at, call) in calls.iter().enumerate() {
        let DiskCall::Write { file: DiskFile::Segment, offset_bytes, end_bytes, .. } = call.call
        else {
            continue;
        };
        if call.result == CallResult::Ok && segment_of(&call.path) == Some(segment) {
            writes.push((at, Span { begin: offset_bytes, end: end_bytes }));
        }
    }
    writes
}

/// The lines a rename is owed, by the names it moves between: a recycled
/// segment's two, a swap's one, and one for a committed name moved away.
fn renames_owed(call: &LoggedCall) -> Vec<&'static str> {
    let from = match call.source.as_deref().and_then(DiskFile::of) {
        Some(DiskFile::Segment) => Some("segment-unlink"),
        Some(DiskFile::Root) => Some("root-swap"),
        Some(DiskFile::Meta) => Some("meta-swap"),
        Some(DiskFile::Checkpoint | DiskFile::Tier) => Some("object-unlink"),
        Some(DiskFile::RootStaging | DiskFile::MetaStaging | DiskFile::CheckpointStaging)
        | None => None,
    };
    let to = match DiskFile::of(&call.path) {
        Some(DiskFile::Segment) => Some("segment-create"),
        Some(DiskFile::Meta) => Some("meta-swap"),
        Some(DiskFile::Root) => Some("root-swap"),
        // An image's final name is a line at its directory's barrier.
        Some(
            DiskFile::RootStaging
            | DiskFile::MetaStaging
            | DiskFile::Checkpoint
            | DiskFile::CheckpointStaging
            | DiskFile::Tier,
        )
        | None => None,
    };
    from.into_iter().chain(to).collect()
}

/// A shard's directory or its tail's; `None` for every other.
fn directory_of(path: &Path) -> Option<Directory> {
    match path.file_name()?.to_str()? {
        "log" => Some(Directory::Tail),
        name if name.starts_with("shard-") => Some(Directory::Shard),
        _ => None,
    }
}

/// The shard `path` lies in; `None` for the data directory's own files.
fn shard_of(path: &Path) -> Option<u16> {
    let mut parts = path.iter().filter_map(|part| part.to_str()?.strip_prefix("shard-"));
    parts.next()?.parse().ok()
}

/// Whether `path` is in no shard but the first: a line names no shard, so a
/// call in another is owed its line and has none.
fn in_shard_0(path: &Path) -> bool {
    path.iter()
        .filter_map(|part| part.to_str())
        .all(|part| part.strip_prefix("shard-").is_none_or(|shard| shard == "0"))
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
mod planted;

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

    /// A frame a boot printed and a cut then took is printed again when its
    /// bytes return to its offset: the file did not hold it in between.
    #[test]
    fn a_frame_a_cut_took_is_printed_again_when_it_returns() {
        let (dir, shard) = (Path::new("node"), Path::new("node/shard-0"));
        let batch = [Edit::Counted { epoch: 0, end: 0 }];
        let mut taken = 0;
        for seed in 0..64 {
            let (disk, mut writer, mut root) = rooted();
            let birth = send(&mut root, 0, 1, &[own(1)]);
            root.sync_data().expect("the birth's barrier");
            disk.sync_dir(shard).expect("the root's name");
            send(&mut root, birth, 1, &batch);
            writer.node_gone();
            writer.boot(&disk, dir, 1);
            writer.node_gone();
            writer.power(Some(seed));
            disk.power_cut(seed);
            if disk.contents(&shard.join("ROOT")).map(|bytes| bytes.len() as u64) != Some(birth) {
                continue;
            }
            taken += 1;
            writer.boot(&disk, dir, 1);
            let mut root = disk.open_write(&shard.join("ROOT")).expect("the root reopened");
            send(&mut root, birth, 1, &batch);
            root.sync_data().expect("the batch's barrier");
            let from = writer.lines().len();
            writer.tick(0);
            let lines: Vec<_> = writer.lines()[from..].iter().map(text).collect();
            let wanted = [
                format!("root-write {birth} 45 ok counted:e=0:end=0"),
                "root-sync ok".to_owned(),
                format!("landed {birth} sync counted:e=0:end=0"),
                "tick 0".to_owned(),
            ];
            assert_eq!(lines, wanted, "seed {seed}");
        }
        assert!(taken > 0, "no seed's cut took the frame");
    }

    /// A `kept` and a `landed` name no shard: a boot reads the first's
    /// files alone, whatever a second shard holds.
    #[test]
    fn a_boot_reads_the_first_shard_alone() {
        let (disk, dir) = (SimDisk::new(), Path::new("node"));
        for shard in ["shard-0", "shard-1"] {
            disk.create_dir_all(&dir.join(shard).join("log")).expect("a shard");
            let mut root = disk.create_meta(&dir.join(shard).join("ROOT")).expect("its root");
            send(&mut root, 0, 1, &[own(1)]);
        }
        disk.release_calls();
        let mut writer = TraceWriter::new("node", 7);
        writer.boot(&disk, dir, 2);
        let wanted = "1 boot 0; 2 boot 1; 3 landed 0 boot own:e=1; 4 kept 65 0 -; end 4 unlogged=0";
        assert_eq!(body(&mut writer), wanted);
    }

    /// A call's lines are the disk's: the `landed` a barrier's reader
    /// prints beside it is not one, so a barrier with no line of its own
    /// stays owed it.
    #[test]
    fn a_readers_line_is_no_line_of_its_call() {
        let (_disk, mut writer, mut root) = rooted();
        send(&mut root, 0, 1, &[own(1)]);
        root.sync_data().expect("the barrier");
        writer.tick(0);
        let names: Vec<_> = writer.lines().iter().map(Observation::name).collect();
        assert_eq!(names, ["boot", "root-write", "root-sync", "landed", "tick"]);
        assert_eq!((writer.disk_lines, writer.counts().calls_unreadable), (2, 0));
    }

    /// An armed judge is given every line once, each with its shard, past
    /// the text's cap; the text keeps its cap, and an unarmed writer holds
    /// none.
    #[test]
    fn an_armed_judge_is_given_every_line_with_its_shard_past_the_texts_cap() {
        use inf_log::fs::SegmentFs;
        let (disk, dir) = (SimDisk::new(), Path::new("node"));
        disk.create_dir_all(&dir.join("shard-0/log")).expect("the shard");
        let mut writer = TraceWriter::new("node", 7);
        writer.arm_judge();
        writer.boot(&disk, dir, 2);
        let segment = dir.join("shard-0/log").join(inf_log::segment_file_name(SegmentId(0)));
        drop(disk.create_segment(&segment, 0).expect("a tail file"));
        writer.cmd(Command::Set, Some(0), Some(0));
        let head = writer.drain_judged();
        let shards: Vec<_> = head.iter().map(|judged| (judged.line.name(), judged.shard)).collect();
        let wanted =
            [("boot", Some(0)), ("boot", Some(1)), ("segment-create", Some(0)), ("cmd", None)];
        assert_eq!(shards, wanted);
        for _ in 0..ROOT_TRACE_STEPS_MAX + 2 {
            writer.tick(1);
        }
        let past = writer.drain_judged();
        assert_eq!(past.len(), ROOT_TRACE_STEPS_MAX + 2, "the cap is the text's alone");
        assert!(past.iter().all(|judged| judged.shard == Some(1)));
        assert_eq!(writer.lines().len(), ROOT_TRACE_STEPS_MAX + 1);
        assert_eq!(writer.drain_judged(), [], "a line is given once");
        let mut unarmed = TraceWriter::new("node", 7);
        unarmed.tick(0);
        assert_eq!(unarmed.drain_judged(), []);
    }

    /// A judge that does not drain ends the run: no line is dropped for it.
    #[test]
    #[should_panic(expected = "the judge did not drain its lines")]
    fn an_armed_judge_that_does_not_drain_ends_the_run() {
        let mut writer = TraceWriter::new("node", 7);
        writer.arm_judge();
        for _ in 0..=ROOT_JUDGE_LINES_HELD_MAX {
            writer.tick(0);
        }
    }

    /// A kept fold reads each frame as a fold from the file's first byte
    /// does: in rising order, the same place again, a place below it, past
    /// a frame the fold refuses, where it stops, and past a write under it,
    /// where a second `create` becomes the first.
    #[test]
    fn a_kept_fold_reads_a_frame_as_a_fold_from_the_first_byte_does() {
        use super::super::fold::frame_at;
        let create = |section| Edit::Create { section, start: 1, namespace: 16, partition: 0 };
        let counted = Edit::Counted { epoch: 0, end: 0 };
        // The fourth frame owns at an epoch that is not the next: refused.
        let frames = [
            (1, vec![own(1)]),
            (1, vec![counted.clone(), create(0)]),
            (1, vec![create(0)]),
            (5, vec![own(5)]),
            (1, vec![create(1)]),
            (1, vec![create(1)]),
        ];
        let (mut bytes, mut offsets) = (Vec::new(), Vec::new());
        for (epoch, edits) in &frames {
            offsets.push(bytes.len() as u64);
            bytes.extend(encode_frame(bytes.len() as u64, *epoch, edits).expect("a frame"));
        }
        let mut cursor = RootCursor::default();
        for at in [0, 1, 2, 2, 1, 2, 5, 4, 5].map(|frame: usize| offsets[frame]) {
            assert_eq!(cursor.frame_at(&bytes, at), frame_at(&bytes, at), "at {at}");
        }
        let words =
            |lines: &FrameLines| lines.1.iter().map(ToString::to_string).collect::<Vec<_>>();
        let last = cursor.frame_at(&bytes, offsets[5]).expect("the last frame");
        assert_eq!(words(&last), ["create:s=1:start=1"], "the create ahead of it never landed");
        let other = [counted, create(2)];
        let other = encode_frame(offsets[1], 1, &other).expect("a frame of the same length");
        bytes[offsets[1] as usize..offsets[2] as usize].copy_from_slice(&other);
        cursor.wrote(offsets[1]);
        let fresh = frame_at(&bytes, offsets[2]).expect("the third frame");
        assert_eq!(cursor.frame_at(&bytes, offsets[2]), Some(fresh.clone()));
        assert_eq!(words(&fresh), ["create:s=0:start=1"]);
    }

    /// A write under what a barrier landed changes the fold ahead of a
    /// frame written past it: its words are the file's, not the old fold's.
    #[test]
    fn a_frame_lands_with_the_fold_of_the_bytes_now_ahead_of_it() {
        let create = |section| Edit::Create { section, start: 1, namespace: 16, partition: 0 };
        let (_disk, mut writer, mut root) = rooted();
        let mut ends = vec![0];
        for edit in [own(1), create(0), create(5)] {
            let at = ends[ends.len() - 1];
            ends.push(at + send(&mut root, at, 1, &[edit]));
        }
        root.sync_data().expect("the barrier");
        writer.tick(0);
        send(&mut root, ends[3], 1, &[create(1)]);
        send(&mut root, ends[1], 1, &[create(1)]);
        root.sync_data().expect("the barrier");
        writer.tick(0);
        let landed = writer.lines().iter().filter(|line| line.name() == "landed");
        let last: Vec<_> = landed.map(Observation::fields).skip(3).collect();
        let (past, under) = (ends[3], ends[1]);
        let wanted = [format!("{past} sync create"), format!("{under} sync create:s=1:start=1")];
        assert_eq!(last, wanted);
    }

    /// Past the text's cap a root's lines are counted and read back from no
    /// file, so no `landed` follows a barrier; an armed judge is still given
    /// each, read back.
    #[test]
    fn a_roots_line_past_the_cap_is_read_back_for_a_judge_alone() {
        for armed in [false, true] {
            let (_disk, mut writer, mut root) = rooted();
            if armed {
                writer.arm_judge();
            }
            for _ in 0..ROOT_TRACE_STEPS_MAX {
                writer.tick(0);
            }
            assert_eq!(writer.counts().lines_past, 0, "the text is at its cap");
            writer.drain_judged();
            send(&mut root, 0, 1, &[own(1)]);
            root.sync_data().expect("the barrier");
            writer.tick(0);
            let judged: Vec<_> = writer.drain_judged().iter().map(|j| text(&j.line)).collect();
            if armed {
                let wanted = [
                    "root-write 0 65 ok own:e=1",
                    "root-sync ok",
                    "landed 0 sync own:e=1",
                    "tick 0",
                ];
                assert_eq!(judged, wanted);
            } else {
                assert_eq!(writer.counts().lines_past, 3, "a write, a barrier and a tick");
            }
        }
    }
}
