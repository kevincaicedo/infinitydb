//! The root judge's own reader (ADR-0225 D2 and D4): a frame's read and a
//! file's scan with the cut are total on arbitrary bytes. A frame read
//! whole lies within the buffer and is the one encoding of its edits: the
//! judge's encoder writes the bytes it was read from. A file's kept frames
//! lie end to end from its first byte, and its kept end is within it.
//!
//! The judge is a second implementation of the root's format. The leg
//! that holds it equal to the engine's codec, input by input, joins this
//! target in the change that adds that codec.
#![no_main]

use inf_sim::root_judge::fold::{encode_frame, read_root};
use inf_sim::root_judge::reader::{FrameRead, read_frame};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    // At the highest offset no `durable` is ahead: the edits alone decide.
    if let FrameRead::Whole(frame) = read_frame(data, u64::MAX) {
        let length = usize::try_from(frame.length_bytes).expect("a frame's bytes fit a usize");
        assert!(length <= data.len(), "a frame past the buffer");
        let again = encode_frame(frame.durable, frame.epoch, &frame.edits);
        assert_eq!(again.as_deref(), Ok(&data[..length]), "a second encoding of one batch");
    }
    let read = read_root(data);
    let mut end = 0;
    for (frame, lines) in &read.kept {
        assert_eq!(frame.at, end, "a kept frame begins where the one before ends");
        assert_eq!(lines.len(), frame.edits.len(), "a word an edit");
        end = frame.end_bytes();
    }
    let length = u64::try_from(data.len()).expect("a buffer's length fits a u64");
    if let Ok(scan) = &read.verdict {
        assert!(scan.end_bytes == end && end <= length, "the kept end is the last kept frame's");
        assert!(scan.cut.is_some() || end == length, "no cut, and bytes behind the end");
        assert!(scan.beyond.iter().all(|frame| frame.at > end && frame.durable <= end));
    }
});
