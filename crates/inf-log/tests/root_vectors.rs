//! The root frame's known answers: byte strings composed from the format's
//! table, field by field, and not by the encoder. The encoder must write
//! each whole frame and the reader must answer each string. The test shares
//! the format's consts with the codec and nothing else, so it is evidence of
//! the bytes, where a round trip is only the codec's consistency.
//!
//! Canary `--cfg inf_canary_root_frame_len`: the encoder counts `len` from
//! `crc`, four bytes more, and `root_frame_vectors` reads another string.
//! Canary `--cfg inf_canary_root_list_descending`: the reader accepts a list
//! in any order, and `a_whole_frame_re_encodes_to_its_own_bytes` meets a
//! frame its encoder cannot write, on the seed kept for it (`unsorted`).
#![allow(
    clippy::disallowed_methods,
    reason = "test target: reads the committed fuzz seeds beside the vectors"
)]

use inf_foundation::KeyHashId;
use inf_log::limits::{ROOT_BUILD_UNIT_BYTES_MAX, ROOT_FRAME_BYTES_MAX as F};
use inf_log::root::{
    BoundRow, FailedFrame, FrameRead, LeaseClass, ListRefused, ObjectKind, ObjectList, ObjectName,
    ObjectRef, RootBatch, RootBuild, RootContent, RootDecodeError, RootEdit, RootEpoch, RootFold,
    RootFrameBuffer, SectionId, SectionList, read_frame,
};
use inf_log::{Lsn, NsId, SegmentId};

/// (name, the frame's offset, its bytes as hex).
type Vector = (&'static str, u64, &'static str);

const WHOLE: &[Vector] = &[
    (
        "own",
        0,
        concat!(
            "49524631350000007e17bb7d01000000000000000000000001000000012000000001000000000102",
            "030405060708090a0b0c0d0e0f040000008877665544332211",
        ),
    ),
    (
        "counted",
        4096,
        concat!(
            "495246312100000063479fe207000000001000000000000001000000020c00000006000000400000",
            "0002000000",
        ),
    ),
    (
        "create",
        4096,
        concat!(
            "495246312d0000002fe76ebe07000000001000000000000001000000031800000005000000000000",
            "0041000000020000001100000000000000",
        ),
    ),
    (
        "ckpt",
        4096,
        concat!(
            "4952463150000000d5474efb07000000001000000000000001000000043b00000005000000000000",
            "0000000000030000000068e5cf8b0100000200000001010000000700000003020000000700000001",
            "000000010900000006000000",
        ),
    ),
    (
        "fork",
        4096,
        concat!(
            "4952463135000000a187794907000000001000000000000001000000052000000005000000000000",
            "00060000000000000010000000030000001100000000000000",
        ),
    ),
    (
        "lease",
        4096,
        concat!(
            "495246313a0000000a0bd75907000000001000000000000001000000062500000009000000000000",
            "000210000000030000000200000005000000000000000600000000000000",
        ),
    ),
    (
        "lease-release",
        4096,
        concat!(
            "495246311d000000b291314a07000000001000000000000001000000070800000009000000000000",
            "00",
        ),
    ),
    (
        "lease-expire",
        4096,
        concat!(
            "495246311d000000508d725b07000000001000000000000001000000080800000009000000000000",
            "00",
        ),
    ),
    (
        "drop",
        4096,
        concat!(
            "4952463132000000e3b22dd507000000001000000000000001000000091d00000005000000000000",
            "00200000000300000001000000030300000007000000",
        ),
    ),
    (
        "hold",
        4096,
        concat!(
            "49524631250000009c044a50070000000010000000000000010000000a1000000003000000000000",
            "002100000003000000",
        ),
    ),
    (
        "unhold",
        4096,
        concat!(
            "495246311d0000006b3b47da070000000010000000000000010000000b0800000003000000000000",
            "00",
        ),
    ),
    (
        "reserve",
        4096,
        concat!(
            "495246313100000032c59f30070000000010000000000000010000000c1c00000007000000001000",
            "000700000022000000030000000100000007000000",
        ),
    ),
    ("swept", 4096, "495246311900000006633cea070000000010000000000000010000000d0400000006000000"),
    (
        "segment",
        4096,
        concat!(
            "495246311d0000000054bb89070000000010000000000000010000000e0800000000000000040000",
            "00",
        ),
    ),
    ("yield", 4096, "4952463119000000df13e8da070000000010000000000000010000000f0400000007000000"),
    ("retire", 4096, "4952463115000000368e5780070000000010000000000000010000001000000000"),
    (
        "open-batch",
        4096,
        concat!(
            "495246313e000000f3cb54dc07000000001000000000000002000000020c00000006000000400000",
            "00020000000318000000050000000000000041000000020000001100000000000000",
        ),
    ),
];

/// A root of nine frames and two lives, so a seed holds edits that land one
/// behind another: a birth, two sections, two segments' names, two commits, a
/// leave, and an open's batch that ends one section and makes another.
const ROOT: Vector = (
    "root",
    0,
    concat!(
        "49524631350000007e17bb7d01000000000000000000000001000000012000000001000000000102",
        "030405060708090a0b0c0d0e0f040000008877665544332211495246315b00000092994e30010000",
        "00410000000000000003000000020c00000000000000000000000000000003180000000000000000",
        "00000000000000000000001100000000000000031800000001000000000000000000000000000000",
        "1200000000000000495246311d000000c789de6c01000000a800000000000000010000000e080000",
        "0000000000010000004952463175000000a6d497d401000000d10000000000000002000000043200",
        "0000000000000000000040000000000000000068e5cf8b0100000200000001000000000100000003",
        "0100000001000000000000000429000000010000000000000040000000000000000068e5cf8b0100",
        "000100000001000000000100000000000000495246311d00000068df825101000000520100000000",
        "0000010000000e080000000000000002000000495246315000000047425094010000007b01000000",
        "00000001000000043b00000000000000000000001000000001000000f469e5cf8b01000001000000",
        "0102000000010000000200000001000000000100000003010000000100000049524631190000003b",
        "20339101000000d701000000000000010000000f0400000001000000495246313500000032e02581",
        "02000000fc0100000000000001000000012000000002000000000102030405060708090a0b0c0d0e",
        "0f04000000887766554433221149524631600000004f3acb07020000003d02000000000000030000",
        "00020c000000010000008000000001000000091d0000000100000000000000800000000100000001",
        "00000003030000000100000003180000000200000000000000800000000100000012000000000000",
        "00",
    ),
);

const FAILED: &[Vector] = &[
    ("short-header", 4096, "495246311d0000000054bb89070000000010000000000000010000"),
    (
        "no-magic",
        4096,
        concat!(
            "495253311d0000000054bb89070000000010000000000000010000000e0800000000000000040000",
            "00",
        ),
    ),
    ("len-below", 4096, "495246310f0000009beb1cca07000000001000000000000000000000"),
    (
        "len-past-end",
        4096,
        "495246311d0000000054bb89070000000010000000000000010000000e0800000000000000040000",
    ),
    (
        "crc",
        4096,
        concat!(
            "495246311d0000000054bb89070000000010000000000000010000000e0801000000000000040000",
            "00",
        ),
    ),
];

const REFUSED: &[Vector] = &[
    (
        "durable-ahead",
        4096,
        concat!(
            "495246311d0000009d9f8fa7070000000110000000000000010000000e0800000000000000040000",
            "00",
        ),
    ),
    ("empty-frame", 4096, "49524631100000009beb1cca07000000001000000000000000000000"),
    ("past-bound-edits", 4096, "4952463110000000a93cfb6707000000001000000000000001100000"),
    (
        "past-bound-list",
        4096,
        concat!(
            "4952463129000000e1439ebb07000000001000000000000001000000091400000005000000000000",
            "0020000000030000006c1c0700",
        ),
    ),
    (
        "overrun",
        4096,
        concat!(
            "495246311d000000e1309669070000000010000000000000020000000e0800000000000000040000",
            "00",
        ),
    ),
    ("bad-tag", 4096, "49524631150000009ae146b8070000000010000000000000010000001100000000"),
    (
        "body-len",
        4096,
        concat!(
            "495246311e00000060d02662070000000010000000000000010000000e0900000000000000040000",
            "0000",
        ),
    ),
    (
        "bad-kind",
        4096,
        concat!(
            "4952463132000000b1aa73e607000000001000000000000001000000091d00000005000000000000",
            "00200000000300000001000000050300000007000000",
        ),
    ),
    (
        "bad-class",
        4096,
        concat!(
            "495246312a000000369a8f9e07000000001000000000000001000000061500000009000000000000",
            "0004100000000300000000000000",
        ),
    ),
    (
        "unsorted",
        4096,
        concat!(
            "495246313b000000493e4fdd07000000001000000000000001000000092600000005000000000000",
            "00200000000300000002000000030300000007000000030200000007000000",
        ),
    ),
    (
        "trailing",
        4096,
        concat!(
            "495246311e00000005e8f452070000000010000000000000010000000e0800000000000000040000",
            "0000",
        ),
    ),
    (
        "own-not-alone",
        0,
        concat!(
            "495246313a0000008f8904bb01000000000000000000000002000000012000000001000000000102",
            "030405060708090a0b0c0d0e0f0400000088776655443322111000000000",
        ),
    ),
];

fn bytes(hex: &str) -> Vec<u8> {
    assert_eq!(hex.len() % 2, 0, "whole bytes");
    (0..hex.len()).step_by(2).map(|at| u8::from_str_radix(&hex[at..at + 2], 16).unwrap()).collect()
}

const fn object(kind: ObjectKind, epoch: u64, counter: u64) -> ObjectRef {
    ObjectRef { kind, name: ObjectName::from_u64((epoch << 32) | counter) }
}

fn position(segment: u32, offset: u32) -> Lsn {
    Lsn::new(SegmentId(segment), offset)
}

const CKPT_ADDS: &[ObjectRef] =
    &[object(ObjectKind::Image, 7, 1), object(ObjectKind::TierFile, 7, 2)];
const CKPT_DROPS: &[ObjectRef] = &[object(ObjectKind::Image, 6, 9)];
const DROP_DROPS: &[ObjectRef] = &[object(ObjectKind::TierFile, 7, 3)];
const LEASE_SECTIONS: &[SectionId] = &[SectionId(5), SectionId(6)];

/// The edits each whole vector states, written from the same table.
fn stated(name: &str) -> Vec<RootEdit<'static>> {
    let own = RootEdit::Own {
        epoch: RootEpoch(1),
        nonce: [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
        format: 4,
        key_hash: KeyHashId::from_u64(0x1122_3344_5566_7788),
    };
    let counted = RootEdit::Counted { epoch: RootEpoch(6), end: position(2, 0x40) };
    let create = RootEdit::Create {
        section: SectionId(5),
        start: position(2, 0x41),
        namespace: NsId(17),
        partition: 0,
    };
    match name {
        "own" => vec![own],
        "counted" => vec![counted],
        "create" => vec![create],
        "ckpt" => vec![RootEdit::Ckpt {
            section: SectionId(5),
            start: position(3, 0),
            floor_unix_ms: 1_700_000_000_000,
            adds: ObjectList::new(CKPT_ADDS).unwrap(),
            drops: ObjectList::new(CKPT_DROPS).unwrap(),
        }],
        "fork" => vec![RootEdit::Fork {
            from: SectionId(5),
            to: SectionId(6),
            cut: position(3, 0x10),
            namespace: NsId(17),
            partition: 0,
        }],
        "lease" => vec![RootEdit::Lease {
            id: 9,
            class: LeaseClass::Copier,
            cut: position(3, 0x10),
            sections: SectionList::new(LEASE_SECTIONS).unwrap(),
        }],
        "lease-release" => vec![RootEdit::Release { id: 9 }],
        "lease-expire" => vec![RootEdit::Expire { id: 9 }],
        "drop" => vec![RootEdit::Drop {
            section: SectionId(5),
            end: position(3, 0x20),
            drops: ObjectList::new(DROP_DROPS).unwrap(),
        }],
        "hold" => vec![RootEdit::Hold { id: 3, from: position(3, 0x21) }],
        "unhold" => vec![RootEdit::Unhold { id: 3 }],
        "reserve" => vec![RootEdit::Reserve {
            epoch: RootEpoch(7),
            upto: ObjectName::new(RootEpoch(7), 4096),
            at: position(3, 0x22),
            low: ObjectName::new(RootEpoch(7), 1),
        }],
        "swept" => vec![RootEdit::Swept { epoch: RootEpoch(6) }],
        "segment" => vec![RootEdit::Segment { upto: position(4, 0) }],
        "yield" => vec![RootEdit::Yield { epoch: RootEpoch(7) }],
        "retire" => vec![RootEdit::Retire],
        "open-batch" => vec![counted, create],
        other => panic!("no edits stated for the vector {other}"),
    }
}

/// The answer each string that is no whole frame must read.
fn answer(name: &str) -> FrameRead<'static> {
    let failed = FrameRead::Failed;
    let refused = FrameRead::Err;
    match name {
        "short-header" => failed(FailedFrame::ShortHeader { remaining_bytes: 27 }),
        "no-magic" => failed(FailedFrame::NoMagic { found: *b"IRS1" }),
        "len-below" => failed(FailedFrame::Len { len: 15 }),
        "len-past-end" => failed(FailedFrame::LenPastEnd { len: 29, remaining_bytes: 40 }),
        "crc" => failed(FailedFrame::Crc { stated: 0x89bb_5400, computed: 0x1eca_a3c1 }),
        "durable-ahead" => refused(RootDecodeError::DurableAhead { at: 4096, durable: 4097 }),
        "empty-frame" => refused(RootDecodeError::EmptyFrame),
        "past-bound-edits" => {
            refused(RootDecodeError::PastBound { row: BoundRow::Edits, count: 4097 })
        }
        "past-bound-list" => {
            refused(RootDecodeError::PastBound { row: BoundRow::ListItems, count: 466_028 })
        }
        "overrun" => refused(RootDecodeError::Overrun { edit: 1 }),
        "bad-tag" => refused(RootDecodeError::BadTag { edit: 0, tag: 17 }),
        "body-len" => refused(RootDecodeError::BodyLen { edit: 0, tag: 14, body_len: 9 }),
        "bad-kind" => refused(RootDecodeError::BadKind { edit: 0, kind: 5 }),
        "bad-class" => refused(RootDecodeError::BadClass { edit: 0, class: 4 }),
        "unsorted" => refused(RootDecodeError::Unsorted { edit: 0 }),
        "trailing" => refused(RootDecodeError::Trailing { extra_bytes: 1 }),
        "own-not-alone" => refused(RootDecodeError::OwnNotAlone),
        other => panic!("no answer stated for the vector {other}"),
    }
}

/// The frame the encoder writes for `edits` at `at` under `epoch`: the same
/// bytes whole, with its first slice cut at each byte, and at each room from
/// the least that holds every unit.
fn encoded(at: u64, epoch: RootEpoch, edits: &[RootEdit<'_>]) -> Vec<u8> {
    let batch = RootBatch::new(edits).expect("the vector's edits are a batch");
    let content = RootContent::of(&batch);
    let build = |buffer: RootFrameBuffer, first_bytes: u32, room_bytes: u32| {
        let (mut builder, mut room) = (buffer.begin(at, epoch, &content), first_bytes);
        loop {
            match builder.append(&batch, room).expect("the batch the content holds") {
                RootBuild::More { builder: open, bytes } => {
                    assert!(bytes <= room, "a slice is inside its room");
                    (builder, room) = (open, room_bytes);
                }
                RootBuild::Joined { .. } => panic!("the content holds one batch"),
                RootBuild::Whole { frame, bytes } => {
                    assert!(bytes <= room, "a slice is inside its room");
                    return frame.seal();
                }
            }
        }
    };
    let lease = build(RootFrameBuffer::reserve().expect("one buffer"), F, F);
    assert_eq!((lease.at(), lease.bytes().len() as u32), (at, content.frame_bytes()));
    let whole = lease.bytes().to_vec();
    let mut buffer = lease.release();
    for first_bytes in 0..=content.frame_bytes() {
        let lease = build(buffer, first_bytes, F);
        assert_eq!(lease.bytes(), whole, "A SLICE CUT AT {first_bytes} B WRITES ANOTHER FRAME");
        buffer = lease.release();
    }
    for room_bytes in ROOT_BUILD_UNIT_BYTES_MAX..=ROOT_BUILD_UNIT_BYTES_MAX + 18 {
        let lease = build(buffer, room_bytes, room_bytes);
        assert_eq!(lease.bytes(), whole, "SLICES OF {room_bytes} B WRITE ANOTHER FRAME");
        buffer = lease.release();
    }
    whole
}

#[test]
fn root_frame_vectors() {
    for &(name, at, hex) in WHOLE {
        let vector = bytes(hex);
        let edits = stated(name);
        let FrameRead::Whole(frame) = read_frame(&vector, at) else {
            panic!(
                "{name}: the reader answers the vector whole, got {:?}",
                read_frame(&vector, at)
            );
        };
        assert_eq!(frame.edits().collect::<Vec<_>>(), edits, "{name}: the edits the bytes state");
        assert_eq!(frame.durable(), at, "{name}");
        assert_eq!(u64::from(frame.length_bytes()), vector.len() as u64, "{name}");
        assert_eq!(
            encoded(at, frame.epoch(), &edits),
            vector,
            "{name}: THE ENCODER WRITES ANOTHER STRING THAN THE TABLE HOLDS"
        );
    }
    for &(name, at, hex) in FAILED.iter().chain(REFUSED) {
        assert_eq!(read_frame(&bytes(hex), at), answer(name), "{name}");
    }
}

#[test]
fn the_vectors_hold_one_a_tag_one_a_failed_frame_and_one_a_named_error() {
    let tags: Vec<u8> = WHOLE.iter().take(16).map(|(name, _, _)| stated(name)[0].tag()).collect();
    assert_eq!(tags, (1..=16).collect::<Vec<u8>>());
    assert_eq!(FAILED.len(), 5);
    // Eleven variants; `PastBound` has a vector a row.
    assert_eq!(REFUSED.len(), 12);
}

/// The seeds of the fuzz target `root_decode` are these strings, a file a
/// vector, so the corpus is seeded from the known answers and no other copy
/// of them drifts.
#[test]
fn the_fuzz_seeds_are_the_vectors() {
    let seeds = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/corpora/root_decode");
    let vectors = WHOLE.iter().chain([&ROOT]).chain(FAILED).chain(REFUSED);
    for &(name, _, hex) in vectors.clone() {
        let seed = std::fs::read(seeds.join(name)).unwrap_or_else(|e| panic!("seed {name}: {e}"));
        assert_eq!(seed, bytes(hex), "seed {name} is its vector");
    }
    let listed = std::fs::read_dir(&seeds).expect("the seed directory").count();
    assert_eq!(listed, vectors.count(), "a seed a vector and no other file");
}

/// The root's frames read whole one behind another, and the fold holds the
/// facts their bytes state.
#[test]
fn the_root_s_frames_fold_to_what_their_bytes_state() {
    let root = bytes(ROOT.2);
    let (mut fold, mut at, mut frames) = (RootFold::new(), 0usize, 0);
    while at < root.len() {
        let FrameRead::Whole(frame) = read_frame(&root[at..], at as u64) else {
            panic!("frame {frames}: {:?}", read_frame(&root[at..], at as u64));
        };
        assert_eq!(fold.apply(&frame), Ok(()), "frame {frames}");
        at += frame.length_bytes() as usize;
        frames += 1;
    }
    assert_eq!((frames, fold.edits_landed()), (9, 14));
    assert_eq!(fold.epoch(), RootEpoch(2));
    assert_eq!(fold.segments_upto(), position(2, 0));
    let sections: Vec<_> = fold
        .sections()
        .map(|(id, section)| {
            (id.0, section.namespace().0, section.start(), section.floor_unix_ms())
        })
        .collect();
    assert_eq!(
        sections,
        [(0, 17, position(1, 0x10), 1_700_000_000_500), (2, 18, position(1, 0x80), 0)]
    );
    let image = |counter| object(ObjectKind::Image, 1, counter);
    let file = |counter| object(ObjectKind::TierFile, 1, counter);
    let named: Vec<_> = fold.sections().flat_map(|(_, section)| section.objects()).collect();
    assert_eq!(named, [image(2)]);
    assert_eq!(fold.dropped().collect::<Vec<_>>(), [image(0), file(1), file(3)]);
    let rows: Vec<_> = fold.counted().iter().map(|row| (row.epoch.0, row.end)).collect();
    assert_eq!(rows, [(0, position(0, 0)), (1, position(1, 0x80))]);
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
fn restated<'a>(edit: &RootEdit<'_>, items: &'a Items) -> Result<RootEdit<'a>, ListRefused> {
    Ok(match *edit {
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
        RootEdit::Own { epoch, nonce, format, key_hash } => {
            RootEdit::Own { epoch, nonce, format, key_hash }
        }
        RootEdit::Counted { epoch, end } => RootEdit::Counted { epoch, end },
        RootEdit::Create { section, start, namespace, partition } => {
            RootEdit::Create { section, start, namespace, partition }
        }
        RootEdit::Fork { from, to, cut, namespace, partition } => {
            RootEdit::Fork { from, to, cut, namespace, partition }
        }
        RootEdit::Release { id } => RootEdit::Release { id },
        RootEdit::Expire { id } => RootEdit::Expire { id },
        RootEdit::Hold { id, from } => RootEdit::Hold { id, from },
        RootEdit::Unhold { id } => RootEdit::Unhold { id },
        RootEdit::Reserve { epoch, upto, at, low } => RootEdit::Reserve { epoch, upto, at, low },
        RootEdit::Swept { epoch } => RootEdit::Swept { epoch },
        RootEdit::Segment { upto } => RootEdit::Segment { upto },
        RootEdit::Yield { epoch } => RootEdit::Yield { epoch },
        RootEdit::Retire => RootEdit::Retire,
    })
}

/// The fuzz target's own oracle, on its seeds: a string the reader answers
/// whole is one a sender's edits encode to. The edits are stated again from
/// their items, never from the frame's bytes.
#[test]
fn a_whole_frame_re_encodes_to_its_own_bytes() {
    let mut whole = 0;
    for &(name, at, hex) in WHOLE.iter().chain(FAILED).chain(REFUSED) {
        let vector = bytes(hex);
        let FrameRead::Whole(frame) = read_frame(&vector, at) else { continue };
        whole += 1;
        let held: Vec<Items> = frame.edits().map(|edit| items(&edit)).collect();
        let edits: Result<Vec<RootEdit<'_>>, ListRefused> =
            frame.edits().zip(&held).map(|(edit, items)| restated(&edit, items)).collect();
        let again = edits.map(|edits| encoded(frame.durable(), frame.epoch(), &edits));
        assert_eq!(
            again.as_deref(),
            Ok(&vector[..]),
            "{name}: A WHOLE FRAME RE-ENCODES TO OTHER BYTES, OR TO NONE"
        );
    }
    assert!(whole >= WHOLE.len(), "VACUOUS: no whole vector was read");
}
