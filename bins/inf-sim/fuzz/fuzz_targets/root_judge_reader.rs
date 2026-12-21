//! The root judge's own reader (ADR-0225 D2 and D4): a frame's read and a
//! file's scan with the cut are total on arbitrary bytes. A frame read
//! whole lies within the buffer and is the one encoding of its edits: the
//! judge's encoder writes the bytes it was read from. A file's kept frames
//! lie end to end from its first byte, and its kept end is within it. A
//! cut has no begun head behind it, and a lost block names bytes that
//! state it: both are read here from the bytes, not from the reader.
//!
//! An input is read twice: as it is, and as one frame's bytes behind `crc`
//! under a header this target writes, so its edits are read whatever a
//! mutation did to a checksum.
//!
//! The judge is a second implementation of the root's format. The leg
//! that holds it equal to the engine's codec, input by input, joins this
//! target in the change that adds that codec.
#![no_main]

use inf_sim::root_judge::fold::{encode_frame, frame_at, read_root};
use inf_sim::root_judge::reader::{FrameRead, RootRefusal, crc32c, read_frame};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    frame_is_canonical(data);
    file_is_cut_by_its_bytes(data);
    let length = u32::try_from(data.len()).expect("a buffer's length fits a u32");
    let header = [&b"IRF1"[..], &length.to_le_bytes(), &crc32c(data).to_le_bytes()].concat();
    let framed = [&header[..], data].concat();
    frame_is_canonical(&framed);
    file_is_cut_by_its_bytes(&framed);
});

fn frame_is_canonical(data: &[u8]) {
    // At the highest offset no `durable` is ahead: the edits alone decide.
    if let FrameRead::Whole(frame) = read_frame(data, u64::MAX) {
        let length = usize::try_from(frame.length_bytes).expect("a frame's bytes fit a usize");
        assert!(length <= data.len(), "a frame past the buffer");
        let again = encode_frame(frame.durable, frame.epoch, &frame.edits);
        assert_eq!(again.as_deref(), Ok(&data[..length]), "a second encoding of one batch");
    }
}

/// The `durable` a frame's magic at `at` states, read by hand: the eight
/// bytes sixteen behind the magic. `None` where no magic or no field is.
fn head_states(data: &[u8], at: u64) -> Option<u64> {
    let head = data.get(usize::try_from(at).ok()?..)?;
    let field = head.get(16..24).filter(|_| head.starts_with(b"IRF1"))?;
    Some(field.iter().rev().fold(0, |value, &byte| value << 8 | u64::from(byte)))
}

fn file_is_cut_by_its_bytes(data: &[u8]) {
    let read = read_root(data);
    let mut end = 0;
    for (frame, lines) in &read.kept {
        assert_eq!(frame.at, end, "a kept frame begins where the one before ends");
        assert_eq!(lines.len(), frame.edits.len(), "a word an edit");
        end = frame.end_bytes();
    }
    if let Some(last) = read.kept.last() {
        assert_eq!(frame_at(data, last.0.at).as_ref(), Some(last), "one frame, two reads");
    }
    let length = u64::try_from(data.len()).expect("a buffer's length fits a u64");
    match &read.verdict {
        Ok(scan) => {
            assert!(
                scan.end_bytes == end && end <= length,
                "the kept end is the last kept frame's"
            );
            assert!(scan.cut.is_some() || end == length, "no cut, and bytes behind the end");
            assert!(scan.beyond.iter().all(|frame| frame.at > end && frame.durable <= end));
            let inside = |at: &u64| {
                scan.beyond.iter().any(|frame| (frame.at..frame.end_bytes()).contains(at))
            };
            let begun = (end + 1..length)
                .filter(|at| !inside(at))
                .find(|&at| scan.cut.is_some() && head_states(data, at) == Some(at));
            assert_eq!(begun, None, "a cut ahead of a begun frame");
        }
        Err(RootRefusal::LostBlock { at, stated_at, .. }) => {
            assert!(*at == end && stated_at > at, "a statement ahead of its hole");
            assert!(head_states(data, *stated_at).is_some_and(|durable| durable > *at));
        }
        Err(RootRefusal::Decode { at, .. } | RootRefusal::BehindPastBound { at }) => {
            assert_eq!(*at, end, "a refusal past the kept frames");
        }
        Err(RootRefusal::HeadLost { length_bytes, .. }) => {
            assert!(end == 0 && *length_bytes == length && length > 65, "a birth is no lost head");
        }
        Err(RootRefusal::SnapshotUnread) => assert!(data.starts_with(b"IRS1")),
    }
}
