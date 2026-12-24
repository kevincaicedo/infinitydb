//! The root's fold against a reference written from the contract: plain
//! integers and vectors, no function of the fold's. The reference is given
//! the drawn edits, the fold the frames the encoder writes for them, and
//! after every frame the verdict and each fact are compared.

use std::cell::Cell;

use inf_foundation::KeyHashId;
use inf_log::limits::ROOT_FRAME_BYTES_MAX;
use inf_log::root::{
    CellImage, FrameRead, LeaseClass, ObjectKind, ObjectList, ObjectName, ObjectRef, OutOfPlace,
    RootBatch, RootBuild, RootContent, RootDecodeError, RootEdit, RootEpoch, RootFold,
    RootFrameBuffer, SectionId, SectionList, TwoImages, read_frame,
};
use inf_log::{Lsn, NsId};
use proptest::prelude::*;

type Object = (u8, u64);

/// A drawn edit, in the reference's own terms.
#[derive(Clone, Debug)]
enum Drawn {
    Counted {
        epoch: u32,
        end: u64,
    },
    Create {
        section: u64,
        start: u64,
        namespace: u32,
        partition: u32,
    },
    Ckpt {
        section: u64,
        start: u64,
        floor: u64,
        adds: Vec<Object>,
        drops: Vec<Object>,
    },
    Drop {
        section: u64,
        end: u64,
        drops: Vec<Object>,
    },
    Segment {
        upto: u64,
    },
    Yield {
        epoch: u32,
    },
    /// A kind this build decodes and does not fold, by its tag.
    Unfolded {
        tag: u8,
    },
}

#[derive(Clone, Debug, PartialEq)]
struct Section {
    id: u64,
    namespace: u32,
    partition: u32,
    start: u64,
    floor: u64,
    objects: Vec<Object>,
}

/// The contract's facts: the owner, the root's end, the mark, the live
/// sections, the dropped names, the `counted` rows, the named segments.
#[derive(Clone, Debug, Default, PartialEq)]
struct Reference {
    owner: Option<(u32, [u8; 16], u32, u64)>,
    end: u64,
    mark: Option<u64>,
    live: Vec<Section>,
    dropped: Vec<Object>,
    rows: Vec<(u32, u64)>,
    upto: u64,
}

impl Reference {
    fn named(&self, object: Object) -> bool {
        self.live.iter().any(|section| section.objects.contains(&object))
    }

    fn drop_unnamed(&mut self, left: Vec<Object>) {
        for object in left {
            if !self.named(object) && !self.dropped.contains(&object) {
                self.dropped.push(object);
            }
        }
    }

    /// The refusal of `edit` at this place, and `None` where it stands.
    /// `left` are the names the frame's earlier edits dropped.
    fn refusal(&self, edit: &Drawn, left: &[Object]) -> Option<OutOfPlace> {
        // Ahead of a birth the frame's epoch refuses it, and no edit is judged.
        let (owner, ..) = self.owner?;
        let live = |id: u64| self.live.iter().find(|live| live.id == id);
        let at = Lsn::from_u64;
        match edit {
            Drawn::Counted { epoch, end } => {
                let taken = self.rows.iter().any(|row| row.0 >= *epoch || row.1 > *end);
                (taken || epoch + 1 != owner)
                    .then_some(OutOfPlace::CountedOrder { epoch: RootEpoch(*epoch), end: at(*end) })
            }
            Drawn::Create { section, .. } => [self.mark.unwrap_or(0)]
                .into_iter()
                .find(|mark| mark >= section)
                .map(|mark| OutOfPlace::SectionMinted {
                    section: SectionId(*section),
                    mark: SectionId(mark),
                }),
            Drawn::Ckpt { section, adds, .. } => {
                if live(*section).is_none() {
                    return Some(OutOfPlace::SectionNotLive { section: SectionId(*section) });
                }
                let mut sorted = adds.clone();
                sorted.sort();
                let gone =
                    |add: &Object| add.0 != 4 && (self.dropped.contains(add) || left.contains(add));
                sorted
                    .into_iter()
                    .find(gone)
                    .map(|add| OutOfPlace::AddsDropped { object: object(add) })
            }
            Drawn::Drop { section, .. } => live(*section)
                .is_none()
                .then_some(OutOfPlace::SectionNotLive { section: SectionId(*section) }),
            Drawn::Segment { upto } => (*upto <= self.upto)
                .then(|| OutOfPlace::SegmentNamed { upto: at(*upto), named: at(self.upto) }),
            Drawn::Yield { epoch } => {
                (*epoch != owner).then_some(OutOfPlace::YieldEpoch { epoch: RootEpoch(*epoch) })
            }
            Drawn::Unfolded { .. } => None,
        }
    }

    /// The names `edit` drops at this place: its list, and for a `drop`
    /// what its section names.
    fn drops(&self, edit: &Drawn) -> Vec<Object> {
        match edit {
            Drawn::Ckpt { drops, .. } => drops.clone(),
            Drawn::Drop { section, drops, .. } => {
                let named = self.live.iter().filter(|live| live.id == *section);
                named.flat_map(|live| live.objects.clone()).chain(drops.clone()).collect()
            }
            _ => Vec::new(),
        }
    }

    /// The drawn edit moved to a place where it stands, so that a run lands
    /// more than it refuses. One a life has no place for names a segment.
    fn placed(&self, drawn: Drawn) -> Drawn {
        let Some((owner, ..)) = self.owner else { return drawn };
        let pick = |draw: u64| {
            let count = self.live.len() as u64;
            (count > 0).then(|| &self.live[(draw % count) as usize])
        };
        let above = |draw: u64| Drawn::Segment { upto: self.upto + 1 + draw };
        match drawn {
            Drawn::Counted { end, .. } => match self.rows.last() {
                Some((epoch, _)) if epoch + 1 == owner => above(end),
                last => {
                    Drawn::Counted { epoch: owner - 1, end: last.map_or(0, |row| row.1) + end % 3 }
                }
            },
            Drawn::Create { section, start, namespace, partition } => Drawn::Create {
                section: self.mark.map_or(1, |mark| mark + 1) + section % 2,
                start,
                namespace,
                partition,
            },
            Drawn::Ckpt { section, start, floor, adds, drops } => match pick(section) {
                Some(live) => Drawn::Ckpt {
                    section: live.id,
                    start,
                    floor,
                    adds: adds.into_iter().filter(|add| !self.dropped.contains(add)).collect(),
                    drops,
                },
                None => above(start),
            },
            Drawn::Drop { section, end, drops } => match pick(section) {
                Some(live) => Drawn::Drop { section: live.id, end, drops },
                None => above(end),
            },
            Drawn::Segment { upto } => above(upto),
            Drawn::Yield { .. } => Drawn::Yield { epoch: owner },
            Drawn::Unfolded { tag } => Drawn::Unfolded { tag },
        }
    }

    fn land(&mut self, edit: &Drawn) {
        match edit {
            Drawn::Counted { epoch, end } => self.rows.push((*epoch, *end)),
            Drawn::Create { section, start, namespace, partition } => {
                self.mark = Some(*section);
                self.live.push(Section {
                    id: *section,
                    namespace: *namespace,
                    partition: *partition,
                    start: *start,
                    floor: 0,
                    objects: Vec::new(),
                });
            }
            Drawn::Ckpt { section, start, floor, adds, drops } => {
                if let Some(live) = self.live.iter_mut().find(|live| live.id == *section) {
                    let before = live.objects.clone();
                    live.objects.retain(|object| !drops.contains(object));
                    for add in adds {
                        if !live.objects.contains(add) {
                            live.objects.push(*add);
                        }
                    }
                    live.start = *start;
                    live.floor = live.floor.max(*floor);
                    self.drop_unnamed([drops.clone(), before].concat());
                }
            }
            Drawn::Drop { section, drops, .. } => {
                if let Some(at) = self.live.iter().position(|live| live.id == *section) {
                    let gone = self.live.remove(at);
                    self.drop_unnamed([gone.objects, drops.clone()].concat());
                }
            }
            Drawn::Segment { upto } => self.upto = *upto,
            Drawn::Yield { .. } | Drawn::Unfolded { .. } => {}
        }
        self.end += 1;
        // The fold's own step: of the rows, the last whose end is below
        // every live start, and those after it; one row an end.
        if self.rows.len() > 1 {
            let low = self.live.iter().map(|live| live.start).min();
            let below = |end: u64| low.is_none_or(|low| end < low);
            let last = (0..self.rows.len()).rev().find(|at| below(self.rows[*at].1)).unwrap_or(0);
            let kept = self.rows.split_off(last);
            self.rows = (0..kept.len())
                .filter(|at| kept.get(at + 1).is_none_or(|next| next.1 != kept[*at].1))
                .map(|at| kept[at])
                .collect();
        }
    }
}

fn object(drawn: Object) -> ObjectRef {
    ObjectRef { kind: ObjectKind::from_code(drawn.0).unwrap(), name: ObjectName::from_u64(drawn.1) }
}

/// The lists a frame's edits borrow, sorted as the format has them.
fn lists(edits: &[Drawn]) -> Vec<(Vec<ObjectRef>, Vec<ObjectRef>)> {
    let sorted = |drawn: &[Object]| {
        let mut list: Vec<ObjectRef> = drawn.iter().copied().map(object).collect();
        list.sort();
        list
    };
    edits
        .iter()
        .map(|edit| match edit {
            Drawn::Ckpt { adds, drops, .. } => (sorted(adds), sorted(drops)),
            Drawn::Drop { drops, .. } => (Vec::new(), sorted(drops)),
            _ => (Vec::new(), Vec::new()),
        })
        .collect()
}

const PINNED: &[SectionId] = &[SectionId(1)];

fn stated<'a>(edit: &Drawn, lists: &'a (Vec<ObjectRef>, Vec<ObjectRef>)) -> RootEdit<'a> {
    let position = Lsn::from_u64;
    match *edit {
        Drawn::Counted { epoch, end } => {
            RootEdit::Counted { epoch: RootEpoch(epoch), end: position(end) }
        }
        Drawn::Create { section, start, namespace, partition } => RootEdit::Create {
            section: SectionId(section),
            start: position(start),
            namespace: NsId(namespace),
            partition,
        },
        Drawn::Ckpt { section, start, floor, .. } => RootEdit::Ckpt {
            section: SectionId(section),
            start: position(start),
            floor_unix_ms: floor,
            adds: ObjectList::new(&lists.0).unwrap(),
            drops: ObjectList::new(&lists.1).unwrap(),
        },
        Drawn::Drop { section, end, .. } => RootEdit::Drop {
            section: SectionId(section),
            end: position(end),
            drops: ObjectList::new(&lists.1).unwrap(),
        },
        Drawn::Segment { upto } => RootEdit::Segment { upto: position(upto) },
        Drawn::Yield { epoch } => RootEdit::Yield { epoch: RootEpoch(epoch) },
        Drawn::Unfolded { tag } => unfolded(tag),
    }
}

/// The nine kinds this build decodes and does not fold, by tag.
const UNFOLDED: [u8; 9] = [5, 6, 7, 8, 10, 11, 12, 13, 16];

fn unfolded(tag: u8) -> RootEdit<'static> {
    let (epoch, at) = (RootEpoch(1), Lsn::from_u64(2));
    match tag {
        5 => RootEdit::Fork {
            from: SectionId(1),
            to: SectionId(2),
            cut: at,
            namespace: NsId(3),
            partition: 0,
        },
        6 => RootEdit::Lease {
            id: 1,
            class: LeaseClass::Reader,
            cut: at,
            sections: SectionList::new(PINNED).unwrap(),
        },
        7 => RootEdit::Release { id: 1 },
        8 => RootEdit::Expire { id: 1 },
        10 => RootEdit::Hold { id: 1, from: at },
        11 => RootEdit::Unhold { id: 1 },
        12 => RootEdit::Reserve {
            epoch,
            upto: ObjectName::new(epoch, 4_096),
            at,
            low: ObjectName::new(epoch, 0),
        },
        13 => RootEdit::Swept { epoch },
        _ => RootEdit::Retire,
    }
}

fn own(epoch: u32, format: u32) -> RootEdit<'static> {
    RootEdit::Own {
        epoch: RootEpoch(epoch),
        nonce: [epoch as u8; 16],
        format,
        key_hash: KeyHashId::from_u64(u64::from(epoch) << 8),
    }
}

/// Writes `edits` as one frame under `epoch` at `at`, reads it back and
/// applies it. Answers the fold's verdict and the frame's length.
fn apply(fold: &mut RootFold, at: u64, epoch: u32, edits: &[RootEdit<'_>]) -> Verdict {
    // One buffer a test thread, as a cell has one: each lease returns it.
    thread_local! {
        static BUFFER: Cell<Option<RootFrameBuffer>> = const { Cell::new(None) };
    }
    let buffer = BUFFER.take().unwrap_or_else(|| RootFrameBuffer::reserve().unwrap());
    let batch = RootBatch::new(edits).unwrap();
    let builder = buffer.begin(at, RootEpoch(epoch), &RootContent::of(&batch));
    let Ok(RootBuild::Whole { frame, .. }) = builder.append(&batch, ROOT_FRAME_BYTES_MAX) else {
        panic!("a batch alone is its frame, whole in one slice of the byte row")
    };
    let lease = frame.seal();
    let FrameRead::Whole(frame) = read_frame(lease.bytes(), at) else {
        panic!("the encoder's frame reads whole: {:?}", read_frame(lease.bytes(), at));
    };
    // The landing's frame and the open's are one frame to the fold.
    let mut landed = fold.clone();
    let verdict = fold.apply(&frame);
    assert_eq!(landed.apply(&lease.frame()), verdict);
    assert_eq!(&landed, fold, "the sealed frame folds as the frame read back");
    let length = u64::from(frame.length_bytes());
    BUFFER.set(Some(lease.release()));
    (verdict, length)
}

type Verdict = (Result<(), RootDecodeError>, u64);

fn agree(fold: &RootFold, reference: &Reference) {
    let owner = fold.owner().map(|o| (o.epoch.0, o.nonce, o.format, o.key_hash.to_u64()));
    assert_eq!(owner, reference.owner);
    assert_eq!(fold.epoch().0, reference.owner.map_or(0, |owner| owner.0));
    assert_eq!(fold.edits_landed(), reference.end);
    assert_eq!(fold.mark().map(|mark| mark.0), reference.mark);
    let mut live = reference.live.clone();
    live.sort_by_key(|section| section.id);
    let folded: Vec<Section> = fold
        .sections()
        .map(|(id, section)| Section {
            id: id.0,
            namespace: section.namespace().0,
            partition: section.partition(),
            start: section.start().to_u64(),
            floor: section.floor_unix_ms(),
            objects: section.objects().map(|o| (o.kind.code(), o.name.to_u64())).collect(),
        })
        .collect();
    for section in &mut live {
        section.objects.sort();
    }
    assert_eq!(folded, live);
    let mut dropped = reference.dropped.clone();
    dropped.sort();
    let held: Vec<Object> = fold.dropped().map(|o| (o.kind.code(), o.name.to_u64())).collect();
    assert_eq!(held, dropped);
    for name in &dropped {
        assert_eq!(fold.names(object(*name)), reference.named(*name));
    }
    let rows: Vec<(u32, u64)> =
        fold.counted().iter().map(|row| (row.epoch.0, row.end.to_u64())).collect();
    assert_eq!(rows, reference.rows);
    assert_eq!(fold.segments_upto().to_u64(), reference.upto);
    let lowest = reference.live.iter().map(|section| section.start).min();
    assert_eq!(fold.lowest_start().map(Lsn::to_u64), lowest);
}

fn drawn_objects() -> impl Strategy<Value = Vec<Object>> {
    prop::collection::btree_set((1u8..=4, 0u64..24), 0..4).prop_map(|set| set.into_iter().collect())
}

fn drawn_edit() -> impl Strategy<Value = Drawn> {
    let (section, position) = (0u64..6, 0u64..12);
    prop_oneof![
        2 => (0u32..4, position.clone()).prop_map(|(epoch, end)| Drawn::Counted { epoch, end }),
        3 => (section.clone(), position.clone(), 0u32..3, 0u32..2).prop_map(
            |(section, start, namespace, partition)| Drawn::Create {
                section, start, namespace, partition
            }
        ),
        5 => (section.clone(), position.clone(), 0u64..9, drawn_objects(), drawn_objects())
            .prop_map(|(section, start, floor, adds, drops)| Drawn::Ckpt {
                section, start, floor, adds, drops
            }),
        2 => (section, position.clone(), drawn_objects())
            .prop_map(|(section, end, drops)| Drawn::Drop { section, end, drops }),
        1 => position.prop_map(|upto| Drawn::Segment { upto }),
        1 => (0u32..4).prop_map(|epoch| Drawn::Yield { epoch }),
    ]
}

/// A frame as drawn: a batch of edits, an `own`, or one the fold refuses.
#[derive(Clone, Debug)]
enum Frame {
    Placed(Vec<Drawn>),
    Edits(Vec<Drawn>),
    Own,
    OwnOfFormat(u32),
    OwnOfEpoch(u32),
    UnderEpoch(u32, Vec<Drawn>),
    WithUnfolded(Vec<Drawn>, usize, u8),
}

fn drawn_frame() -> impl Strategy<Value = Frame> {
    let edits = || prop::collection::vec(drawn_edit(), 1..6);
    prop_oneof![
        12 => edits().prop_map(Frame::Placed),
        2 => edits().prop_map(Frame::Edits),
        3 => Just(Frame::Own),
        1 => (0u32..7).prop_map(Frame::OwnOfFormat),
        1 => (0u32..6).prop_map(Frame::OwnOfEpoch),
        1 => (0u32..6, edits()).prop_map(|(epoch, edits)| Frame::UnderEpoch(epoch, edits)),
        1 => (edits(), any::<prop::sample::Index>(), prop::sample::select(&UNFOLDED[..]))
            .prop_map(|(edits, at, tag)| {
                let at = at.index(edits.len() + 1);
                Frame::WithUnfolded(edits, at, tag)
            }),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn the_fold_is_the_reference_after_every_frame(
        frames in prop::collection::vec(drawn_frame(), 1..24),
        born in prop::bool::weighted(0.9),
    ) {
        let (mut fold, mut reference, mut at) = (RootFold::new(), Reference::default(), 0u64);
        let birth = born.then_some(Frame::Own);
        for frame in birth.into_iter().chain(frames) {
            let owner = reference.owner.map_or(0, |owner| owner.0);
            // The frame's epoch, its edits, and an `own` it states.
            let (epoch, mut edits, stated_own) = match frame {
                Frame::Placed(drawn) => {
                    let (mut ahead, mut edits) = (reference.clone(), Vec::new());
                    for edit in drawn {
                        let edit = ahead.placed(edit);
                        ahead.land(&edit);
                        edits.push(edit);
                    }
                    (owner, edits, None)
                }
                Frame::Edits(edits) => (owner, edits, None),
                Frame::Own => (owner + 1, Vec::new(), Some((owner + 1, 4))),
                Frame::OwnOfFormat(format) => (owner + 1, Vec::new(), Some((owner + 1, format))),
                Frame::OwnOfEpoch(epoch) => (epoch, Vec::new(), Some((epoch, 4))),
                Frame::UnderEpoch(epoch, edits) => (epoch, edits, None),
                Frame::WithUnfolded(mut edits, place, tag) => {
                    edits.insert(place, Drawn::Unfolded { tag });
                    (owner, edits, None)
                }
            };
            // The reference's verdict, from the contract's refusals.
            let expected = match stated_own {
                Some((stated, _)) if stated != owner + 1 => Err(RootDecodeError::FrameEpoch {
                    found: RootEpoch(stated),
                    expected: RootEpoch(owner + 1),
                }),
                Some((_, format)) if format != 4 => {
                    Err(RootDecodeError::FormatEpoch { found: format })
                }
                // A frame ahead of a birth is refused by its epoch, whatever it states.
                None if epoch != owner || owner == 0 => Err(RootDecodeError::FrameEpoch {
                    found: RootEpoch(epoch),
                    expected: RootEpoch(owner),
                }),
                Some(_) | None => first_refused(&reference, &edits),
            };
            let backing = lists(&edits);
            let mut frame_edits: Vec<RootEdit<'_>> =
                edits.iter().zip(&backing).map(|(edit, lists)| stated(edit, lists)).collect();
            if let Some((stated, format)) = stated_own {
                frame_edits = vec![own(stated, format)];
            }
            let before = fold.clone();
            let (verdict, length) = apply(&mut fold, at, epoch, &frame_edits);
            prop_assert_eq!(verdict, expected);
            at += length;
            if expected.is_err() {
                prop_assert_eq!(&fold, &before, "a refused frame changes nothing");
                continue;
            }
            if let Some((stated, format)) = stated_own {
                let nonce = [stated as u8; 16];
                reference.owner = Some((stated, nonce, format, u64::from(stated) << 8));
                reference.end += 1;
                edits.clear();
            }
            for edit in &edits {
                reference.land(edit);
            }
            agree(&fold, &reference);
        }
    }
}

/// The first edit of a frame that is refused, by its kind or by its place
/// behind the edits ahead of it.
fn first_refused(reference: &Reference, edits: &[Drawn]) -> Result<(), RootDecodeError> {
    let (mut ahead, mut left) = (reference.clone(), Vec::new());
    for (edit, drawn) in (0u32..).zip(edits) {
        if let Drawn::Unfolded { tag } = *drawn {
            return Err(RootDecodeError::UnfoldedKind { edit, tag });
        }
        if let Some(why) = ahead.refusal(drawn, &left) {
            let tag = stated(drawn, &lists(std::slice::from_ref(drawn))[0]).tag();
            return Err(RootDecodeError::OutOfPlace { edit, tag, why });
        }
        left.extend(ahead.drops(drawn));
        ahead.land(drawn);
    }
    Ok(())
}

fn created(fold: &mut RootFold, at: &mut u64, section: u64, start: u64) {
    let edit = RootEdit::Create {
        section: SectionId(section),
        start: Lsn::from_u64(start),
        namespace: NsId(1),
        partition: 0,
    };
    landed(fold, at, &[edit]);
}

fn landed(fold: &mut RootFold, at: &mut u64, edits: &[RootEdit<'_>]) {
    let (verdict, length) = apply(fold, *at, fold.epoch().0, edits);
    assert_eq!(verdict, Ok(()));
    *at += length;
}

fn born() -> (RootFold, u64) {
    let (mut fold, mut at) = (RootFold::new(), 0);
    let (verdict, length) = apply(&mut fold, at, 1, &[own(1, 4)]);
    assert_eq!(verdict, Ok(()));
    at += length;
    (fold, at)
}

#[test]
fn each_refusal_of_the_fold_is_reached_and_changes_nothing() {
    let mut fresh = RootFold::new();
    let epoch = |found, expected| {
        Err(RootDecodeError::FrameEpoch { found: RootEpoch(found), expected: RootEpoch(expected) })
    };
    // Before a birth the owner's epoch is 0 and an `own` states 1.
    assert_eq!(apply(&mut fresh, 0, 2, &[own(2, 4)]).0, epoch(2, 1));
    assert_eq!(apply(&mut fresh, 0, 1, &[own(2, 4)]).0, epoch(2, 1), "the edit's own epoch");
    assert_eq!(apply(&mut fresh, 0, 2, &[own(1, 4)]).0, epoch(2, 1), "the header's epoch");
    assert_eq!(apply(&mut fresh, 0, 1, &[RootEdit::Yield { epoch: RootEpoch(1) }]).0, epoch(1, 0));
    // A frame of epoch 0 is no root's first either: nobody owns its edits,
    // and the frame's test answers ahead of any edit's.
    let segment = RootEdit::Segment { upto: Lsn::from_u64(1 << 32) };
    assert_eq!(
        apply(&mut fresh, 0, 0, &[segment]).0,
        epoch(0, 0),
        "A FRAME AHEAD OF ANY OWN WAS TAKEN"
    );
    assert_eq!(
        apply(&mut fresh, 0, 0, &[unfolded(13)]).0,
        epoch(0, 0),
        "ahead of an unfolded kind"
    );
    for format in [0, 3, 5, u32::MAX] {
        let refusal = Err(RootDecodeError::FormatEpoch { found: format });
        assert_eq!(apply(&mut fresh, 0, 1, &[own(1, format)]).0, refusal);
    }
    assert_eq!(fresh, RootFold::new());

    let (mut fold, at) = born();
    let before = fold.clone();
    assert_eq!(apply(&mut fold, at, 1, &[own(1, 4)]).0, epoch(1, 2), "an own of the same epoch");
    assert_eq!(apply(&mut fold, at, 3, &[own(3, 4)]).0, epoch(3, 2), "an own two above");
    for other in [0, 2, u32::MAX] {
        assert_eq!(apply(&mut fold, at, other, &[segment]).0, epoch(other, 1));
    }
    // Each kind the build does not fold: first, last and alone in a frame.
    for tag in UNFOLDED {
        let kind = unfolded(tag);
        for (edits, edit) in [(vec![kind, segment], 0), (vec![segment, kind], 1), (vec![kind], 0)] {
            let refusal = Err(RootDecodeError::UnfoldedKind { edit, tag });
            assert_eq!(apply(&mut fold, at, 1, &edits).0, refusal, "tag {tag}");
        }
    }
    assert_eq!(fold, before, "nothing is read past a refusal and nothing changed");
}

#[test]
fn a_name_is_held_dropped_only_once_no_live_section_names_it() {
    let image = |counter| ObjectRef {
        kind: ObjectKind::Image,
        name: ObjectName::new(RootEpoch(1), counter),
    };
    let ckpt = |section, adds: &'static [ObjectRef], drops: &'static [ObjectRef]| RootEdit::Ckpt {
        section: SectionId(section),
        start: Lsn::from_u64(5),
        floor_unix_ms: 0,
        adds: ObjectList::new(adds).unwrap(),
        drops: ObjectList::new(drops).unwrap(),
    };
    let (old, new): (&'static [ObjectRef], &'static [ObjectRef]) =
        (Box::leak(Box::new([image(1)])), Box::leak(Box::new([image(2)])));
    let (mut fold, mut at) = born();
    created(&mut fold, &mut at, 1, 1);
    created(&mut fold, &mut at, 2, 1);
    // One image that every section's `ckpt` of the frame names.
    landed(&mut fold, &mut at, &[ckpt(1, old, &[]), ckpt(2, old, &[])]);
    // The `ckpt` arm: the first section leaves it, the second still names it.
    landed(&mut fold, &mut at, &[ckpt(1, new, old)]);
    assert_eq!(fold.dropped().count(), 0, "a live section names the image");
    assert!(fold.names(image(1)));
    landed(&mut fold, &mut at, &[ckpt(2, new, old)]);
    assert_eq!(fold.dropped().collect::<Vec<_>>(), [image(1)]);
    // The `drop` arm: a section ends while another names its image.
    let end = |section| RootEdit::Drop {
        section: SectionId(section),
        end: Lsn::from_u64(9),
        drops: ObjectList::EMPTY,
    };
    landed(&mut fold, &mut at, &[end(1)]);
    assert_eq!(fold.dropped().collect::<Vec<_>>(), [image(1)], "section 2 names image 2");
    landed(&mut fold, &mut at, &[end(2)]);
    assert_eq!(fold.dropped().collect::<Vec<_>>(), [image(1), image(2)]);
    // A dropped name stays until its file is seen deleted, and only then.
    assert!(fold.seen_deleted(image(1)));
    assert!(!fold.seen_deleted(image(1)));
    assert_eq!(fold.dropped().collect::<Vec<_>>(), [image(2)]);
}

/// An open restores one image: two live sections on two images refuse it,
/// and a section the catalog tombstones is passed ahead of the test.
#[test]
fn a_fold_of_two_images_refuses_the_open_s_restore() {
    let image = |counter| ObjectRef {
        kind: ObjectKind::Image,
        name: ObjectName::new(RootEpoch(1), counter),
    };
    let ckpt = |section, adds: &'static [ObjectRef], drops: &'static [ObjectRef]| RootEdit::Ckpt {
        section: SectionId(section),
        start: Lsn::from_u64(5),
        floor_unix_ms: 0,
        adds: ObjectList::new(adds).unwrap(),
        drops: ObjectList::new(drops).unwrap(),
    };
    let (old, new): (&'static [ObjectRef], &'static [ObjectRef]) =
        (Box::leak(Box::new([image(1)])), Box::leak(Box::new([image(2)])));
    let none = |_: SectionId| false;
    let (mut fold, mut at) = born();
    assert_eq!(fold.cell_image(none).map(CellImage::name), Ok(None));
    for section in [16, 17, 18] {
        created(&mut fold, &mut at, section, 1);
    }
    assert_eq!(fold.cell_image(none).map(CellImage::name), Ok(None), "no section names one");
    landed(&mut fold, &mut at, &[ckpt(16, old, &[]), ckpt(17, old, &[])]);
    assert_eq!(fold.cell_image(none).map(CellImage::name), Ok(Some(image(1).name)));
    // One section alone on a second image, beside its first and then in its
    // place: two images in the fold either way.
    let two = TwoImages { low: image(1).name, high: image(2).name };
    landed(&mut fold, &mut at, &[ckpt(17, new, &[])]);
    assert_eq!(fold.cell_image(none), Err(two), "THE NEWEST OF TWO IMAGES WAS RESTORED");
    assert_eq!(fold.cell_image(|section| section == SectionId(16)), Err(two));
    landed(&mut fold, &mut at, &[ckpt(17, &[], old)]);
    assert_eq!(fold.cell_image(none), Err(two));
    // The same fold with the second image's one section tombstoned, then
    // with every section of the first.
    let one = fold.cell_image(|section| section == SectionId(17));
    assert_eq!(one.map(CellImage::name), Ok(Some(image(1).name)));
    let other = fold.cell_image(|section| section == SectionId(16));
    assert_eq!(other.map(CellImage::name), Ok(Some(image(2).name)));
    assert_eq!(fold.cell_image(|_| true).map(CellImage::name), Ok(None));
    // A tier file beside the image is no image, whatever its name.
    let name = ObjectName::new(RootEpoch(1), 9);
    let file: &'static [ObjectRef] =
        Box::leak(Box::new([ObjectRef { kind: ObjectKind::TierFile, name }]));
    landed(&mut fold, &mut at, &[ckpt(16, file, &[])]);
    let one = fold.cell_image(|section| section == SectionId(17));
    assert_eq!(one.map(CellImage::name), Ok(Some(image(1).name)));
}

/// Each edit that cannot stand at its place, alone and behind edits of its
/// own frame that can: refused, typed, and nothing of the frame lands.
#[test]
fn an_edit_out_of_its_place_refuses_its_frame() {
    let position = Lsn::from_u64;
    let object = |kind, counter| ObjectRef { kind, name: ObjectName::new(RootEpoch(1), counter) };
    let image = |counter| [object(ObjectKind::Image, counter)];
    let extent = [object(ObjectKind::Extent, 9)];
    let (first, second, third, held) = (image(1), image(2), image(3), image(4));
    let list = |objects| ObjectList::new(objects).unwrap();
    let ckpt = |section, start, adds, drops| RootEdit::Ckpt {
        section: SectionId(section),
        start: position(start),
        floor_unix_ms: 0,
        adds: list(adds),
        drops: list(drops),
    };
    let create = |section| RootEdit::Create {
        section: SectionId(section),
        start: position(5),
        namespace: NsId(1),
        partition: 0,
    };
    let end = |section| RootEdit::Drop {
        section: SectionId(section),
        end: position(9),
        drops: ObjectList::EMPTY,
    };
    let counted = |epoch, end| RootEdit::Counted { epoch: RootEpoch(epoch), end: position(end) };
    let segment = |upto| RootEdit::Segment { upto: position(upto) };
    let (mut fold, mut at) = born();
    landed(&mut fold, &mut at, &[counted(0, 4), create(3), create(4), segment(64)]);
    landed(&mut fold, &mut at, &[ckpt(3, 6, &first, &[]), ckpt(4, 6, &second, &[])]);
    landed(&mut fold, &mut at, &[ckpt(3, 7, &extent, &first), ckpt(3, 7, &held, &extent), end(4)]);
    let (verdict, length) = apply(&mut fold, at, 2, &[own(2, 4)]);
    assert_eq!(verdict, Ok(()));
    at += length;

    let minted = |section, mark| OutOfPlace::SectionMinted {
        section: SectionId(section),
        mark: SectionId(mark),
    };
    let not_live = |section| OutOfPlace::SectionNotLive { section: SectionId(section) };
    let adds = |objects: &[ObjectRef]| OutOfPlace::AddsDropped { object: objects[0] };
    let order =
        |epoch, end| OutOfPlace::CountedOrder { epoch: RootEpoch(epoch), end: position(end) };
    let named =
        |upto, named| OutOfPlace::SegmentNamed { upto: position(upto), named: position(named) };
    let cases: [(&[RootEdit<'_>], OutOfPlace); 21] = [
        (&[create(4)], minted(4, 4)),
        (&[create(0)], minted(0, 4)),
        (&[create(5), create(5)], minted(5, 5)),
        (&[ckpt(4, 9, &[], &[])], not_live(4)),
        (&[ckpt(5, 9, &[], &[])], not_live(5)),
        (&[end(4)], not_live(4)),
        (&[end(3), end(3)], not_live(3)),
        (&[end(3), ckpt(3, 9, &[], &[])], not_live(3)),
        (&[ckpt(3, 7, &first, &[])], adds(&first)),
        (&[ckpt(3, 7, &second, &[])], adds(&second)),
        (&[create(5), end(3), ckpt(5, 7, &held, &[])], adds(&held)),
        (
            &[ckpt(3, 7, &third, &[]), ckpt(3, 7, &[], &third), ckpt(3, 7, &third, &[])],
            adds(&third),
        ),
        (&[counted(0, 9)], order(0, 9)),
        (&[counted(2, 9)], order(2, 9)),
        (&[counted(1, 3)], order(1, 3)),
        (&[counted(1, 4), counted(1, 4)], order(1, 4)),
        (&[segment(64)], named(64, 64)),
        (&[segment(63)], named(63, 64)),
        (&[segment(65), segment(65)], named(65, 65)),
        (
            &[RootEdit::Yield { epoch: RootEpoch(1) }],
            OutOfPlace::YieldEpoch { epoch: RootEpoch(1) },
        ),
        (
            &[RootEdit::Yield { epoch: RootEpoch(3) }],
            OutOfPlace::YieldEpoch { epoch: RootEpoch(3) },
        ),
    ];
    let before = fold.clone();
    for (edits, why) in cases {
        let (last, ahead) = edits.split_last().unwrap();
        let refusal =
            RootDecodeError::OutOfPlace { edit: ahead.len() as u32, tag: last.tag(), why };
        assert_eq!(
            apply(&mut fold, at, 2, edits).0,
            Err(refusal),
            "AN EDIT OUT OF ITS PLACE STOOD"
        );
    }
    // An edit at a time: one out of its place at 0 answers ahead of a kind
    // the build does not fold at 1.
    let why = OutOfPlace::YieldEpoch { epoch: RootEpoch(3) };
    let refusal = RootDecodeError::OutOfPlace { edit: 0, tag: 15, why };
    let edits = [RootEdit::Yield { epoch: RootEpoch(3) }, unfolded(13)];
    assert_eq!(apply(&mut fold, at, 2, &edits).0, Err(refusal));
    assert_eq!(fold, before, "nothing of a refused frame landed");
    // The edges that stand: an equal start and end, the next id, and an
    // extent added again after its drop.
    let stands =
        [counted(1, 4), create(5), ckpt(3, 7, &extent, &[]), ckpt(5, 5, &third, &[]), end(5)];
    landed(&mut fold, &mut at, &stands);
    assert_eq!(fold.mark(), Some(SectionId(5)));
}

/// The mark is 0 while no id is minted, so no section has id 0: a root's
/// first `create` states one above it.
#[test]
fn a_create_of_id_0_is_at_the_mark() {
    let (mut fold, at) = born();
    let create = |section| RootEdit::Create {
        section: SectionId(section),
        start: Lsn::from_u64(5),
        namespace: NsId(1),
        partition: 0,
    };
    let why = OutOfPlace::SectionMinted { section: SectionId(0), mark: SectionId(0) };
    let refusal = RootDecodeError::OutOfPlace { edit: 0, tag: 3, why };
    assert_eq!(apply(&mut fold, at, 1, &[create(0)]).0, Err(refusal), "ID 0 WAS MINTED");
    assert_eq!(fold.mark(), None);
    assert_eq!(apply(&mut fold, at, 1, &[create(1)]).0, Ok(()));
    assert_eq!(fold.mark(), Some(SectionId(1)));
}

#[test]
fn a_spent_counted_row_is_forgotten_at_the_landing_that_spends_it() {
    let counted =
        |epoch, end| RootEdit::Counted { epoch: RootEpoch(epoch), end: Lsn::from_u64(end) };
    let rows = |fold: &RootFold| -> Vec<(u32, u64)> {
        fold.counted().iter().map(|row| (row.epoch.0, row.end.to_u64())).collect()
    };
    let (mut fold, mut at) = born();
    // Each life counts the one before it.
    let life = |fold: &mut RootFold, at: &mut u64, end| {
        let next = fold.epoch().0 + 1;
        let (verdict, length) = apply(fold, *at, next, &[own(next, 4)]);
        assert_eq!(verdict, Ok(()));
        *at += length;
        landed(fold, at, &[counted(next - 1, end)]);
    };
    created(&mut fold, &mut at, 1, 5);
    landed(&mut fold, &mut at, &[counted(0, 10)]);
    life(&mut fold, &mut at, 20);
    assert_eq!(rows(&fold), [(0, 10), (1, 20)], "no row's end is below the live start");
    // The section ends: with no live start every row but the last is spent,
    // and a section created in the same frame, below both, brings none back.
    let end =
        RootEdit::Drop { section: SectionId(1), end: Lsn::from_u64(9), drops: ObjectList::EMPTY };
    let create = RootEdit::Create {
        section: SectionId(2),
        start: Lsn::from_u64(3),
        namespace: NsId(1),
        partition: 0,
    };
    landed(&mut fold, &mut at, &[end, create]);
    assert_eq!(rows(&fold), [(1, 20)]);
    // One row an end: the later row says all the earlier did.
    life(&mut fold, &mut at, 20);
    assert_eq!(rows(&fold), [(2, 20)]);
    life(&mut fold, &mut at, 30);
    assert_eq!(rows(&fold), [(2, 20), (3, 30)]);
    assert_eq!(fold.lowest_start(), Some(Lsn::from_u64(3)));
}
