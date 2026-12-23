//! The open's read of a root file, against files composed here by hand: a
//! frame's bytes are written from ADR-0225 D2's table by this file's own
//! `frame`, with no function of the encoder's. Trigger: whole frames, one
//! failed frame and what stands above it. Oracle: the verdict the contract
//! names for that file. Red: a tear refused, rot cut, or a frame cut by a
//! window's end read as torn.

use inf_log::limits::{
    ROOT_BEHIND_READS_MAX, ROOT_FRAME_BYTES_MAX, ROOT_OPEN_SCAN_BYTES_SLICE, ROOT_OWN_FRAME_BYTES,
};
use inf_log::root::{
    FailedFrame, OpenRefused, RootDecodeError, RootEpoch, RootFileRead, RootKeptFrame,
    RootOpenRead, RootReadStep, RootWants, Stated,
};
use inf_simd::crc32c;

const F: usize = ROOT_FRAME_BYTES_MAX as usize;
/// A `segment` frame alone: a header and one edit of 13 B.
const SEGMENT_FRAME: usize = 41;

fn edit(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut bytes = vec![tag];
    bytes.extend((body.len() as u32).to_le_bytes());
    bytes.extend(body);
    bytes
}

/// A frame with a true `len` and `crc` over whatever it is told to hold.
fn frame(epoch: u32, durable: u64, edits: &[Vec<u8>]) -> Vec<u8> {
    let mut covered = epoch.to_le_bytes().to_vec();
    covered.extend(durable.to_le_bytes());
    covered.extend((edits.len() as u32).to_le_bytes());
    covered.extend(edits.concat());
    let mut bytes = b"IRF1".to_vec();
    bytes.extend((covered.len() as u32).to_le_bytes());
    bytes.extend(crc32c(&covered).to_le_bytes());
    bytes.extend(covered);
    bytes
}

fn own(epoch: u32) -> Vec<u8> {
    let mut body = epoch.to_le_bytes().to_vec();
    body.extend([epoch as u8; 16]);
    body.extend(4u32.to_le_bytes());
    body.extend(9u64.to_le_bytes());
    edit(1, &body)
}

fn segment(upto: u64) -> Vec<u8> {
    edit(14, &(upto << 32).to_le_bytes())
}

/// Appends a `segment` frame at the file's end, of `edits` edits.
fn grow(file: &mut Vec<u8>, upto: &mut u64, edits: u64) {
    let named: Vec<_> = (1..=edits).map(|n| segment(*upto + n)).collect();
    *upto += edits;
    let at = file.len() as u64;
    file.extend(frame(1, at, &named));
}

/// A root of an `own` and `frames` `segment` frames, each at its place.
fn root(frames: u64) -> Vec<u8> {
    let (mut file, mut upto) = (frame(1, 0, &[own(1)]), 0);
    for _ in 0..frames {
        grow(&mut file, &mut upto, 1);
    }
    file
}

/// A root of whole frames that ends at `end` exactly: frames of one edit,
/// 41 B, and of two, 54 B.
fn root_to(end: usize) -> Vec<u8> {
    let (mut file, mut upto) = (frame(1, 0, &[own(1)]), 0);
    while end - file.len() > 4_096 {
        grow(&mut file, &mut upto, 1);
    }
    let left = end - file.len();
    let twos = (0..).find(|twos| (left - 54 * twos).is_multiple_of(SEGMENT_FRAME)).unwrap();
    for _ in 0..twos {
        grow(&mut file, &mut upto, 2);
    }
    while file.len() < end {
        grow(&mut file, &mut upto, 1);
    }
    assert_eq!(file.len(), end);
    file
}

/// Reads `file` to its verdict, each window as the read asks it.
fn read(file: &[u8]) -> Result<RootFileRead, OpenRefused> {
    read_in_steps(file).0
}

/// The verdict on `file`, and the steps it took.
fn read_in_steps(file: &[u8]) -> (Result<RootFileRead, OpenRefused>, usize) {
    let mut step = RootOpenRead::begin(file.len() as u64);
    let mut window: &[u8] = &[];
    let mut steps = 0;
    loop {
        let read = match step {
            RootReadStep::Ended(end) => return (end, steps),
            RootReadStep::More(read) => read,
        };
        steps += 1;
        if let RootWants::Read(asked) = read.wants() {
            let at = asked.at as usize;
            assert_eq!(asked.bytes as usize, F.min(file.len() - at), "the row, or all that remain");
            window = &file[at..at + asked.bytes as usize];
        }
        step = read.step(window);
    }
}

/// A root of two `segment` frames and a failed third, a frame whose last
/// byte rotted or tore; answers the file and the failed frame's offset.
fn failed_third() -> (Vec<u8>, u64) {
    let mut file = root(2);
    let at = file.len() as u64;
    let mut torn = frame(1, at, &[segment(3)]);
    *torn.last_mut().unwrap() ^= 1;
    file.extend(torn);
    (file, at)
}

/// A head through `durable`, and `more` bytes of a header behind it.
fn head(durable: u64, more: usize) -> Vec<u8> {
    let mut bytes = b"IRF1".to_vec();
    bytes.extend([0xEE; 12]);
    bytes.extend(durable.to_le_bytes());
    bytes.extend(vec![0xEE; more]);
    bytes
}

fn cut_at(file: &[u8], at: u64) {
    let read = read(file).unwrap_or_else(|refused| panic!("A TEAR WAS REFUSED: {refused:?}"));
    assert_eq!(read.end_bytes(), at);
    assert!(matches!(read.torn(), Some(FailedFrame::Crc { .. })), "{:?}", read.torn());
    let last = at - SEGMENT_FRAME as u64;
    assert_eq!(read.last(), Some(RootKeptFrame { at: last, length_bytes: SEGMENT_FRAME as u32 }));
    assert_eq!(
        read.fold().segments_upto().to_u64(),
        2 << 32,
        "the frames below the cut are folded"
    );
}

fn lost_block(file: &[u8], at: u64) -> Stated {
    match read(file) {
        Err(OpenRefused::RootLostBlock { at: failed_at, stated, .. }) => {
            assert_eq!(failed_at, at);
            stated
        }
        other => panic!("ROT WAS CUT, or refused by another name: {other:?}"),
    }
}

#[test]
fn every_frame_whole_is_read_to_the_file_s_end() {
    let file = root(3);
    let whole = read(&file).unwrap();
    assert_eq!((whole.end_bytes(), whole.torn()), (file.len() as u64, None));
    let last = (file.len() - SEGMENT_FRAME) as u64;
    assert_eq!(whole.last(), Some(RootKeptFrame { at: last, length_bytes: SEGMENT_FRAME as u32 }));
    assert_eq!(whole.fold().epoch(), RootEpoch(1));
    assert_eq!(whole.fold().segments_upto().to_u64(), 3 << 32);
    let empty = read(&[]).unwrap();
    assert_eq!((empty.end_bytes(), empty.last(), empty.torn()), (0, None, None));
    assert!(empty.fold().owner().is_none());
}

/// The fence's table: what stands above a failed frame at `e`, and whether
/// it states `e` durable.
#[test]
fn a_place_above_a_failed_frame_states_it_durable_or_is_passed() {
    let (base, e) = failed_third();
    let p = base.len() as u64;
    let above = |bytes: &[u8]| [base.as_slice(), bytes].concat();
    cut_at(&base, e);
    // A head of 23 B has no `durable`; one of 24 B at its own offset has.
    cut_at(&above(&head(p, 0)[..23]), e);
    assert_eq!(lost_block(&above(&head(p, 0)), e), Stated::Begun { at: p });
    assert_eq!(
        lost_block(&above(&[&[0; 7][..], &head(p + 7, 9)[..]].concat()), e),
        Stated::Begun { at: p + 7 }
    );
    cut_at(&above(&head(p + 1, 9)), e);
    // The first byte above `e` is a place.
    let next = [&base[..e as usize], &[0][..], &head(e + 1, 9)[..]].concat();
    assert_eq!(lost_block(&next, e), Stated::Begun { at: e + 1 });
    // A whole frame states what its header says: one past `e` is a lost
    // block, `e` itself says nothing of the frame at `e`.
    let whole = |durable| frame(1, durable, &[segment(3)]);
    assert_eq!(lost_block(&above(&whole(e + 1)), e), Stated::Whole { at: p });
    cut_at(&above(&whole(e)), e);
    // A frame its row refuses states it too: its checksum holds.
    let refused = frame(1, e + 1, &[edit(0, &[])]);
    assert_eq!(lost_block(&above(&refused), e), Stated::Whole { at: p });
    let ahead = frame(1, u64::MAX, &[segment(3)]);
    assert_eq!(lost_block(&above(&ahead), e), Stated::Whole { at: p });
    // A frame that says nothing hides no byte: a begun head in its body.
    let inner = p + 28 + 5;
    let hiding = frame(1, e, &[edit(0, &head(inner, 0))]);
    assert_eq!(lost_block(&above(&hiding), e), Stated::Begun { at: inner });
    // A hundred torn frames whose heads read as frames past `e`: a cut.
    let torn: Vec<u8> = (0..100).flat_map(|_| unsummed(e + 5)).collect();
    cut_at(&above(&torn), e);
}

/// A frame's bytes whose `len` holds and whose `crc` does not.
fn unsummed(durable: u64) -> Vec<u8> {
    let mut bytes = frame(1, durable, &[segment(3)]);
    bytes[8] ^= 1;
    bytes
}

#[test]
fn the_read_sums_at_most_the_row_above_a_failed_frame() {
    let (base, e) = failed_third();
    let places = |count: u32| -> Vec<u8> {
        let torn: Vec<u8> = (0..count).flat_map(|_| unsummed(e + 5)).collect();
        [base.as_slice(), torn.as_slice()].concat()
    };
    cut_at(&places(ROOT_BEHIND_READS_MAX), e);
    let past = places(ROOT_BEHIND_READS_MAX + 1);
    let last = (past.len() - SEGMENT_FRAME) as u64;
    assert_eq!(lost_block(&past, e), Stated::PastBound { at: last });
}

/// A frame of the byte row whose checksum holds and whose one edit no
/// reader takes: read whole it refuses the open by its tag, and read short
/// of its end it would be cut as torn.
fn of_the_row(at: u64) -> Vec<u8> {
    let bytes = frame(1, at, &[edit(0, &vec![0x5A; F - 28 - 5])]);
    assert_eq!(bytes.len(), F);
    bytes
}

#[test]
fn a_frame_of_the_row_reads_whole_at_each_edge_of_a_window() {
    for at in [65, F - 28, F - 27, F - 1, F, F + SEGMENT_FRAME] {
        let mut file = if at == 65 { root(0) } else { root_to(at) };
        file.extend(of_the_row(at as u64));
        let error = RootDecodeError::BadTag { edit: 0, tag: 0 };
        let refused = OpenRefused::RootFrame { at: at as u64, error };
        assert_eq!(read(&file).err(), Some(refused), "A FRAME CUT BY A WINDOW READ TORN, at {at}");
    }
}

#[test]
fn a_place_is_read_across_a_window_s_edge() {
    let (base, e) = failed_third();
    let padded = |to: usize, bytes: &[u8]| {
        let mut file = base.clone();
        file.resize(to, 0);
        file.extend(bytes);
        file
    };
    // A frame whose head the first window cuts; a magic it cuts; a head
    // in the second window.
    let p = (F - 10) as u64;
    let whole = frame(1, e + 1, &[segment(3)]);
    assert_eq!(lost_block(&padded(F - 10, &whole), e), Stated::Whole { at: p });
    let p = (F - 2) as u64;
    assert_eq!(lost_block(&padded(F - 2, &head(p, 0)), e), Stated::Begun { at: p });
    let p = (F + 1_000) as u64;
    assert_eq!(lost_block(&padded(F + 1_000, &head(p, 0)), e), Stated::Begun { at: p });
    cut_at(&padded(2 * F + 5, &head(p, 0)[..23]), e);
}

/// The first slice of places above `e` ends inside a head, at each of its
/// bytes, its magic's three seams among them: the head is found.
#[test]
fn a_place_is_read_across_a_slice_s_edge() {
    let (base, e) = failed_third();
    let edge = e as usize + 1 + ROOT_OPEN_SCAN_BYTES_SLICE as usize;
    for p in edge - 30..edge + 3 {
        let mut file = base.clone();
        file.resize(p, 0);
        file.extend(head(p as u64, 0));
        assert_eq!(lost_block(&file, e), Stated::Begun { at: p as u64 });
    }
}

/// Above a failed frame a step ends at its slice of places, and at each
/// checksum: sixteen slices of zeros and forty places summed are as many
/// steps at least.
#[test]
fn a_step_above_a_failed_frame_is_bounded() {
    let (mut file, e) = failed_third();
    file.resize(file.len() + 16 * ROOT_OPEN_SCAN_BYTES_SLICE as usize, 0);
    let (zeros, steps) = read_in_steps(&file);
    assert_eq!(zeros.map(|read| read.end_bytes()), Ok(e));
    assert!(steps > 16, "A STEP PASSED ITS SLICE: {steps}");
    let (base, e) = failed_third();
    let torn: Vec<u8> = (0..40).flat_map(|_| unsummed(e + 5)).collect();
    let (summed, steps) = read_in_steps(&[base, torn].concat());
    assert_eq!(summed.map(|read| read.end_bytes()), Ok(e));
    assert!(steps > 40, "A STEP SUMMED TWO PLACES: {steps}");
}

#[test]
fn a_torn_birth_is_cut_and_a_lost_head_refused() {
    let born = root(0);
    assert_eq!(born.len(), ROOT_OWN_FRAME_BYTES as usize);
    let torn = read(&born[..born.len() - 1]).unwrap();
    assert_eq!((torn.end_bytes(), torn.last()), (0, None));
    assert!(torn.torn().is_some() && torn.fold().owner().is_none());
    let rotted = vec![0xAB; born.len()];
    assert_eq!(read(&rotted).unwrap().end_bytes(), 0);
    let longer = vec![0xAB; born.len() + 1];
    let failed = FailedFrame::NoMagic { found: [0xAB; 4] };
    let lost = OpenRefused::RootHeadLost { failed, length_bytes: longer.len() as u64 };
    assert_eq!(read(&longer).err(), Some(lost));
}

#[test]
fn a_frame_refused_at_its_place_cuts_nothing() {
    let base = root(1);
    let at = base.len() as u64;
    let with = |bytes: Vec<u8>| [base.as_slice(), bytes.as_slice()].concat();
    let (found, expected) = (RootEpoch(2), RootEpoch(1));
    let error = RootDecodeError::FrameEpoch { found, expected };
    let by_fold = read(&with(frame(2, at, &[segment(2)])));
    assert_eq!(by_fold.err(), Some(OpenRefused::RootFrame { at, error }));
    let error = RootDecodeError::DurableAhead { at, durable: at + 1 };
    let by_bytes = read(&with(frame(1, at + 1, &[segment(2)])));
    assert_eq!(by_bytes.err(), Some(OpenRefused::RootFrame { at, error }));
    // A step handed another window than the one asked ends the read.
    let RootReadStep::More(open) = RootOpenRead::begin(at) else { panic!("a file of bytes") };
    let RootWants::Read(asked) = open.wants() else { panic!("the first window is read") };
    let RootReadStep::Ended(end) = open.step(&base[..7]) else { panic!("the read went on") };
    assert_eq!(end.err(), Some(OpenRefused::RootWindow { asked, handed_bytes: 7 }));
}
