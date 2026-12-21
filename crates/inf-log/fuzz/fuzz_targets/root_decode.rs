//! Root frame fuzz target (ADR-0225 D2): the root is boot-path input, so
//! the one reader of its frames and the fold behind it take arbitrary bytes
//! without panic. The input is a file's bytes from a frame's place on; each
//! whole frame's place is followed by the next. Each input is read twice, as
//! it is and with every frame's checksum set true: a mutation keeps no
//! checksum, so without the second read no edit lands behind an `own`.
//! Oracles:
//!
//! 1. Every place answers a frame, a failed frame or a named error.
//! 2. Canonicality: a frame that reads whole re-encodes to its own bytes,
//!    and the batch it holds is one the encoder's constructor takes.
//! 3. An encoded batch decodes to itself.
//! 4. `durable` is at most the frame's own offset: one byte earlier the same
//!    bytes are refused, `DurableAhead`.
//! 5. The fold takes each whole frame or refuses it with nothing changed,
//!    and what it derives agrees with what it holds: the lowest live start,
//!    each named object, one `counted` row an end, and no image, delta or
//!    tier file both named and dropped; and the one image an open restores
//!    is the one name its sections' images hold, or a refusal of two.
//! 6. The open's read of the input as a file, each window as it asks it,
//!    answers what one read of the same bytes answers: the same fold, kept
//!    end, last frame and torn frame, or the same refusal. The one read is
//!    this target's own, a pass over the whole file with no window, no slice
//!    and no state. An input is shorter than a window, so one in 4,096 is
//!    read again behind a gap that ends short of the first window's end:
//!    its places then stand across that edge.
//!
//! It shares the codec, so it is the codec's consistency; the evidence of
//! the bytes is the known answers of `tests/root_vectors.rs`, which are this
//! target's seeds.
#![no_main]

use std::cell::Cell;
use std::sync::atomic::{AtomicU32, Ordering};

use inf_log::limits::{
    ROOT_BEHIND_READS_MAX, ROOT_BUILD_UNIT_BYTES_MAX, ROOT_FRAME_BYTES_MAX, ROOT_OWN_FRAME_BYTES,
};
use inf_log::root::{
    CellImage, FailedFrame, FrameRead, ListRefused, ObjectKind, ObjectList, ObjectName, ObjectRef,
    OpenRefused, ROOT_FRAME_MAGIC, RootBatch, RootBuild, RootContent, RootDecodeError, RootEdit,
    RootFold, RootFrame, RootFrameBuffer, RootKeptFrame, RootOpenRead, RootReadStep, RootWants,
    SectionId, SectionList, Stated, TwoImages, read_frame,
};
use inf_simd::crc32c;
use libfuzzer_sys::fuzz_target;

/// Frames one input is walked through: a bound on the work an input buys.
const FRAMES_MAX: usize = 16;

thread_local! {
    /// One buffer a fuzzing thread, as a cell has one.
    static BUFFER: Cell<Option<RootFrameBuffer>> = const { Cell::new(None) };
}

/// An edit's lists as a sender holds them: items, not a frame's bytes.
type Items = (Vec<ObjectRef>, Vec<ObjectRef>, Vec<SectionId>);

fn items(edit: &RootEdit<'_>) -> Items {
    match edit {
        RootEdit::Ckpt { adds, drops, .. } => {
            (adds.iter().collect(), drops.iter().collect(), vec![])
        }
        RootEdit::Drop { drops, .. } => (vec![], drops.iter().collect(), vec![]),
        RootEdit::Lease { sections, .. } => (vec![], vec![], sections.iter().collect()),
        _ => (vec![], vec![], vec![]),
    }
}

/// The edit a sender states from those items: each list through its
/// constructor, so an order the reader let through is refused here.
fn restated<'a>(edit: RootEdit<'a>, items: &'a Items) -> Result<RootEdit<'a>, ListRefused> {
    Ok(match edit {
        RootEdit::Ckpt { section, start, floor_unix_ms, .. } => RootEdit::Ckpt {
            section,
            start,
            floor_unix_ms,
            adds: ObjectList::new(&items.0)?,
            drops: ObjectList::new(&items.1)?,
        },
        RootEdit::Drop { section, end, .. } => {
            RootEdit::Drop { section, end, drops: ObjectList::new(&items.1)? }
        }
        RootEdit::Lease { id, class, cut, .. } => {
            RootEdit::Lease { id, class, cut, sections: SectionList::new(&items.2)? }
        }
        listless => listless,
    })
}

fn round_trip(frame: &RootFrame<'_>, bytes: &[u8]) {
    assert_eq!(frame.edits().count(), frame.count() as usize, "a whole frame holds its count");
    let held: Vec<Items> = frame.edits().map(|edit| items(&edit)).collect();
    let edits: Result<Vec<RootEdit<'_>>, ListRefused> =
        frame.edits().zip(&held).map(|(edit, items)| restated(edit, items)).collect();
    let edits = edits.expect("a whole frame's lists are lists a sender states");
    let batch = RootBatch::new(&edits).expect("a whole frame's edits are a batch");
    let buffer = BUFFER.take().unwrap_or_else(|| RootFrameBuffer::reserve().expect("one buffer"));
    let mut builder = buffer.begin(frame.durable(), frame.epoch(), &RootContent::of(&batch));
    // The frame's checksum chooses the slice, 37 to 100 B: each room holds
    // every unit, and a frame of a few edits is cut.
    let room_bytes = ROOT_BUILD_UNIT_BYTES_MAX + u32::from(bytes[8]) % 64;
    let lease = loop {
        match builder.append(&batch, room_bytes).expect("the batch the content holds") {
            RootBuild::More { builder: open, bytes } => {
                assert!(bytes > 0 && bytes <= room_bytes, "a slice moves, inside its room");
                builder = open;
            }
            RootBuild::Joined { .. } => panic!("the content holds one batch"),
            RootBuild::Whole { frame, .. } => break frame.seal(),
        }
    };
    assert_eq!(lease.bytes(), bytes, "canonical: decode, then encode, is identity");
    assert_eq!(lease.frame(), *frame, "an encoded batch decodes to itself");
    BUFFER.set(Some(lease.release()));
}

fn derived_agree(fold: &RootFold) {
    let lowest = fold.sections().map(|(_, section)| section.start()).min();
    assert_eq!(fold.lowest_start(), lowest, "the lowest live start");
    for (_, section) in fold.sections() {
        assert!(section.objects().all(|object| fold.names(object)), "a named object is named");
    }
    for object in fold.dropped().filter(|object| object.kind != ObjectKind::Extent) {
        assert!(!fold.names(object), "a dropped name is named");
    }
    let rows = fold.counted();
    assert!(rows.windows(2).all(|pair| pair[0].end != pair[1].end), "one row an end");
    let images = |(_, section): (SectionId, &inf_log::root::RootSection)| {
        let names: Vec<ObjectName> = section
            .objects()
            .filter(|object| object.kind == ObjectKind::Image)
            .map(|object| object.name)
            .collect();
        names
    };
    let names: Vec<ObjectName> = fold.sections().flat_map(images).collect();
    let restored = match (names.iter().min(), names.iter().max()) {
        (Some(low), Some(high)) if low != high => Err(TwoImages { low: *low, high: *high }),
        (low, _) => Ok(low.copied()),
    };
    assert_eq!(fold.cell_image(|_| false).map(CellImage::name), restored, "the one image");
}

/// A window's bytes: the frame row.
const WINDOW: usize = ROOT_FRAME_BYTES_MAX as usize;

/// A begun head: a frame's magic and its header through `durable`.
const BEGUN_HEAD: usize = 24;

/// What a read of a file answers: the fold, the kept end, the last whole
/// frame and the torn one; or the refusal.
type Verdict = Result<(RootFold, u64, Option<RootKeptFrame>, Option<FailedFrame>), OpenRefused>;

/// The open's read, each window as it asks it: the frame row or all that
/// remain, read again only when asked. Every step moves or ends, so the
/// steps are bounded by the file's places.
fn by_windows(file: &[u8]) -> Verdict {
    let mut step = RootOpenRead::begin(file.len() as u64);
    let mut window: &[u8] = &[];
    for _ in 0..=2 * file.len() + 2 {
        let read = match step {
            RootReadStep::Ended(end) => {
                return end.map(|read| {
                    let (end, last, torn) = (read.end_bytes(), read.last(), read.torn());
                    (read.into_fold(), end, last, torn)
                });
            }
            RootReadStep::More(read) => read,
        };
        if let RootWants::Read(asked) = read.wants() {
            let at = asked.at as usize;
            assert!(at <= file.len(), "a window begins inside the file");
            assert_eq!(asked.bytes as usize, WINDOW.min(file.len() - at), "the row, or the rest");
            window = &file[at..at + asked.bytes as usize];
        }
        step = read.step(window);
    }
    panic!("the read does not end");
}

/// One read of the whole file. `quiet` bytes from the first failed frame's
/// place on are known to hold no magic, and are passed unread.
fn at_once(file: &[u8], quiet: usize) -> Verdict {
    let handed = |at: usize| &file[at..file.len().min(at + WINDOW)];
    let (mut fold, mut at, mut last) = (RootFold::new(), 0usize, None);
    let failed = loop {
        if at >= file.len() {
            return Ok((fold, at as u64, last, None));
        }
        match read_frame(handed(at), at as u64) {
            FrameRead::Whole(frame) => {
                let refused = |error| OpenRefused::RootFrame { at: at as u64, error };
                fold.apply(&frame).map_err(refused)?;
                last = Some(RootKeptFrame { at: at as u64, length_bytes: frame.length_bytes() });
                at += frame.length_bytes() as usize;
            }
            FrameRead::Err(error) => return Err(OpenRefused::RootFrame { at: at as u64, error }),
            FrameRead::Failed(failed) => break failed,
        }
    };
    let mut sums = 0u32;
    for place in (at + 1).max(at + quiet)..file.len().saturating_sub(BEGUN_HEAD - 1) {
        if file[place..place + 4] != ROOT_FRAME_MAGIC {
            continue;
        }
        let durable = u64::from_le_bytes(file[place + 16..place + 24].try_into().unwrap());
        let stated = if durable == place as u64 {
            Some(Stated::Begun { at: place as u64 })
        } else if durable <= at as u64 {
            None
        } else {
            // A place past rows 1 to 4 costs a checksum, whatever it finds.
            let whole = match read_frame(handed(place), place as u64) {
                FrameRead::Failed(FailedFrame::Crc { .. }) => Some(false),
                FrameRead::Failed(_) => None,
                FrameRead::Whole(_) | FrameRead::Err(_) => Some(true),
            };
            sums += u32::from(whole.is_some());
            match whole {
                Some(_) if sums > ROOT_BEHIND_READS_MAX => {
                    Some(Stated::PastBound { at: place as u64 })
                }
                Some(true) => Some(Stated::Whole { at: place as u64 }),
                Some(false) | None => None,
            }
        };
        if let Some(stated) = stated {
            return Err(OpenRefused::RootLostBlock { at: at as u64, failed, stated });
        }
    }
    if at == 0 && file.len() > ROOT_OWN_FRAME_BYTES as usize {
        return Err(OpenRefused::RootHeadLost { failed, length_bytes: file.len() as u64 });
    }
    Ok((fold, at as u64, last, Some(failed)))
}

/// Reads across a window's edge in this process. A run's log shows the leg
/// engaged: each power of two of them is a line.
static EDGE_READS: AtomicU32 = AtomicU32::new(0);

/// The input as a file; and, for one input in 4,096, the input behind a gap
/// of zeros that ends up to 47 B short of the first window's end, so that a
/// magic, a begun head and a frame of the input are each cut by that edge.
fn open_read(data: &[u8]) {
    assert_eq!(by_windows(data), at_once(data, 0), "the open's read by windows");
    let Some(short) = data.first().map(|first| usize::from(*first) % 48) else { return };
    if crc32c(data) % 4_096 != 0 {
        return;
    }
    let gap = WINDOW - short;
    let mut file = vec![0u8; gap];
    file.extend_from_slice(data);
    assert_eq!(by_windows(&file), at_once(&file, gap), "the open's read across a window's edge");
    let reads = EDGE_READS.fetch_add(1, Ordering::Relaxed) + 1;
    if reads.is_power_of_two() {
        eprintln!("root_decode: {reads} reads across a window's edge");
    }
}

/// The input with the checksum of each frame place set to its bytes' own, as
/// far as the places' stated lengths lead.
fn checksummed(data: &[u8]) -> Vec<u8> {
    let mut bytes = data.to_vec();
    let mut rest = &mut bytes[..];
    for _ in 0..FRAMES_MAX {
        let Some(len) = rest.get(4..8).and_then(|len| len.try_into().ok()) else { break };
        let end = (u32::from_le_bytes(len) as usize).saturating_add(12);
        if end > rest.len() {
            break;
        }
        let (frame, behind) = std::mem::take(&mut rest).split_at_mut(end);
        let crc = crc32c(&frame[12..]);
        frame[8..12].copy_from_slice(&crc.to_le_bytes());
        rest = behind;
    }
    bytes
}

fn walk(data: &[u8]) {
    let mut fold = RootFold::new();
    let mut rest = data;
    for _ in 0..FRAMES_MAX {
        // The greatest offset: no `durable` is ahead of it, so every later
        // row is reached.
        let frame = match read_frame(rest, u64::MAX) {
            FrameRead::Whole(frame) => frame,
            FrameRead::Failed(_) | FrameRead::Err(_) => return,
        };
        let (bytes, behind) = rest.split_at(frame.length_bytes() as usize);
        round_trip(&frame, bytes);
        if let Some(before) = frame.durable().checked_sub(1) {
            let ahead = RootDecodeError::DurableAhead { at: before, durable: frame.durable() };
            assert_eq!(read_frame(rest, before), FrameRead::Err(ahead));
        }
        assert_eq!(read_frame(rest, frame.durable()), FrameRead::Whole(frame));
        let before = fold.clone();
        match fold.apply(&frame) {
            Ok(()) => derived_agree(&fold),
            Err(_) => assert_eq!(fold, before, "a refused frame changes nothing"),
        }
        rest = behind;
    }
}

fuzz_target!(|data: &[u8]| {
    let summed = checksummed(data);
    walk(data);
    walk(&summed);
    open_read(data);
    open_read(&summed);
});
