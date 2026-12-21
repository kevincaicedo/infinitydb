//! The root codec at its edges: each row of the reader's table reached by
//! the hostile values the limits generate, each refusal of the encoder, and
//! the round trip. The frames the reader is given are composed here, field
//! by field, so a row is reached by bytes the encoder cannot write.

use inf_foundation::KeyHashId;
use inf_log::limits::{ROOT_FRAME_BYTES_MAX, ROOT_FRAME_EDITS_MAX, ROOT_LIST_ITEMS_MAX};
use inf_log::root::{
    BoundRow, FailedFrame, FrameRead, LeaseClass, ListRefused, ObjectKind, ObjectList, ObjectName,
    ObjectRef, PastFrame, RootBatch, RootBuild, RootContent, RootCursor, RootDecodeError, RootEdit,
    RootEpoch, RootFrameBuffer, RootFrameLease, RootUnbuilt, SectionId, SectionList, read_frame,
};
use inf_log::{Lsn, NsId};
use inf_simd::crc32c;
use proptest::prelude::*;

const AT: u64 = 1 << 20;
const F: u32 = ROOT_FRAME_BYTES_MAX;

fn edit(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut bytes = vec![tag];
    bytes.extend((body.len() as u32).to_le_bytes());
    bytes.extend(body);
    bytes
}

/// A frame with a true `len` and `crc` over whatever it is told to hold.
fn frame(durable: u64, count: u32, edits: &[u8]) -> Vec<u8> {
    let mut covered = 7u32.to_le_bytes().to_vec();
    covered.extend(durable.to_le_bytes());
    covered.extend(count.to_le_bytes());
    covered.extend(edits);
    let mut bytes = b"IRF1".to_vec();
    bytes.extend((covered.len() as u32).to_le_bytes());
    bytes.extend(crc32c(&covered).to_le_bytes());
    bytes.extend(covered);
    bytes
}

fn one(tag: u8, body: &[u8]) -> Vec<u8> {
    frame(AT, 1, &edit(tag, body))
}

fn refused(bytes: &[u8]) -> RootDecodeError {
    match read_frame(bytes, AT) {
        FrameRead::Err(error) => error,
        other => panic!("a refusal was expected, got {other:?}"),
    }
}

fn failed(bytes: &[u8]) -> FailedFrame {
    match read_frame(bytes, AT) {
        FrameRead::Failed(failed) => failed,
        other => panic!("a failed frame was expected, got {other:?}"),
    }
}

fn whole(bytes: &[u8]) -> Vec<RootEdit<'_>> {
    match read_frame(bytes, AT) {
        FrameRead::Whole(frame) => frame.edits().collect(),
        other => panic!("a whole frame was expected, got {other:?}"),
    }
}

fn tier_files(count: u32) -> Vec<ObjectRef> {
    (0..u64::from(count))
        .map(|name| ObjectRef { kind: ObjectKind::TierFile, name: ObjectName::from_u64(name) })
        .collect()
}

/// Builds the frame of `batches` in `buffer`, `room_bytes` a slice.
fn built(
    buffer: RootFrameBuffer,
    at: u64,
    epoch: RootEpoch,
    batches: &[RootBatch<'_>],
    room_bytes: u32,
) -> RootFrameLease {
    let (head, behind) = batches.split_first().expect("a frame holds a batch");
    let mut content = RootContent::of(head);
    for batch in behind {
        content.join(batch).expect("the batches are one frame's");
    }
    let (mut builder, mut next) = (buffer.begin(at, epoch, &content), 0);
    loop {
        match builder.append(&batches[next], room_bytes).expect("the batch the content holds") {
            RootBuild::More { builder: open, bytes } => {
                assert!(bytes > 0 && bytes <= room_bytes, "a slice moves, inside its room");
                builder = open;
            }
            RootBuild::Joined { builder: open, .. } => (builder, next) = (open, next + 1),
            RootBuild::Whole { frame, .. } => return frame.seal(),
        }
    }
}

fn sealed(at: u64, batches: &[&[RootEdit<'_>]]) -> RootFrameLease {
    let batches: Vec<_> = batches.iter().map(|edits| RootBatch::new(edits).unwrap()).collect();
    built(RootFrameBuffer::reserve().unwrap(), at, RootEpoch(7), &batches, F)
}

/// A frame of exactly `F - under` bytes: one `drop` and some `retire`s.
fn sized(objects: u32, retires: usize) -> Vec<u8> {
    let files = tier_files(objects);
    let mut edits = vec![RootEdit::Drop {
        section: SectionId(1),
        end: Lsn::from_u64(9),
        drops: ObjectList::new(&files).unwrap(),
    }];
    edits.extend(std::iter::repeat_n(RootEdit::Retire, retires));
    sealed(AT, &[&edits]).bytes().to_vec()
}

#[test]
fn len_answers_at_each_edge() {
    let stated = |len: u32| {
        let mut bytes = frame(AT, 1, &edit(16, &[]));
        bytes[4..8].copy_from_slice(&len.to_le_bytes());
        bytes
    };
    for len in [0, 15, F - 11, u32::MAX] {
        assert_eq!(failed(&stated(len)), FailedFrame::Len { len }, "len {len}");
    }
    assert_eq!(refused(&frame(AT, 0, &[])), RootDecodeError::EmptyFrame, "len 16, no edit");
    assert_eq!(refused(&frame(AT, 1, &[])), RootDecodeError::Overrun { edit: 0 }, "len 16");
    assert_eq!(refused(&frame(AT, 1, &[16, 0, 0, 0])), RootDecodeError::Overrun { edit: 0 });
    assert_eq!(whole(&one(16, &[])), [RootEdit::Retire], "len 21, a retire alone");
    let cut = one(16, &[]);
    assert_eq!(
        failed(&cut[..cut.len() - 1]),
        FailedFrame::LenPastEnd { len: 21, remaining_bytes: 32 },
        "one past the file's end"
    );
    // 28 + 25 + 9 × 466,025 + 5 × 5 is one byte under the row; with
    // 466,024 objects and seven retires it is the row.
    let under = sized(466_025, 5);
    assert_eq!(under.len() as u32, F - 1);
    assert_eq!(whole(&under).len(), 6);
    let full = sized(466_024, 7);
    assert_eq!(full.len() as u32, F);
    assert_eq!(whole(&full).len(), 8, "a frame of F whole");
}

#[test]
fn counts_answer_at_each_edge() {
    let retires = |count: u32| edit(16, &[]).repeat(count as usize);
    assert_eq!(whole(&frame(AT, 4_095, &retires(4_095))).len(), 4_095);
    assert_eq!(whole(&frame(AT, 4_096, &retires(4_096))).len(), ROOT_FRAME_EDITS_MAX as usize);
    for count in [4_097, u32::MAX] {
        assert_eq!(
            refused(&frame(AT, count, &retires(4_097))),
            RootDecodeError::PastBound { row: BoundRow::Edits, count }
        );
    }
    // A `drop` alone at the list row is the largest list a frame holds,
    // eight bytes under the byte row.
    let most = sized(ROOT_LIST_ITEMS_MAX, 0);
    assert_eq!(most.len() as u32, F - 8);
    assert!(matches!(whole(&most)[..], [RootEdit::Drop { drops, .. }] if drops.len() == 466_027));
    // The counts past their row are read before any item: the bodies here
    // hold none, and nothing is allocated for what they state.
    for count in [466_028u32, u32::MAX] {
        let mut drop_body = [0u8; 20];
        drop_body[16..].copy_from_slice(&count.to_le_bytes());
        let bound = RootDecodeError::PastBound { row: BoundRow::ListItems, count };
        assert_eq!(refused(&one(9, &drop_body)), bound);
        let mut ckpt_body = [0u8; 32];
        ckpt_body[28..].copy_from_slice(&count.to_le_bytes());
        assert_eq!(refused(&one(4, &ckpt_body)), bound, "the second list's count");
        let mut lease_body = [0u8; 21];
        lease_body[8] = 1;
        lease_body[17..].copy_from_slice(&count.to_le_bytes());
        assert_eq!(refused(&one(6, &lease_body)), bound);
    }
}

/// Each tag's `body_len` with every list empty, from the format's table.
const FIXED: [u32; 16] = [32, 12, 24, 32, 32, 21, 8, 8, 20, 16, 8, 28, 4, 8, 4, 0];

#[test]
fn tags_and_body_lengths_answer_at_each_edge() {
    for tag in [0u8, 17, 255] {
        assert_eq!(refused(&one(tag, &[])), RootDecodeError::BadTag { edit: 0, tag });
    }
    // An edit past `len` is an overrun before its tag is read.
    assert_eq!(refused(&frame(AT, 1, &[0, 9, 0, 0, 0])), RootDecodeError::Overrun { edit: 0 });
    for (tag, fixed) in (1u8..).zip(FIXED) {
        let mut body = vec![0u8; fixed as usize + 1];
        if tag == 6 {
            body[8] = 1;
        }
        let exact = one(tag, &body[..fixed as usize]);
        assert_eq!(whole(&exact).len(), 1, "tag {tag} at its fixed part");
        assert_eq!(whole(&exact)[0].tag(), tag);
        let over = RootDecodeError::BodyLen { edit: 0, tag, body_len: fixed + 1 };
        assert_eq!(refused(&one(tag, &body)), over, "tag {tag}, one over");
        if let Some(under) = fixed.checked_sub(1) {
            let short = RootDecodeError::BodyLen { edit: 0, tag, body_len: under };
            assert_eq!(refused(&one(tag, &body[..under as usize])), short, "tag {tag}, one under");
        }
    }
}

#[test]
fn a_list_is_bounded_by_the_body_that_holds_it() {
    let body_len = |tag, body_len| RootDecodeError::BodyLen { edit: 0, tag, body_len };
    assert_eq!(refused(&one(9, &[])), body_len(9, 0));
    assert_eq!(refused(&one(9, &[0; 19])), body_len(9, 19));
    let mut drop_of_one = [0u8; 20];
    drop_of_one[16] = 1;
    assert_eq!(refused(&one(9, &drop_of_one)), body_len(9, 20), "one item, no byte for it");
    let mut ckpt = [0u8; 32];
    ckpt[24..28].copy_from_slice(&ROOT_LIST_ITEMS_MAX.to_le_bytes());
    assert_eq!(refused(&one(4, &ckpt)), body_len(4, 32), "466,027 adds in a 32 B body");
    // One add takes the bytes the second list's count needs.
    let mut ckpt = [0u8; 37];
    ckpt[24] = 1;
    ckpt[28] = 1;
    assert_eq!(refused(&one(4, &ckpt)), body_len(4, 37));
}

fn drop_body(items: &[(u8, u64)]) -> Vec<u8> {
    [vec![0; 16], list(items)].concat()
}

fn drop_of(items: &[(u8, u64)]) -> Vec<u8> {
    one(9, &drop_body(items))
}

fn lease_of(class: u8, sections: &[u64]) -> Vec<u8> {
    let mut body = vec![0u8; 17];
    body[8] = class;
    body.extend((sections.len() as u32).to_le_bytes());
    body.extend(sections.iter().flat_map(|section| section.to_le_bytes()));
    one(6, &body)
}

#[test]
fn code_points_and_order_answer_at_each_edge() {
    for kind in [0u8, 5, 255] {
        assert_eq!(refused(&drop_of(&[(kind, 1)])), RootDecodeError::BadKind { edit: 0, kind });
    }
    for kind in 1u8..=4 {
        assert_eq!(whole(&drop_of(&[(kind, 1)])).len(), 1, "kind {kind} is a code point");
    }
    for class in [0u8, 4, 255] {
        assert_eq!(refused(&lease_of(class, &[])), RootDecodeError::BadClass { edit: 0, class });
    }
    assert!(matches!(
        whole(&lease_of(3, &[2, 5]))[..],
        [RootEdit::Lease { class: LeaseClass::Fork, sections, .. }] if sections.len() == 2
    ));
    let unsorted = RootDecodeError::Unsorted { edit: 0 };
    assert_eq!(refused(&drop_of(&[(3, 4), (3, 4)])), unsorted, "equal");
    assert_eq!(refused(&drop_of(&[(3, 4), (3, 3)])), unsorted, "descending by name");
    assert_eq!(refused(&drop_of(&[(3, 1), (1, 9)])), unsorted, "descending by kind");
    assert_eq!(whole(&drop_of(&[(1, 9), (3, 1)])).len(), 1, "kind, then name");
    assert_eq!(refused(&lease_of(1, &[5, 5])), unsorted);
    assert_eq!(refused(&lease_of(1, &[5, 4])), unsorted);
    // A code point is tested before an order: the list here fails both.
    assert_eq!(refused(&drop_of(&[(3, 4), (0, 3)])), RootDecodeError::BadKind { edit: 0, kind: 0 });
}

fn list(items: &[(u8, u64)]) -> Vec<u8> {
    let mut bytes = (items.len() as u32).to_le_bytes().to_vec();
    for (kind, name) in items {
        bytes.push(*kind);
        bytes.extend(name.to_le_bytes());
    }
    bytes
}

/// The rows of one edit in their order, over both lists of a `ckpt` and a
/// `lease`'s class: each case fails two rows and the first answers.
#[test]
fn an_edit_s_rows_answer_in_order() {
    let ckpt = |adds: &[(u8, u64)], drops: &[(u8, u64)]| {
        one(4, &[vec![0; 24], list(adds), list(drops)].concat())
    };
    let unsorted = RootDecodeError::Unsorted { edit: 0 };
    let bad = |kind| RootDecodeError::BadKind { edit: 0, kind };
    let (good, descending) = ([(1, 1), (3, 1)], [(3, 1), (1, 1)]);
    assert_eq!(whole(&ckpt(&good, &good)).len(), 1);
    assert_eq!(refused(&ckpt(&descending, &good)), unsorted, "the first list's order");
    assert_eq!(refused(&ckpt(&good, &descending)), unsorted, "the second list's order");
    assert_eq!(refused(&ckpt(&[(9, 1)], &good)), bad(9), "the first list's kinds");
    assert_eq!(refused(&ckpt(&good, &[(8, 1)])), bad(8), "the second list's kinds");
    assert_eq!(refused(&ckpt(&descending, &[(8, 1)])), bad(8), "each kind, then each order");
    // An edit at a time: the first faulty edit answers by its own first row,
    // whatever row a later edit fails. Edit 1 states a body past `len`.
    let first = edit(4, &[vec![0; 24], list(&descending), list(&good)].concat());
    let past = [vec![14], 100u32.to_le_bytes().to_vec(), vec![0; 3]].concat();
    let both = frame(AT, 2, &[first, past].concat());
    assert_eq!(refused(&both), unsorted, "A LATER EDIT ANSWERED AHEAD OF THE FIRST FAULTY ONE");
    // A lease's class is read behind its list's bound and its bytes.
    let lease = |count: u32, items: &[u8]| {
        let mut body = [vec![0; 17], count.to_le_bytes().to_vec(), items.to_vec()].concat();
        body[8] = 9;
        one(6, &body)
    };
    let body_len = RootDecodeError::BodyLen { edit: 0, tag: 6, body_len: 21 };
    assert_eq!(refused(&lease(1, &[])), body_len);
    let bound = RootDecodeError::PastBound { row: BoundRow::ListItems, count: 466_028 };
    assert_eq!(refused(&lease(466_028, &[])), bound);
    let descending = [5u64.to_le_bytes(), 4u64.to_le_bytes()].concat();
    assert_eq!(refused(&lease(2, &descending)), RootDecodeError::BadClass { edit: 0, class: 9 });
}

/// The first faulty edit answers, by its first row, and names its place.
#[test]
fn a_refusal_names_its_edit() {
    let retire = edit(16, &[]);
    let faults: [(Vec<u8>, RootDecodeError); 5] = [
        (edit(17, &[]), RootDecodeError::BadTag { edit: 1, tag: 17 }),
        (edit(16, &[0]), RootDecodeError::BodyLen { edit: 1, tag: 16, body_len: 1 }),
        (edit(9, &drop_body(&[(5, 1)])), RootDecodeError::BadKind { edit: 1, kind: 5 }),
        (
            edit(6, &[4; 21][..]),
            RootDecodeError::PastBound { row: BoundRow::ListItems, count: 0x0404_0404 },
        ),
        (edit(9, &drop_body(&[(3, 1), (3, 1)])), RootDecodeError::Unsorted { edit: 1 }),
    ];
    for (fault, refusal) in faults {
        // A later edit's earlier row does not answer ahead of it.
        let edits = [retire.clone(), fault, edit(0, &[])].concat();
        assert_eq!(refused(&frame(AT, 3, &edits)), refusal);
    }
    let mut lease = [0u8; 21];
    lease[8] = 4;
    let edits = [retire, edit(6, &lease)].concat();
    assert_eq!(refused(&frame(AT, 2, &edits)), RootDecodeError::BadClass { edit: 1, class: 4 });
}

#[test]
fn a_frame_s_own_rows_answer_in_order() {
    let retire = edit(16, &[]);
    for durable in [AT - 1, AT] {
        assert_eq!(whole(&frame(durable, 1, &retire)).len(), 1);
    }
    for durable in [AT + 1, u64::MAX] {
        let ahead = RootDecodeError::DurableAhead { at: AT, durable };
        assert_eq!(refused(&frame(durable, 1, &retire)), ahead);
        // `durable` is judged before `count`.
        assert_eq!(refused(&frame(durable, 0, &[])), ahead);
    }
    let own = edit(1, &[0; 32]);
    assert_eq!(whole(&frame(AT, 1, &own)).len(), 1);
    let pair = [own.clone(), retire.clone()].concat();
    assert_eq!(refused(&frame(AT, 2, &pair)), RootDecodeError::OwnNotAlone);
    let pair = [retire.clone(), own].concat();
    assert_eq!(refused(&frame(AT, 2, &pair)), RootDecodeError::OwnNotAlone);
    // Bytes behind the last edit answer ahead of an `own` that is not alone.
    let behind = [pair, vec![0]].concat();
    assert_eq!(refused(&frame(AT, 2, &behind)), RootDecodeError::Trailing { extra_bytes: 1 });
    let trailing = [retire.clone(), vec![0; 3]].concat();
    assert_eq!(refused(&frame(AT, 1, &trailing)), RootDecodeError::Trailing { extra_bytes: 3 });
    // The second edit's header runs past `len`.
    assert_eq!(refused(&frame(AT, 2, &trailing)), RootDecodeError::Overrun { edit: 1 });
}

#[test]
fn a_frame_s_place_fails_by_its_class() {
    let good = one(14, &[0; 8]);
    assert_eq!(whole(&good).len(), 1);
    assert_eq!(failed(&good[..27]), FailedFrame::ShortHeader { remaining_bytes: 27 });
    assert_eq!(failed(&[]), FailedFrame::ShortHeader { remaining_bytes: 0 });
    let mut snapshot = good.clone();
    snapshot[..4].copy_from_slice(b"IRS1");
    assert_eq!(failed(&snapshot), FailedFrame::NoMagic { found: *b"IRS1" });
    // One bit of each header field and of the body: no flip reads whole.
    for byte in [0, 4, 8, 12, 16, 24, 28, 33, good.len() - 1] {
        for bit in 0..8 {
            let mut flipped = good.clone();
            flipped[byte] ^= 1 << bit;
            let class = failed(&flipped);
            match byte {
                0 => assert!(matches!(class, FailedFrame::NoMagic { .. }), "{class:?}"),
                4 => assert!(!matches!(class, FailedFrame::NoMagic { .. }), "{class:?}"),
                _ => assert!(matches!(class, FailedFrame::Crc { .. }), "{byte}: {class:?}"),
            }
        }
    }
}

#[test]
fn the_encoder_refuses_what_the_reader_would() {
    assert_eq!(RootBatch::new(&[]).unwrap_err(), PastFrame::Empty);
    let retires = vec![RootEdit::Retire; 4_097];
    assert!(RootBatch::new(&retires[..4_096]).is_ok());
    assert_eq!(RootBatch::new(&retires).unwrap_err(), PastFrame::Edits { count: 4_097 });
    let own = RootEdit::Own {
        epoch: RootEpoch(1),
        nonce: [9; 16],
        format: 4,
        key_hash: KeyHashId::from_u64(3),
    };
    assert_eq!(RootBatch::new(&[own, RootEdit::Retire]).unwrap_err(), PastFrame::OwnNotAlone);
    let files = tier_files(466_028);
    assert_eq!(ObjectList::new(&files).unwrap_err(), ListRefused::PastBound { count: 466_028 });
    let most = ObjectList::new(&files[..466_027]).unwrap();
    let dropped = |drops| RootEdit::Drop { section: SectionId(1), end: Lsn::from_u64(9), drops };
    let alone = [dropped(most)];
    assert_eq!(RootBatch::new(&alone).unwrap().frame_bytes(), F - 8, "a drop always fits");
    assert_eq!(
        RootBatch::new(&[dropped(most), RootEdit::Yield { epoch: RootEpoch(7) }]).unwrap_err(),
        PastFrame::Bytes { bytes: u64::from(F) + 1 },
        "one byte over"
    );
    let exact = ObjectList::new(&files[..466_024]).unwrap();
    let mut full = vec![dropped(exact)];
    full.extend([RootEdit::Retire; 7]);
    assert_eq!(RootBatch::new(&full).unwrap().frame_bytes(), F);
    let descending = [files[1], files[0]];
    assert_eq!(ObjectList::new(&descending).unwrap_err(), ListRefused::Unsorted { index: 0 });
    let equal = [files[0], files[1], files[1]];
    assert_eq!(ObjectList::new(&equal).unwrap_err(), ListRefused::Unsorted { index: 1 });
    let sections = [SectionId(2), SectionId(2)];
    assert_eq!(SectionList::new(&sections).unwrap_err(), ListRefused::Unsorted { index: 0 });
    assert!(ObjectList::EMPTY.is_empty() && SectionList::EMPTY.is_empty());
}

#[test]
fn a_frame_holds_whole_batches_or_refuses_the_next() {
    let first = [RootEdit::Segment { upto: Lsn::from_u64(1 << 32) }];
    let second = [RootEdit::Yield { epoch: RootEpoch(7) }, RootEdit::Retire];
    let both = sealed(AT, &[&first, &second]);
    assert_eq!(whole(both.bytes()), [first[0], second[0], second[1]]);
    assert_eq!(both.count(), 3);
    let alone = sealed(AT, &[&first]).bytes().to_vec();

    let own = [RootEdit::Own {
        epoch: RootEpoch(7),
        nonce: [1; 16],
        format: 4,
        key_hash: KeyHashId::from_u64(0),
    }];
    let files = tier_files(ROOT_LIST_ITEMS_MAX);
    let large = [RootEdit::Drop {
        section: SectionId(1),
        end: Lsn::from_u64(9),
        drops: ObjectList::new(&files).unwrap(),
    }];
    let retires = vec![RootEdit::Retire; 4_096];
    let head = RootBatch::new(&first).unwrap();
    let mut content = RootContent::of(&head);
    // Each refusal leaves the content as it was: the batch heads the next frame.
    let refusals: [(&[RootEdit<'_>], PastFrame); 3] = [
        (&own, PastFrame::OwnNotAlone),
        (&large, PastFrame::Bytes { bytes: u64::from(F) - 8 + 13 }),
        (&retires, PastFrame::Edits { count: 4_097 }),
    ];
    for (edits, refusal) in refusals {
        assert_eq!(content.join(&RootBatch::new(edits).unwrap()), Err(refusal));
    }
    assert_eq!(content, RootContent::of(&head), "a refused batch joined nothing");
    assert_eq!((content.edits(), content.frame_bytes()), (1, 28 + 13));
    let lease = built(both.release(), AT, RootEpoch(7), &[head], F);
    assert_eq!(lease.bytes(), alone, "a release leaves no byte of the last");

    let mut content = RootContent::of(&RootBatch::new(&own).unwrap());
    assert_eq!(content.join(&head), Err(PastFrame::OwnNotAlone));
}

fn drop_of_files(files: &[ObjectRef]) -> [RootEdit<'_>; 1] {
    [RootEdit::Drop {
        section: SectionId(1),
        end: Lsn::from_u64(9),
        drops: ObjectList::new(files).unwrap(),
    }]
}

/// A slice takes its room to the last byte and no more: a `drop` of exactly
/// 64 KiB in one, a room one byte under it or a list one item over it in
/// two, the first cut between two items.
#[test]
fn a_slice_takes_its_room_and_cuts_a_list_between_two_items() {
    const SLICE: u32 = 64 << 10;
    // 25 + 9 × 7,279 is 65,536.
    let (exact, over) = (tier_files(7_279), tier_files(7_280));
    let whole = |files: &[ObjectRef]| sealed(AT, &[&drop_of_files(files)]).bytes().to_vec();
    let slices = |files: &[ObjectRef], room_bytes: u32| {
        let edits = drop_of_files(files);
        let batch = RootBatch::new(&edits).unwrap();
        let buffer = RootFrameBuffer::reserve().unwrap();
        let mut builder = buffer.begin(AT, RootEpoch(7), &RootContent::of(&batch));
        let mut taken = Vec::new();
        loop {
            assert_eq!(builder.cursor().edit(), 0, "the one edit is not whole yet");
            match builder.append(&batch, room_bytes).unwrap() {
                RootBuild::More { builder: open, bytes } => {
                    taken.push((bytes, open.cursor().item()));
                    builder = open;
                }
                RootBuild::Joined { .. } => panic!("the content holds one batch"),
                RootBuild::Whole { frame, bytes } => {
                    taken.push((bytes, files.len() as u32));
                    let lease = frame.seal();
                    assert_eq!(lease.bytes(), whole(files), "the slices' bytes are the whole's");
                    return taken;
                }
            }
        }
    };
    assert_eq!(slices(&exact, SLICE), [(SLICE, 7_279)], "the row's last byte is in");
    assert_eq!(slices(&exact, SLICE - 1), [(SLICE - 9, 7_278), (9, 7_279)], "one byte under");
    assert_eq!(slices(&over, SLICE), [(SLICE, 7_279), (9, 7_280)], "one item over");
    // A unit is written whole or not at all: the head is 21 B, a count 4, an item 9.
    let edits = drop_of_files(&exact);
    let batch = RootBatch::new(&edits).unwrap();
    let buffer = RootFrameBuffer::reserve().unwrap();
    let mut builder = buffer.begin(AT, RootEpoch(7), &RootContent::of(&batch));
    for (room_bytes, taken, items) in [(20, 0, 0), (24, 21, 0), (3, 0, 0), (12, 4, 0), (26, 18, 2)]
    {
        let Ok(RootBuild::More { builder: open, bytes }) = builder.append(&batch, room_bytes)
        else {
            panic!("a room of {room_bytes} B ends no batch of 64 KiB")
        };
        assert_eq!((bytes, open.cursor().item()), (taken, items), "a room of {room_bytes} B");
        builder = open;
    }
    // Between two edits the cursor names the next one and none of its items:
    // the room ends 1 B short of the second `drop`'s head.
    let pair = {
        let ([first], [second]) = (drop_of_files(&exact[..2]), drop_of_files(&exact[..3]));
        [first, second]
    };
    let batch = RootBatch::new(&pair).unwrap();
    let buffer = RootFrameBuffer::reserve().unwrap();
    let builder = buffer.begin(AT, RootEpoch(7), &RootContent::of(&batch));
    let Ok(RootBuild::More { builder, bytes }) = builder.append(&batch, 43 + 20) else {
        panic!("a room of 63 B ends at the first edit's last byte")
    };
    assert_eq!((bytes, builder.cursor().edit(), builder.cursor().item()), (43, 1, 0));
}

/// A batch whose lists moved between two slices, its count and its bytes
/// unmoved: the edit the build stands in has another shape than its head
/// stated. The build stops, where its slices would seal a body of another
/// length than its header's under a true checksum.
#[test]
fn a_resumed_edit_keeps_the_shape_its_head_was_written_with() {
    let files = tier_files(12);
    let drops = |first: usize, second: usize| {
        let [first] = drop_of_files(&files[..first]);
        let [second] = drop_of_files(&files[..second]);
        [first, second]
    };
    let ckpt = |adds: usize, drops: usize| {
        [RootEdit::Ckpt {
            section: SectionId(1),
            start: Lsn::from_u64(9),
            floor_unix_ms: 0,
            adds: ObjectList::new(&files[..adds]).unwrap(),
            drops: ObjectList::new(&files[..drops]).unwrap(),
        }]
    };
    // Each: the batch, the room of its first slice (its head, a count and one
    // item), and the batch its second slice is handed.
    let (two, swapped) = (drops(8, 4), drops(4, 8));
    let (images, shifted) = (ckpt(3, 1), ckpt(2, 2));
    let moved: [(&[RootEdit<'_>], u32, &[RootEdit<'_>]); 2] =
        [(&two, 21 + 4 + 9, &swapped), (&images, 29 + 4 + 9, &shifted)];
    for (edits, room_bytes, other) in moved {
        let (batch, other) = (RootBatch::new(edits).unwrap(), RootBatch::new(other).unwrap());
        assert_eq!(batch.frame_bytes(), other.frame_bytes(), "the moved batch sums the same");
        let first = |buffer: RootFrameBuffer| {
            let builder = buffer.begin(AT, RootEpoch(7), &RootContent::of(&batch));
            let Ok(RootBuild::More { builder, bytes }) = builder.append(&batch, room_bytes) else {
                panic!("a room of {room_bytes} B ends no batch here")
            };
            assert_eq!((bytes, builder.cursor().item()), (room_bytes, 1));
            builder
        };
        let unbuilt = first(RootFrameBuffer::reserve().unwrap()).append(&other, F).unwrap_err();
        assert_eq!(unbuilt.why, PastFrame::NotAsFixed, "A MOVED LIST WAS BUILT ON");
        // The control: the same batch ends the frame, in the buffer handed back.
        let Ok(RootBuild::Whole { frame, .. }) = first(unbuilt.buffer).append(&batch, F) else {
            panic!("the batch the content was fixed with is its frame")
        };
        assert_eq!(frame.seal().bytes(), sealed(AT, &[edits]).bytes());
    }
}

/// A build is held to the content it was begun with: another batch, a batch
/// that moved between two slices, or one past the content stops it, and a
/// frame short of its count has no seal.
#[test]
fn a_build_takes_the_batches_its_content_was_fixed_with() {
    let segment = |upto| RootEdit::Segment { upto: Lsn::from_u64(upto) };
    let (one, two, three) = ([segment(1)], [segment(1), segment(2)], [segment(1); 3]);
    fn batch<'a>(edits: &'a [RootEdit<'a>]) -> RootBatch<'a> {
        RootBatch::new(edits).unwrap()
    }
    let begun = |content: &RootContent| {
        RootFrameBuffer::reserve().unwrap().begin(AT, RootEpoch(7), content)
    };
    let why = |build: Result<RootBuild, RootUnbuilt>| build.err().map(|unbuilt| unbuilt.why);
    let mut content = RootContent::of(&batch(&one));
    content.join(&batch(&two)).unwrap();
    // More edits than the content holds, at once or behind its first batch.
    assert_eq!(
        why(begun(&RootContent::of(&batch(&one))).append(&batch(&two), F)),
        Some(PastFrame::NotAsFixed)
    );
    let RootBuild::Joined { builder, bytes: 13 } = begun(&content).append(&batch(&one), F).unwrap()
    else {
        panic!("the content holds two edits more")
    };
    assert_eq!(builder.cursor(), RootCursor::START, "between two batches");
    assert_eq!(why(builder.append(&batch(&three), F)), Some(PastFrame::NotAsFixed));
    // Fewer: the content's count is not in, and only a whole frame seals.
    let RootBuild::Joined { builder, .. } = begun(&content).append(&batch(&one), F).unwrap() else {
        panic!("the content holds two edits more")
    };
    assert!(matches!(builder.append(&batch(&one), F), Ok(RootBuild::Joined { .. })));
    // An `own` where the content holds other edits.
    let own = [RootEdit::Own {
        epoch: RootEpoch(7),
        nonce: [1; 16],
        format: 4,
        key_hash: KeyHashId::from_u64(0),
    }];
    assert_eq!(why(begun(&content).append(&batch(&own), F)), Some(PastFrame::OwnNotAlone));
    // A batch that moved between two slices: other edits, or other bytes.
    let (files, fewer) = (tier_files(8), tier_files(7));
    let (listed, other) = (drop_of_files(&files), drop_of_files(&fewer));
    let content = RootContent::of(&batch(&listed));
    let RootBuild::More { builder, bytes: 34 } =
        begun(&content).append(&batch(&listed), 40).unwrap()
    else {
        panic!("a room of 40 holds the head, the count and one item")
    };
    assert_eq!((builder.cursor().edit(), builder.cursor().item()), (0, 1));
    assert_eq!(why(builder.append(&batch(&other), F)), Some(PastFrame::NotAsFixed));
    // The content's count with other bytes, from the first slice: a list one
    // item short ends the frame short of its length, and one item over
    // passes it.
    let more = tier_files(9);
    for files in [&fewer, &more] {
        let edits = drop_of_files(files);
        let build = begun(&content).append(&batch(&edits), F);
        assert_eq!(why(build), Some(PastFrame::NotAsFixed), "{} FILES WERE BUILT", files.len());
    }
    // The content's bytes in more edits than its count: a drop of 3 files and
    // four segments are 52 B each.
    let (listed, four) = (drop_of_files(&files[..3]), [segment(1); 4]);
    assert_eq!(batch(&listed).frame_bytes(), batch(&four).frame_bytes());
    let build = begun(&RootContent::of(&batch(&listed))).append(&batch(&four), F);
    assert_eq!(why(build), Some(PastFrame::NotAsFixed), "FOUR EDITS UNDER A COUNT OF ONE");
    // A batch cut between two edits, then handed with one fewer or one more.
    let content = RootContent::of(&batch(&three));
    for edits in [&four[..2], &four[..]] {
        let RootBuild::More { builder, bytes: 13 } =
            begun(&content).append(&batch(&three), 25).unwrap()
        else {
            panic!("a room of 25 holds one segment")
        };
        let build = builder.append(&batch(edits), F);
        assert_eq!(why(build), Some(PastFrame::NotAsFixed), "{} EDITS WERE BUILT ON", edits.len());
    }
    // A list past the list's row, and a frame past the byte row, are no batch.
    let past = tier_files(ROOT_LIST_ITEMS_MAX + 1);
    assert_eq!(ObjectList::new(&past).unwrap_err(), ListRefused::PastBound { count: past.len() });
    let (most, one_more) = (&past[..ROOT_LIST_ITEMS_MAX as usize], &past[..1]);
    let ckpt = [RootEdit::Ckpt {
        section: SectionId(1),
        start: Lsn::from_u64(9),
        floor_unix_ms: 0,
        adds: ObjectList::new(most).unwrap(),
        drops: ObjectList::new(one_more).unwrap(),
    }];
    let bytes = u64::from(F) - 8 + 12 + 9;
    assert_eq!(RootBatch::new(&ckpt).unwrap_err(), PastFrame::Bytes { bytes });
}

#[test]
fn a_lease_reads_the_same_frame_at_each_read() {
    let files = tier_files(3);
    let edits = [RootEdit::Ckpt {
        section: SectionId(4),
        start: Lsn::from_u64(77),
        floor_unix_ms: 5,
        adds: ObjectList::new(&files).unwrap(),
        drops: ObjectList::EMPTY,
    }];
    let lease = sealed(AT, &[&edits]);
    let first = lease.bytes().to_vec();
    assert_eq!(lease.bytes(), first, "a resend's bytes are the first send's");
    assert_eq!((lease.at(), lease.epoch(), lease.count()), (AT, RootEpoch(7), 1));
    let FrameRead::Whole(read) = read_frame(&first, lease.at()) else { panic!("whole") };
    assert_eq!(lease.frame(), read, "the landing's frame is the one a reader reads");
    assert_eq!(read.durable(), AT, "durable is the offset the frame is written at");
    assert!(format!("{lease:?}").len() < 200, "a lease prints no byte of its buffer");
    assert_eq!(read.length_bytes() as usize, first.len());
}

fn lsn() -> impl Strategy<Value = Lsn> {
    any::<u64>().prop_map(Lsn::from_u64)
}

fn objects() -> impl Strategy<Value = Vec<ObjectRef>> {
    prop::collection::btree_set((1u8..=4, any::<u64>()), 0..6).prop_map(|set| {
        set.into_iter()
            .filter_map(|(kind, name)| {
                Some(ObjectRef {
                    kind: ObjectKind::from_code(kind)?,
                    name: ObjectName::from_u64(name),
                })
            })
            .collect()
    })
}

/// An edit's scalars and its lists' backing; `own` is drawn apart.
#[derive(Clone, Debug)]
struct Drawn {
    tag: u8,
    a: u64,
    b: u64,
    c: u64,
    d: u32,
    e: u32,
    adds: Vec<ObjectRef>,
    drops: Vec<ObjectRef>,
    sections: Vec<SectionId>,
}

fn drawn() -> impl Strategy<Value = Drawn> {
    let scalars = (2u8..=16, any::<u64>(), any::<u64>(), any::<u64>(), any::<u32>(), any::<u32>());
    let sections = prop::collection::btree_set(any::<u64>(), 0..6);
    (scalars, objects(), objects(), sections).prop_map(|((tag, a, b, c, d, e), adds, drops, s)| {
        Drawn { tag, a, b, c, d, e, adds, drops, sections: s.into_iter().map(SectionId).collect() }
    })
}

fn stated(drawn: &Drawn) -> RootEdit<'_> {
    let Drawn { a, b, c, d, e, .. } = *drawn;
    let (epoch, section) = (RootEpoch(d), SectionId(a));
    match drawn.tag {
        2 => RootEdit::Counted { epoch, end: Lsn::from_u64(a) },
        3 => {
            RootEdit::Create { section, start: Lsn::from_u64(b), namespace: NsId(d), partition: e }
        }
        4 => RootEdit::Ckpt {
            section,
            start: Lsn::from_u64(b),
            floor_unix_ms: c,
            adds: ObjectList::new(&drawn.adds).unwrap(),
            drops: ObjectList::new(&drawn.drops).unwrap(),
        },
        5 => RootEdit::Fork {
            from: section,
            to: SectionId(b),
            cut: Lsn::from_u64(c),
            namespace: NsId(d),
            partition: e,
        },
        6 => RootEdit::Lease {
            id: a,
            class: LeaseClass::from_code((d % 3) as u8 + 1).unwrap(),
            cut: Lsn::from_u64(b),
            sections: SectionList::new(&drawn.sections).unwrap(),
        },
        7 => RootEdit::Release { id: a },
        8 => RootEdit::Expire { id: a },
        9 => RootEdit::Drop {
            section,
            end: Lsn::from_u64(b),
            drops: ObjectList::new(&drawn.drops).unwrap(),
        },
        10 => RootEdit::Hold { id: a, from: Lsn::from_u64(b) },
        11 => RootEdit::Unhold { id: a },
        12 => RootEdit::Reserve {
            epoch,
            upto: ObjectName::from_u64(a),
            at: Lsn::from_u64(b),
            low: ObjectName::from_u64(c),
        },
        13 => RootEdit::Swept { epoch },
        14 => RootEdit::Segment { upto: Lsn::from_u64(a) },
        15 => RootEdit::Yield { epoch },
        _ => RootEdit::Retire,
    }
}

proptest! {
    /// A batch has one encoding, and a frame decodes to the batch that made it.
    #[test]
    fn an_encoded_batch_decodes_to_itself(
        batch in prop::collection::vec(drawn(), 1..40),
        at in any::<u64>(),
    ) {
        let edits: Vec<RootEdit<'_>> = batch.iter().map(stated).collect();
        let frame_bytes = RootBatch::new(&edits).unwrap().frame_bytes();
        let lease = sealed(at, &[&edits]);
        prop_assert_eq!(lease.bytes().len(), frame_bytes as usize);
        let FrameRead::Whole(frame) = read_frame(lease.bytes(), at) else {
            return Err(TestCaseError::fail(format!("{:?}", read_frame(lease.bytes(), at))));
        };
        let read: Vec<RootEdit<'_>> = frame.edits().collect();
        prop_assert_eq!(&read, &edits);
        let again = sealed(at, &[&read]);
        prop_assert_eq!(again.bytes(), lease.bytes());
    }

    /// Bytes behind a true checksum: every answer is a frame, a failed frame
    /// or a named error, and a whole frame re-encodes to its own bytes.
    #[test]
    fn a_damaged_frame_never_reads_as_another_batch(
        batch in prop::collection::vec(drawn(), 1..8),
        damage in prop::collection::vec((any::<prop::sample::Index>(), any::<u8>()), 1..4),
        own in (any::<u32>(), lsn()),
    ) {
        let mut edits: Vec<RootEdit<'_>> = batch.iter().map(stated).collect();
        if own.0 % 8 == 0 {
            let key_hash = KeyHashId::from_u64(own.1.to_u64());
            let epoch = RootEpoch(own.0);
            edits = vec![RootEdit::Own { epoch, nonce: [3; 16], format: 4, key_hash }];
        }
        let mut body = sealed(AT, &[&edits]).bytes()[24..].to_vec();
        for (index, byte) in damage {
            let at = index.index(body.len());
            body[at] = byte;
        }
        let count = u32::from_le_bytes(body[..4].try_into().unwrap());
        let damaged = frame(AT, count, &body[4..]);
        if let FrameRead::Whole(frame) = read_frame(&damaged, AT) {
            let read: Vec<RootEdit<'_>> = frame.edits().collect();
            let again = sealed(AT, &[&read]);
            prop_assert_eq!(again.bytes(), &damaged[..]);
        }
    }
}
