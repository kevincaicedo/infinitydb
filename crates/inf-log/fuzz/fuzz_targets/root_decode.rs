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
//!    tier file both named and dropped.
//!
//! It shares the codec, so it is the codec's consistency; the evidence of
//! the bytes is the known answers of `tests/root_vectors.rs`, which are this
//! target's seeds.
#![no_main]

use std::cell::Cell;

use inf_log::limits::ROOT_BUILD_UNIT_BYTES_MAX;
use inf_log::root::{
    FrameRead, ListRefused, ObjectKind, ObjectList, ObjectRef, RootBatch, RootBuild, RootContent,
    RootDecodeError, RootEdit, RootFold, RootFrame, RootFrameBuffer, SectionId, SectionList,
    read_frame,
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
    walk(data);
    walk(&checksummed(data));
});
