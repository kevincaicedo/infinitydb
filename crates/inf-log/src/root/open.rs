//! The open's read of a root file (ADR-0225 D4): every whole frame folded
//! in order, and the first failed frame judged by what the file states
//! above it. The read opens no file. It asks its caller for a window of the
//! file, takes it in a step of bounded work and asks again, so a root is
//! never held in memory whole.
//!
//! | The file | The read's answer |
//! |---|---|
//! | every frame whole and taken by the fold | [`RootFileRead`], its end the file's length |
//! | a frame whose checksum holds, refused by its bytes or the fold | `RootFrame`: nothing cut |
//! | a failed frame at `e`, and above it a place that states `e` durable | `RootLostBlock`: rot |
//! | a failed frame at `e` that no place above it states durable | [`RootFileRead`], torn at `e` |
//! | the same at offset 0 of a file longer than a birth's one frame | `RootHeadLost` |
//!
//! A place `p` above `e` states `e` durable in one of two ways. A frame's
//! magic stands at `p` and the `durable` of its header is `p` itself,
//! whatever follows those 24 bytes: a begun head, whose sender held every
//! byte below it durable. Or a frame whose checksum holds stands at `p`,
//! decoding or not, and its `durable` is past `e`. Every byte above `e` is
//! a place: a failed frame's `len` is not trusted, and a frame found there
//! hides no byte behind it.
//!
//! A step's work is bounded. Over whole frames it is one window's bytes,
//! at most [`ROOT_FRAME_BYTES_MAX`]. Above a failed frame it is
//! [`ROOT_OPEN_SCAN_BYTES_SLICE`] places or one checksum, whichever ends
//! first, and the checksums of a whole read are at most
//! [`ROOT_BEHIND_READS_MAX`].
// ADR-0144 D2/D3: a decoder scope; docs/lint-scopes.tsv names its tier per lint family.
#![cfg_attr(
    not(test),
    deny(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_possible_wrap,
        clippy::arithmetic_side_effects
    )
)]

use super::read::{FailedFrame, FrameRead, RootDecodeError, read_frame, spanned, u64_at};
use super::{ROOT_FRAME_MAGIC, RootFold};
use crate::limits::{
    ROOT_BEHIND_READS_MAX, ROOT_FRAME_BYTES_MAX, ROOT_OPEN_SCAN_BYTES_SLICE, ROOT_OWN_FRAME_BYTES,
};

/// A begun head: a frame's magic and its header through `durable`.
const BEGUN_HEAD_BYTES: usize = 24;

/// Where a header's `durable` begins.
const DURABLE_AT: usize = 16;

/// The bytes of a magic behind its first: a read's last three may begin one.
const MAGIC_TAIL: usize = ROOT_FRAME_MAGIC.len() - 1;

/// A window of the file: `bytes` from `at`, which is
/// [`ROOT_FRAME_BYTES_MAX`] or all that remain, whichever is fewer.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct RootWindow {
    pub at: u64,
    pub bytes: u32,
}

/// What the read's next step takes.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum RootWants {
    /// This window, read from the file.
    Read(RootWindow),
    /// The window the last step took: nothing is read again.
    Held(RootWindow),
}

/// What states a failed frame durable.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum Stated {
    /// A begun head at `at`: its `durable` is its own place.
    Begun { at: u64 },
    /// A frame at `at` whose checksum holds and whose `durable` is past the
    /// failed frame's offset.
    Whole { at: u64 },
    /// Nothing read: the place at `at` would be one checksum more than
    /// [`ROOT_BEHIND_READS_MAX`], and a read that stops there holds no
    /// proof of a tear.
    PastBound { at: u64 },
}

/// Why an open is refused by its root's bytes. Nothing is cut, and nothing
/// is written.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum OpenRefused {
    /// The frame at `at`, whose checksum holds, is refused by its bytes or
    /// by the fold.
    RootFrame { at: u64, error: RootDecodeError },
    /// The failed frame at `at` is rot and no tear: the file states its
    /// bytes durable from a higher offset.
    RootLostBlock { at: u64, failed: FailedFrame, stated: Stated },
    /// The file's first frame failed, nothing above states it durable and
    /// the file is longer than a birth's one frame. No crash leaves that
    /// file: its head is lost.
    RootHeadLost { failed: FailedFrame, length_bytes: u64 },
    /// A step was handed another window than the one asked.
    RootWindow { asked: RootWindow, handed_bytes: usize },
}

/// A whole frame's place in the file.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct RootKeptFrame {
    pub at: u64,
    pub length_bytes: u32,
}

/// A root file read to its kept end. Its one constructor is the read's
/// last step, so every frame below the end is whole and folded, and no
/// place above a torn frame states it durable.
#[derive(PartialEq, Eq, Debug)]
pub struct RootFileRead {
    fold: RootFold,
    end_bytes: u64,
    last: Option<RootKeptFrame>,
    torn: Option<FailedFrame>,
}

impl RootFileRead {
    /// The fold of every frame below the kept end.
    #[must_use]
    pub fn fold(&self) -> &RootFold {
        &self.fold
    }

    /// The fold, for the life that owns next.
    #[must_use]
    pub fn into_fold(self) -> RootFold {
        self.fold
    }

    /// The kept end: the file's length, or the torn frame's offset.
    #[must_use]
    pub fn end_bytes(&self) -> u64 {
        self.end_bytes
    }

    /// The last whole frame below the kept end; none in a root with no
    /// whole frame.
    #[must_use]
    pub fn last(&self) -> Option<RootKeptFrame> {
        self.last
    }

    /// The failed frame the file is cut at; none where every frame is
    /// whole. At a kept end of 0 it is a torn birth.
    #[must_use]
    pub fn torn(&self) -> Option<FailedFrame> {
        self.torn
    }
}

/// Where a read stands after a step.
#[derive(Debug)]
pub enum RootReadStep {
    /// It goes on: [`RootOpenRead::wants`] names the next step's window.
    More(RootOpenRead),
    /// It ended, and holds no window.
    Ended(Result<RootFileRead, OpenRefused>),
}

/// The places above a failed frame, read from `place` on.
#[derive(Copy, Clone, Debug)]
struct Behind {
    failed_at: u64,
    failed: FailedFrame,
    place: u64,
    crc_reads: u32,
}

#[derive(Copy, Clone, Debug)]
enum Phase {
    /// Whole frames are folded; the next stands at `at`.
    Frames {
        at: u64,
    },
    Behind(Behind),
}

/// What a place above a failed frame says of it.
enum Place {
    States(Stated),
    /// Nothing: the next place is one byte on.
    Silent,
    /// Its frame runs past the window: the window is asked from the place.
    PastWindow,
    /// Nothing, at the price of a checksum, which ends the step.
    Summed,
}

/// The open's read of one root file.
#[derive(Debug)]
pub struct RootOpenRead {
    fold: RootFold,
    length_bytes: u64,
    window: RootWindow,
    /// The caller holds `window` from the last step.
    held: bool,
    last: Option<RootKeptFrame>,
    phase: Phase,
}

impl RootOpenRead {
    /// Begins the read of a root file of `length_bytes`, from its first
    /// byte and an empty fold. A file of no byte ends here, whole.
    #[must_use]
    pub fn begin(length_bytes: u64) -> RootReadStep {
        let read = RootOpenRead {
            fold: RootFold::new(),
            length_bytes,
            window: RootWindow { at: 0, bytes: 0 },
            held: true,
            last: None,
            phase: Phase::Frames { at: 0 },
        };
        if length_bytes == 0 { read.ended(None, 0) } else { read.asks(0) }
    }

    /// The window the next step takes.
    #[must_use]
    pub fn wants(&self) -> RootWants {
        if self.held { RootWants::Held(self.window) } else { RootWants::Read(self.window) }
    }

    /// One step over the window [`wants`](Self::wants) named.
    #[must_use]
    pub fn step(mut self, window: &[u8]) -> RootReadStep {
        if u32::try_from(window.len()) != Ok(self.window.bytes) {
            let refused =
                OpenRefused::RootWindow { asked: self.window, handed_bytes: window.len() };
            return RootReadStep::Ended(Err(refused));
        }
        self.held = true;
        match self.phase {
            Phase::Frames { at } => self.frames(window, at),
            Phase::Behind(behind) => self.behind(window, behind),
        }
    }

    /// Folds the whole frames `window` holds from `at` on.
    fn frames(mut self, window: &[u8], mut at: u64) -> RootReadStep {
        loop {
            if at >= self.length_bytes {
                return self.ended(None, at);
            }
            let rest = self.rest(window, at);
            match read_frame(rest, at) {
                FrameRead::Whole(frame) => {
                    if let Err(error) = self.fold.apply(&frame) {
                        return RootReadStep::Ended(Err(OpenRefused::RootFrame { at, error }));
                    }
                    let length_bytes = frame.length_bytes();
                    self.last = Some(RootKeptFrame { at, length_bytes });
                    at = self.on(at, length_bytes as usize);
                }
                FrameRead::Err(error) => {
                    return RootReadStep::Ended(Err(OpenRefused::RootFrame { at, error }));
                }
                FrameRead::Failed(failed) if self.past_window(failed, rest, at) => {
                    self.phase = Phase::Frames { at };
                    return self.asks(at);
                }
                FrameRead::Failed(failed) => {
                    let behind =
                        Behind { failed_at: at, failed, place: self.on(at, 1), crc_reads: 0 };
                    self.phase = Phase::Behind(behind);
                    return RootReadStep::More(self);
                }
            }
        }
    }

    /// Reads the places above a failed frame, a slice of them.
    fn behind(mut self, window: &[u8], mut behind: Behind) -> RootReadStep {
        let mut places = ROOT_OPEN_SCAN_BYTES_SLICE as usize;
        loop {
            // A place states nothing with fewer bytes than a begun head.
            let left = self.length_bytes.checked_sub(behind.place).map(usize::try_from);
            if !matches!(left, Some(Ok(BEGUN_HEAD_BYTES..) | Err(_))) {
                return self.ended(Some(behind.failed), behind.failed_at);
            }
            let rest = self.rest(window, behind.place);
            if rest.len() < BEGUN_HEAD_BYTES {
                self.phase = Phase::Behind(behind);
                return self.asks(behind.place);
            }
            let reach = rest.len().min(places.checked_add(MAGIC_TAIL).unwrap_or(places));
            let hit = rest.get(..reach).and_then(|read| {
                read.windows(ROOT_FRAME_MAGIC.len()).position(|bytes| bytes == ROOT_FRAME_MAGIC)
            });
            let Some(hit) = hit else {
                // No magic begins in what was read, a begun head's bytes at
                // least: its last three may begin one, and are places still.
                let passed = reach.checked_sub(MAGIC_TAIL).unwrap_or(reach);
                behind.place = self.on(behind.place, passed);
                match places.checked_sub(passed) {
                    Some(left @ 1..) => places = left,
                    Some(0) | None => return self.slice_ended(behind),
                }
                continue;
            };
            behind.place = self.on(behind.place, hit);
            let head = rest.get(hit..).unwrap_or(&[]);
            match self.place(head, &mut behind) {
                Place::States(stated) => {
                    let (at, failed) = (behind.failed_at, behind.failed);
                    let refused = OpenRefused::RootLostBlock { at, failed, stated };
                    return RootReadStep::Ended(Err(refused));
                }
                Place::PastWindow => {
                    self.phase = Phase::Behind(behind);
                    return self.asks(behind.place);
                }
                Place::Summed => {
                    behind.place = self.on(behind.place, 1);
                    return self.slice_ended(behind);
                }
                Place::Silent => {
                    behind.place = self.on(behind.place, 1);
                    match places.checked_sub(hit).and_then(|left| left.checked_sub(1)) {
                        Some(left @ 1..) => places = left,
                        Some(0) | None => return self.slice_ended(behind),
                    }
                }
            }
        }
    }

    /// Judges the place at `behind.place`, where `head` begins with a
    /// frame's magic and runs to the window's end.
    fn place(&self, head: &[u8], behind: &mut Behind) -> Place {
        let at = behind.place;
        let Some(durable) = u64_at(head, DURABLE_AT) else {
            // The window ends inside the head; the file does not, or the
            // caller had ended the read.
            return Place::PastWindow;
        };
        if durable == at {
            return Place::States(Stated::Begun { at });
        }
        // The plant reads a begun head alone: a whole frame that states
        // the failed one durable is passed, and the file is cut.
        if durable <= behind.failed_at || cfg!(inf_canary_open_scan_begun_only) {
            return Place::Silent;
        }
        match spanned(head) {
            Err(failed) if self.past_window(failed, head, at) => Place::PastWindow,
            Err(
                FailedFrame::ShortHeader { .. }
                | FailedFrame::NoMagic { .. }
                | FailedFrame::Len { .. }
                | FailedFrame::LenPastEnd { .. }
                | FailedFrame::Crc { .. },
            ) => Place::Silent,
            Ok(_) => {
                let reads = behind.crc_reads.checked_add(1);
                let reads = reads.filter(|reads| *reads <= ROOT_BEHIND_READS_MAX);
                let Some(reads) = reads else {
                    return Place::States(Stated::PastBound { at });
                };
                behind.crc_reads = reads;
                match read_frame(head, at) {
                    FrameRead::Whole(_) | FrameRead::Err(_) => Place::States(Stated::Whole { at }),
                    FrameRead::Failed(_) => Place::Summed,
                }
            }
        }
    }

    /// Whether `failed` is the window's end and not the file's: `rest`,
    /// the window from `at`, is shorter than the bytes a reader hands a
    /// frame's place, and the frame runs past it.
    fn past_window(&self, failed: FailedFrame, rest: &[u8], at: u64) -> bool {
        let handed = self.handed(at) as usize;
        match failed {
            FailedFrame::ShortHeader { .. } | FailedFrame::LenPastEnd { .. } => rest.len() < handed,
            FailedFrame::NoMagic { .. } | FailedFrame::Len { .. } | FailedFrame::Crc { .. } => {
                false
            }
        }
    }

    /// The bytes a reader hands the place at `at`: the frame row, or all
    /// that remain.
    fn handed(&self, at: u64) -> u32 {
        let left = self.length_bytes.checked_sub(at).map(u32::try_from);
        match left {
            Some(Ok(left)) => left.min(ROOT_FRAME_BYTES_MAX),
            // More than a `u32` holds remain.
            Some(Err(_)) => ROOT_FRAME_BYTES_MAX,
            None => 0,
        }
    }

    /// `window` from the place at `at` on; empty where it does not hold
    /// that place.
    fn rest<'w>(&self, window: &'w [u8], at: u64) -> &'w [u8] {
        at.checked_sub(self.window.at)
            .and_then(|skip| usize::try_from(skip).ok())
            .and_then(|skip| window.get(skip..))
            .unwrap_or(&[])
    }

    /// `at` moved `bytes` on. A place lies at or below the file's end.
    fn on(&self, at: u64, bytes: usize) -> u64 {
        match u64::try_from(bytes).ok().and_then(|bytes| at.checked_add(bytes)) {
            Some(next) if next < self.length_bytes => next,
            Some(_) | None => self.length_bytes,
        }
    }

    /// The next step takes the window at `at`, read from the file.
    fn asks(mut self, at: u64) -> RootReadStep {
        self.window = RootWindow { at, bytes: self.handed(at) };
        self.held = false;
        RootReadStep::More(self)
    }

    /// A slice of places is read: the next step goes on in this window.
    fn slice_ended(mut self, behind: Behind) -> RootReadStep {
        self.phase = Phase::Behind(behind);
        RootReadStep::More(self)
    }

    /// The read's end: every frame whole, or the file torn at `end_bytes`
    /// with nothing above it that states the failed frame durable.
    fn ended(self, torn: Option<FailedFrame>, end_bytes: u64) -> RootReadStep {
        let RootOpenRead { fold, last, length_bytes, .. } = self;
        let end = match torn {
            Some(failed) if end_bytes == 0 && length_bytes > u64::from(ROOT_OWN_FRAME_BYTES) => {
                Err(OpenRefused::RootHeadLost { failed, length_bytes })
            }
            Some(_) | None => Ok(RootFileRead { fold, end_bytes, last, torn }),
        };
        RootReadStep::Ended(end)
    }
}
