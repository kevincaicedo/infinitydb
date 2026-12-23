//! A peer's `QueryOp` leg through the fabric arm (ADR-0141 D3, D4): its
//! page in the leg reply's bytes, the codec's decoder the reader, and a
//! program that is no documents range refused, never read.

use inf_doc::path::compile;
use inf_doc::{CanonicalDoc, FreezeScratch, JsonParser};
use inf_fabric::{ItemBody, LegEnd, LegRefusal, decode_page_reply};
use inf_foundation::time::Clock;
use inf_query::access::{Access, AccessStep, Projection, RangeEdge, encode};
use inf_store::{
    IndexBinding, IndexId, IndexKeyBuf, IndexKeyType, IndexScalar, IndexSpec, IndexState,
    JsonSetOptions, NsId, index_key_encode,
};

use crate::plane::wire_rig::Rig;
use crate::plane::*;

const ID: IndexId = IndexId(1);

fn enc(v: i64) -> Vec<u8> {
    let mut buf = IndexKeyBuf::new();
    index_key_encode(IndexKeyType::I64, IndexScalar::I64(v), &mut buf).expect("i64");
    buf.as_bytes().to_vec()
}

/// Cell 1 of a two-cell rig holding `{"v":v}` under each key and a `$.v`
/// index `Ready` and converged over them.
fn rig_with(docs: &[(&[u8], i64)]) -> Rig {
    let rig = Rig::new(2);
    let now = rig.clock.now();
    let mut ks = rig.cells[1].plane.shared.store.borrow_mut();
    for (key, v) in docs {
        let doc = JsonParser::new().parse(format!(r#"{{"v":{v}}}"#).as_bytes()).expect("json");
        let doc = CanonicalDoc::validate(&doc).expect("canonical");
        ks.db_mut(0).json_set(key, &doc, JsonSetOptions::default(), now).expect("set");
    }
    let program = compile(b"$.v").expect("path").as_bytes().to_vec();
    let (name, key_type, state) = (b"by-v".to_vec(), IndexKeyType::I64, IndexState::Declared);
    let spec = IndexSpec { id: ID, generation: 1, ns: NsId(0), name, program, key_type, state };
    ks.idx_create(spec).expect("declare");
    ks.idx_set_catalog_state(ID, IndexState::Backfilling).expect("edge");
    ks.idx_set_catalog_state(ID, IndexState::Ready).expect("edge");
    ks.idx_set_converged(NsId(0), ID);
    let binding = IndexBinding { id: ID, generation: 1 };
    for (key, v) in docs {
        // The entry's ref is the cell's keyed hash of its key, as the view
        // derives a position's.
        let entry_ref = ks.with_index(NsId(0), binding, Nanos(0), |view| view.entry_ref_of(key));
        let entry_ref = entry_ref.expect("serving").expect("the copy exists");
        ks.idx_tree_insert(NsId(0), ID, &enc(*v), entry_ref).expect("attached").expect("put");
    }
    drop(ks);
    rig
}

fn program(projection: Projection, generation: u64) -> Vec<u8> {
    let step = AccessStep::IndexRange {
        index: ID,
        generation,
        key_type: IndexKeyType::I64,
        lo: RangeEdge::Unbounded,
        hi: RangeEdge::Unbounded,
    };
    let access = Access { ns: NsId(0), projection, limit: None, step, residual: None };
    encode(&access).expect("a valid program").as_bytes().to_vec()
}

/// The leg's staged reply: its bytes, or `None` for a protocol refusal.
fn leg(rig: &Rig, program: &[u8]) -> Option<Vec<u8>> {
    let items = core::num::NonZeroU32::new(10).expect("ten");
    let leg = inf_fabric::QueryLeg::Range { program, resume: None, items, limit: None };
    let op = Op::QueryOp { token: FabricToken(1), leg };
    let mut scratch = ReplyStream::new(Vec::new());
    let (mut staged, mut orphans) = (Vec::new(), 0u64);
    let owner = &rig.cells[1].plane.shared;
    let now = rig.clock.now();
    super::fabric::handle_fabric_op(
        owner,
        now,
        CellId(0),
        op,
        &mut scratch,
        &mut staged,
        &mut orphans,
    );
    match staged.as_slice() {
        [(_, _, StagedReply::Bytes(start, end, _))] => {
            Some(scratch.as_bytes()[*start..*end].to_vec())
        }
        [(_, _, StagedReply::Refused)] => None,
        other => panic!("one staged reply, bytes or refused: {}", other.len()),
    }
}

#[test]
fn a_peer_leg_answers_its_matches_in_order_with_their_stored_bytes() {
    let rig = rig_with(&[(b"a", 2), (b"b", 1)]);
    let bytes = leg(&rig, &program(Projection::Documents, 1)).expect("a page");
    let page = decode_page_reply(&bytes).expect("the codec reads the leg's reply");
    assert_eq!(page.end, LegEnd::Exhausted);
    let pks: Vec<&[u8]> = page.items.iter().map(|item| item.at.pk).collect();
    assert_eq!(pks, vec![b"b".as_slice(), b"a".as_slice()], "T orders by the index key first");
    let stored = JsonParser::new().parse(br#"{"v":1}"#).expect("json");
    let stored = CanonicalDoc::validate(&stored).expect("canonical").as_bytes().to_vec();
    assert_eq!(page.items[0].body, ItemBody::Inline(&stored));
}

#[test]
fn a_leg_at_another_generation_is_refused_unbound() {
    let rig = rig_with(&[(b"a", 1)]);
    let bytes = leg(&rig, &program(Projection::Documents, 2)).expect("a typed end");
    let page = decode_page_reply(&bytes).expect("the codec reads the leg's reply");
    assert_eq!(page.end, LegEnd::Refused(LegRefusal::Unbound));
}

/// A count drains on one cell and a point has one owner: neither is a
/// scatter leg, and a peer's bytes that say so are refused unread.
#[test]
fn a_leg_that_is_no_documents_range_is_refused() {
    let rig = rig_with(&[(b"a", 1)]);
    assert_eq!(leg(&rig, &program(Projection::Count, 1)), None);
    assert_eq!(leg(&rig, b"\x01\x00"), None, "bytes that are no program");
}

/// A count leg through the fabric arm at `bound`: its staged reply's bytes,
/// or `None` for a protocol refusal.
fn count_leg(rig: &Rig, program: &[u8], bound: u32) -> Option<Vec<u8>> {
    let bound = core::num::NonZeroU32::new(bound).expect("a count leg examines an entry");
    let leg = inf_fabric::QueryLeg::Count { program, resume: None, bound };
    let op = Op::QueryOp { token: FabricToken(1), leg };
    let mut scratch = ReplyStream::new(Vec::new());
    let (mut staged, mut orphans) = (Vec::new(), 0u64);
    let owner = &rig.cells[1].plane.shared;
    let now = rig.clock.now();
    super::fabric::handle_fabric_op(
        owner,
        now,
        CellId(0),
        op,
        &mut scratch,
        &mut staged,
        &mut orphans,
    );
    match staged.as_slice() {
        [(_, _, StagedReply::Bytes(start, end, _))] => {
            Some(scratch.as_bytes()[*start..*end].to_vec())
        }
        [(_, _, StagedReply::Refused)] => None,
        other => panic!("one staged reply, bytes or refused: {}", other.len()),
    }
}

/// A count leg is answered by its `CountReply` (ADR-0237 D7.2); a bound
/// over `QL_SCAN_QUOTA` (A2.5) and a program that projects documents are
/// the peer's protocol refusals, never a count.
#[test]
fn a_peer_count_leg_answers_its_counts_and_refuses_what_no_count_leg_sends() {
    let rig = rig_with(&[(b"a", 2), (b"b", 1)]);
    let quota = inf_query::limits::QL_SCAN_QUOTA;
    let bytes = count_leg(&rig, &program(Projection::Count, 1), quota.get()).expect("a count");
    let reply = inf_fabric::decode_count_reply(&bytes, quota).expect("the codec reads it");
    assert_eq!(reply.end, inf_fabric::CountEnd::Exhausted);
    assert_eq!((reply.matched, reply.examined), (2, 2));
    assert_eq!(reply.position.map(|at| at.pk), Some(b"a".as_slice()), "the last record");
    assert_eq!(count_leg(&rig, &program(Projection::Count, 1), quota.get() + 1), None);
    assert_eq!(count_leg(&rig, &program(Projection::Documents, 1), 1), None);
    let unbound = count_leg(&rig, &program(Projection::Count, 2), 1).expect("a typed end");
    let unbound = inf_fabric::decode_count_reply(&unbound, quota).expect("the codec reads it");
    assert_eq!(unbound.end, inf_fabric::CountEnd::Refused(LegRefusal::Unbound));
}

/// The leg through the fabric arm asking for `items`, from the range's
/// lower edge: its staged reply's bytes.
fn leg_of(rig: &Rig, program: &[u8], items: u32) -> Vec<u8> {
    let items = core::num::NonZeroU32::new(items).expect("a leg asks for an item");
    let leg = inf_fabric::QueryLeg::Range { program, resume: None, items, limit: None };
    let op = Op::QueryOp { token: FabricToken(1), leg };
    let mut scratch = ReplyStream::new(Vec::new());
    let (mut staged, mut orphans) = (Vec::new(), 0u64);
    let (owner, now) = (&rig.cells[1].plane.shared, rig.clock.now());
    super::fabric::handle_fabric_op(
        owner,
        now,
        CellId(0),
        op,
        &mut scratch,
        &mut staged,
        &mut orphans,
    );
    match staged.as_slice() {
        [(_, _, StagedReply::Bytes(start, end, _))] => scratch.as_bytes()[*start..*end].to_vec(),
        other => panic!("one staged reply of bytes: {}", other.len()),
    }
}

const WIDE: IndexId = IndexId(2);

/// Cell 1 of a two-cell rig holding 16 documents whose `$.v` index keys
/// are `ORDERED_KEY_MAX` bytes long under primary keys of `MAX_KEY_LEN`,
/// each about 4 KiB stored, behind a `Utf8` index `Ready` over them: a leg
/// that fills its allowance ends with the longest frontier.
fn wide_rig() -> (Rig, Vec<u8>) {
    let rig = Rig::new(2);
    let now = rig.clock.now();
    let mut ks = rig.cells[1].plane.shared.store.borrow_mut();
    let mut docs = Vec::new();
    for i in 0..16 {
        // A `Utf8` key is the text and its terminator byte.
        let mut v = "v".repeat(inf_store::ORDERED_KEY_MAX - 4);
        v.push_str(&format!("{i:03}"));
        let mut key = IndexKeyBuf::new();
        index_key_encode(IndexKeyType::Utf8, IndexScalar::Utf8(&v), &mut key).expect("utf8");
        assert_eq!(key.as_bytes().len(), inf_store::ORDERED_KEY_MAX, "the longest index key");
        let mut pk = "k".repeat(inf_store::MAX_KEY_LEN - 3).into_bytes();
        pk.extend_from_slice(format!("{i:03}").as_bytes());
        let text = format!(r#"{{"p":"{}","v":"{v}"}}"#, "p".repeat(3_000));
        let doc = JsonParser::new().parse(text.as_bytes()).expect("json");
        let doc = CanonicalDoc::validate(&doc).expect("canonical");
        ks.db_mut(0).json_set(&pk, &doc, JsonSetOptions::default(), now).expect("set");
        docs.push((pk, key.as_bytes().to_vec()));
    }
    let program = compile(b"$.v").expect("path").as_bytes().to_vec();
    let name = b"by-wide-v".to_vec();
    let (key_type, state) = (IndexKeyType::Utf8, IndexState::Declared);
    let spec = IndexSpec { id: WIDE, generation: 1, ns: NsId(0), name, program, key_type, state };
    ks.idx_create(spec).expect("declare");
    ks.idx_set_catalog_state(WIDE, IndexState::Backfilling).expect("edge");
    ks.idx_set_catalog_state(WIDE, IndexState::Ready).expect("edge");
    ks.idx_set_converged(NsId(0), WIDE);
    let binding = IndexBinding { id: WIDE, generation: 1 };
    for (pk, key) in &docs {
        let entry_ref = ks.with_index(NsId(0), binding, Nanos(0), |view| view.entry_ref_of(pk));
        let entry_ref = entry_ref.expect("serving").expect("the copy exists");
        ks.idx_tree_insert(NsId(0), WIDE, key, entry_ref).expect("attached").expect("put");
    }
    drop(ks);
    let step = AccessStep::IndexRange {
        index: WIDE,
        generation: 1,
        key_type: IndexKeyType::Utf8,
        lo: RangeEdge::Unbounded,
        hi: RangeEdge::Unbounded,
    };
    let access = Access {
        ns: NsId(0),
        projection: Projection::Documents,
        limit: None,
        step,
        residual: None,
    };
    (rig, encode(&access).expect("a valid program").as_bytes().to_vec())
}

/// The cell's leg-frame gauge once MAINTAIN flushed it.
fn frame_gauge(rig: &mut Rig) -> u64 {
    rig.clock.advance(inf_foundation::time::Nanos::from_secs(2));
    rig.rounds(4);
    rig.cells[1].plane.shared.node.query_leg_frame_bytes.get()
}

/// The leg frame retains what its bound states, leg after leg: reserved
/// at `QL_LEG_FRAME_BYTES_MAX` with the plane, it reads the same after a
/// leg at the full allowance with the longest frontier, and a later short
/// leg's reply is a fresh frame's. Control: a node that ran no leg reads
/// the same gauge. Planted (`leg_frame_unreserved`), the frame grows by its
/// legs' paths and the control reads less.
#[test]
fn the_leg_frame_retains_its_reserve_leg_after_leg() {
    let reserve =
        crate::limits::QL_LEG_FRAME_BYTES_MAX + FreezeScratch::with_stacks_reserved().bytes();
    let (mut control, program) = wide_rig();
    assert_eq!(frame_gauge(&mut control), reserve as u64, "a node that ran no leg");
    let (mut rig, _) = wide_rig();
    let full = leg_of(&rig, &program, 1_000);
    let page = decode_page_reply(&full).expect("the codec reads the leg's reply");
    assert_eq!(page.end, LegEnd::Budget, "the allowance ended the leg");
    let frontier = page.frontier.expect("an open leg names its frontier");
    assert_eq!(frontier.key.len(), inf_store::ORDERED_KEY_MAX);
    assert_eq!(frontier.pk.len(), inf_store::MAX_KEY_LEN);
    // Every document is the same length, so the next would cost the first's.
    let items: usize = page.items.iter().map(|item| item.encoded_len()).sum();
    let next = page.items.first().map(|item| item.encoded_len()).expect("an item");
    assert!(items + next > crate::limits::QL_LEG_BYTES_MAX, "the next item did not fit");
    let short = leg_of(&rig, &program, 1);
    assert_eq!(short, leg_of(&control, &program, 1), "the short leg's reply is a fresh frame's");
    assert_eq!(frame_gauge(&mut rig), reserve as u64, "the gauge after the legs");
    let frame = rig.cells[1].plane.shared.query.leg_frame.borrow();
    assert_eq!(frame.bytes.capacity(), crate::limits::QL_LEG_FRAME_BYTES_MAX, "never grown");
}

/// A tree-form match whose freeze fails after the frame holds an earlier
/// match: the leg answers the statement's error line, and its frame is
/// cleared whole, nothing of it pasted (fault point `idx_leg_freeze_fail`).
#[test]
fn a_freeze_that_fails_partway_clears_the_frame_before_the_error_line() {
    use inf_foundation::fault::{self, FaultSpec};
    let rig = rig_with(&[(b"a", 1), (b"b", 2)]);
    {
        let mut ks = rig.cells[1].plane.shared.store.borrow_mut();
        for key in [b"a", b"b"] {
            assert!(ks.db_mut(0).json_morph(key, rig.clock.now()).expect("morph"), "tree form");
        }
    }
    fault::arm(inf_store::fault::IDX_LEG_FREEZE_FAIL, FaultSpec::Nth(2));
    let reply = leg(&rig, &program(Projection::Documents, 1)).expect("an answer");
    let fired = fault::fired(inf_store::fault::IDX_LEG_FREEZE_FAIL);
    fault::disarm(inf_store::fault::IDX_LEG_FREEZE_FAIL);
    assert_eq!(fired, 1, "the second match's freeze failed");
    assert_eq!(reply, b"-ERR document could not be read\r\n", "the error line alone");
    let frame = rig.cells[1].plane.shared.query.leg_frame.borrow();
    assert!(frame.bytes.is_empty(), "the frame is cleared");
    assert_eq!(frame.bytes.capacity(), crate::limits::QL_LEG_FRAME_BYTES_MAX, "and kept");
}

/// A gate's refusal maps to the leg's class by one match: the binding gone,
/// moved or dropping is `Unbound`, and one the cell has yet to flip to
/// `Ready` is `NotReady`, never the other; an alias walk past a limit
/// `LimitReached`, the index open; a window by its reply class, a walking
/// rebuild `CapacityBusy` and a stopped one `LimitReached`.
#[test]
fn a_gate_refusal_is_the_legs_class_by_its_reply() {
    use inf_store::{AliasLimit, IdxMaintRefusal, IndexBindError, IndexReadRefusal, IndexState};
    let stale = IndexBindError::StaleGeneration { bound: 1, current: 2 };
    let unready = |state| IndexReadRefusal::Binding(IndexBindError::NotReady(state));
    let rows = [
        (IndexReadRefusal::Binding(IndexBindError::UnknownIndex), LegRefusal::Unbound),
        (IndexReadRefusal::Binding(stale), LegRefusal::Unbound),
        (unready(IndexState::Dropping), LegRefusal::Unbound),
        (unready(IndexState::Declared), LegRefusal::NotReady),
        (unready(IndexState::Backfilling), LegRefusal::NotReady),
        (
            IndexReadRefusal::AliasOver { limit: AliasLimit::Members, log: false },
            LegRefusal::LimitReached,
        ),
        (IndexReadRefusal::Window(IdxMaintRefusal::RebuildWindowWalking), LegRefusal::CapacityBusy),
        (IndexReadRefusal::Window(IdxMaintRefusal::RebuildWindowStopped), LegRefusal::LimitReached),
    ];
    for (refusal, class) in rows {
        assert_eq!(super::leg_refusal(refusal), Ok(class), "{refusal:?}");
    }
}

/// A leg through the fabric arm on cell 1: its staged reply's bytes, or
/// `None` for a protocol refusal.
fn answered(rig: &Rig, leg: inf_fabric::QueryLeg<'_>) -> Option<Vec<u8>> {
    let op = Op::QueryOp { token: FabricToken(1), leg };
    let mut scratch = ReplyStream::new(Vec::new());
    let (mut staged, mut orphans) = (Vec::new(), 0u64);
    let owner = &rig.cells[1].plane.shared;
    let now = rig.clock.now();
    super::fabric::handle_fabric_op(
        owner,
        now,
        CellId(0),
        op,
        &mut scratch,
        &mut staged,
        &mut orphans,
    );
    match staged.as_slice() {
        [(_, _, StagedReply::Bytes(start, end, _))] => {
            Some(scratch.as_bytes()[*start..*end].to_vec())
        }
        [(_, _, StagedReply::Refused)] => None,
        other => panic!("one staged reply, bytes or refused: {}", other.len()),
    }
}

/// The first key `prefix<i>` whose owner is `cell` of the rig's two.
fn key_on(rig: &Rig, prefix: &str, cell: u16) -> Vec<u8> {
    let router = rig.cells[1].plane.shared.router;
    let owned = |key: &Vec<u8>| router.cell_of(inf_store::SlotRouter::slot_of(key)) == CellId(cell);
    (0..).map(|i| format!("{prefix}{i}").into_bytes()).find(owned).expect("a key")
}

fn point_program(key: &[u8], projection: Projection) -> Vec<u8> {
    let step = AccessStep::PkGet { key: key.to_vec() };
    let access = Access { ns: NsId(0), projection, limit: None, step, residual: None };
    encode(&access).expect("a valid program").as_bytes().to_vec()
}

/// A `$key` point on its key's owner (ADR-0237 D8.2, D8.6): a fetch is the
/// record's one inline item at `(b"", key)`, absent no position; its count
/// `(1, 1)` or `(0, 0)` at bound 1. Every pairing no coordinator sends is
/// the peer's protocol refusal: a point with a record, a point off its
/// owner, a fetch of a count program, a point's count with a resume or
/// another bound.
#[test]
fn a_peer_point_reads_its_owners_record_and_refuses_what_no_point_sends() {
    use inf_fabric::{CountEnd, LegPosition, QueryLeg, decode_count_reply, decode_fetch_reply};
    // No index: a write needs no bracket, and a point reads none.
    let rig = Rig::new(2);
    let (mine, theirs, gone) = (key_on(&rig, "k", 1), key_on(&rig, "k", 0), key_on(&rig, "g", 1));
    {
        let mut ks = rig.cells[1].plane.shared.store.borrow_mut();
        let doc = JsonParser::new().parse(br#"{"v":1}"#).expect("json");
        let doc = CanonicalDoc::validate(&doc).expect("canonical");
        let now = rig.clock.now();
        ks.db_mut(0).json_set(&mine, &doc, JsonSetOptions::default(), now).expect("set");
    }
    let documents = point_program(&mine, Projection::Documents);
    let at = LegPosition { key: b"", pk: &mine };
    let fetch = |program: &[u8], at| answered(&rig, QueryLeg::Fetch { program, at });
    let bytes = fetch(&documents, None).expect("a fetch's page");
    let page = decode_fetch_reply(&bytes, at).expect("one record at its position");
    assert_eq!((page.end, page.frontier, page.items.len()), (LegEnd::Exhausted, Some(at), 1));
    let absent = fetch(&point_program(&gone, Projection::Documents), None).expect("a page");
    assert_eq!(absent, b"\x00\x00\x00", "absent: no position, no item");
    assert_eq!(fetch(&documents, Some(at)), None, "a point with a record");
    assert_eq!(fetch(&point_program(&theirs, Projection::Documents), None), None, "off its owner");
    assert_eq!(fetch(&point_program(&mine, Projection::Count), None), None, "a count program");
    let nz = |n| core::num::NonZeroU32::new(n).expect("nonzero");
    let count = |key: &[u8], resume, bound| {
        let program = point_program(key, Projection::Count);
        answered(&rig, QueryLeg::Count { program: &program, resume, bound: nz(bound) })
    };
    let one = count(&mine, None, 1).expect("a count");
    let one = decode_count_reply(&one, nz(1)).expect("read at bound 1");
    assert_eq!(
        (one.end, one.position, one.matched, one.examined),
        (CountEnd::Exhausted, Some(at), 1, 1)
    );
    let none = count(&gone, None, 1).expect("a count");
    let none = decode_count_reply(&none, nz(1)).expect("read at bound 1");
    assert_eq!((none.position, none.matched, none.examined), (None, 0, 0), "absent");
    assert_eq!(count(&mine, None, 2), None, "another bound");
    assert_eq!(count(&mine, Some(at), 1), None, "a resume");
    assert_eq!(count(&theirs, None, 1), None, "off its owner");
}

/// `value` set at `key` on cell 1, a document when it parses as one, live
/// until `deadline`.
fn set_until(rig: &Rig, key: &[u8], value: &str, deadline: Nanos) {
    let mut ks = rig.cells[1].plane.shared.store.borrow_mut();
    let now = rig.clock.now();
    let expire = inf_store::SetExpire::At(deadline);
    if value.starts_with('{') {
        let doc = JsonParser::new().parse(value.as_bytes()).expect("json");
        let doc = CanonicalDoc::validate(&doc).expect("canonical");
        let opts = JsonSetOptions { expire, ..JsonSetOptions::default() };
        ks.db_mut(0).json_set(key, &doc, opts, now).expect("set");
    } else {
        let opts = inf_store::SetOptions { expire, ..inf_store::SetOptions::default() };
        ks.db_mut(0).set(key, value.as_bytes(), opts, now).expect("set");
    }
}

/// A `$key` point's fetch and its count on cell 1 at `now`, its clock for
/// the read with no round run, so no expiry pass reaps the record first;
/// each on a key of its own, since a read reaps the expired record it saw.
fn point_at(rig: &Rig, keys: (&[u8], &[u8]), now: Nanos) -> (Vec<u8>, (u32, u32)) {
    use inf_fabric::{QueryLeg, decode_count_reply};
    let shared = &rig.cells[1].plane.shared;
    let before = shared.now.replace(now);
    let program = point_program(keys.0, Projection::Documents);
    let fetched = answered(rig, QueryLeg::Fetch { program: &program, at: None });
    let program = point_program(keys.1, Projection::Count);
    let bound = core::num::NonZeroU32::MIN;
    let counted = answered(rig, QueryLeg::Count { program: &program, resume: None, bound });
    shared.now.set(before);
    let counted = counted.expect("a count");
    let counted = decode_count_reply(&counted, bound).expect("read at bound 1");
    (fetched.expect("a fetch's page"), (counted.matched, counted.examined))
}

/// A `$key` point judges its record at the read's clock (ADR-0237 D8.3):
/// a document past its deadline, still in its store, is absent, `00 00
/// 00` and `(0, 0)`, where before it it is its one item and `(1, 1)`. The
/// point's read hands the record to `judge`, so the plant
/// `inf_canary_leg_serves_expired` serves it: red; a read that expired the
/// record first would stay green under that plant.
#[test]
fn a_peer_point_past_its_deadline_is_absent_at_the_read() {
    use inf_fabric::{LegPosition, decode_fetch_reply};
    let rig = Rig::new(2);
    let deadline = Nanos(rig.clock.now().0 + 10_000_000);
    let keys: Vec<Vec<u8>> = (0..4).map(|i| key_on(&rig, &format!("d{i}-"), 1)).collect();
    for key in &keys {
        set_until(&rig, key, r#"{"v":1}"#, deadline);
    }
    let (live, counted) = point_at(&rig, (&keys[0], &keys[1]), Nanos(deadline.0 - 1_000_000));
    let page = decode_fetch_reply(&live, LegPosition { key: b"", pk: &keys[0] }).expect("a page");
    assert_eq!((page.items.len(), counted), (1, (1, 1)), "before its deadline: a match");
    let (expired, counted) = point_at(&rig, (&keys[2], &keys[3]), Nanos(deadline.0 + 1_000_000));
    assert_eq!(expired, b"\x00\x00\x00", "a document past its deadline: absent");
    assert_eq!(counted, (0, 0), "a document past its deadline: counted absent");
}

/// A point's deadline is judged before its type (ADR-0237 D8.3, OD-4): a
/// string live is read and rejected, its position alone and `(0, 1)`; past
/// its deadline it is absent, `00 00 00` and `(0, 0)`. The plant
/// `inf_canary_leg_serves_expired` judges the expired string live: red.
#[test]
fn a_peer_point_judges_a_strings_deadline_before_its_type() {
    use inf_fabric::{LegEnd, LegPosition, decode_fetch_reply};
    let rig = Rig::new(2);
    let deadline = Nanos(rig.clock.now().0 + 10_000_000);
    let keys: Vec<Vec<u8>> = (0..4).map(|i| key_on(&rig, &format!("s{i}-"), 1)).collect();
    for key in &keys {
        set_until(&rig, key, "hello", deadline);
    }
    let (live, counted) = point_at(&rig, (&keys[0], &keys[1]), Nanos(deadline.0 - 1_000_000));
    let at = LegPosition { key: b"", pk: &keys[0] };
    let page = decode_fetch_reply(&live, at).expect("a page");
    let shape = (page.end, page.frontier, page.items.len());
    assert_eq!(shape, (LegEnd::Exhausted, Some(at), 0), "a live string: rejected");
    assert_eq!(counted, (0, 1), "a live string: examined, not matched");
    let (expired, counted) = point_at(&rig, (&keys[2], &keys[3]), Nanos(deadline.0 + 1_000_000));
    assert_eq!(expired, b"\x00\x00\x00", "a string past its deadline: absent");
    assert_eq!(counted, (0, 0), "a string past its deadline: counted absent");
}

fn scan_program(projection: Projection) -> Vec<u8> {
    let step = AccessStep::Scan;
    let access = Access { ns: NsId(0), projection, limit: None, step, residual: None };
    encode(&access).expect("a valid program").as_bytes().to_vec()
}

/// A scan leg on cell 1 from `at` under `work`, `items` 0 a count leg, a
/// token after the last: cell 1's clock steps one token interval first, so
/// each leg walks at once (ADR-0241 D6).
fn scan_leg(
    rig: &Rig,
    program: &[u8],
    at: Option<inf_fabric::ScanPosition>,
    (work, items): (u32, u32),
) -> Option<Vec<u8>> {
    let shared = &rig.cells[1].plane.shared;
    shared.now.set(shared.now.get().saturating_add(crate::limits::QL_SCAN_TOKEN_INTERVAL));
    let work = core::num::NonZeroU32::new(work).expect("the codec refuses work 0");
    let items = core::num::NonZeroU32::new(items);
    answered(rig, inf_fabric::QueryLeg::Scan { program, at, work, items })
}

/// A scan leg of `token` from cell 0 through cell 1's fabric arm at its
/// clock now: what it staged, its reply's bytes when it staged one.
fn scan_staged(rig: &Rig, program: &[u8], token: u64) -> (usize, Option<Vec<u8>>) {
    let leg = inf_fabric::QueryLeg::Scan {
        program,
        at: None,
        work: inf_query::limits::QL_SCAN_QUOTA,
        items: core::num::NonZeroU32::new(1),
    };
    let op = Op::QueryOp { token: FabricToken(token), leg };
    let mut scratch = ReplyStream::new(Vec::new());
    let (mut staged, mut orphans) = (Vec::new(), 0u64);
    let owner = &rig.cells[1].plane.shared;
    let now = owner.now.get();
    super::fabric::handle_fabric_op(
        owner,
        now,
        CellId(0),
        op,
        &mut scratch,
        &mut staged,
        &mut orphans,
    );
    let bytes = match staged.as_slice() {
        [(_, _, StagedReply::Bytes(start, end, _))] => {
            Some(scratch.as_bytes()[*start..*end].to_vec())
        }
        [] => None,
        other => panic!("at most one staged reply: {}", other.len()),
    };
    (staged.len(), bytes)
}

/// A peer's scan legs meet its pace (ADR-0241 D6):
/// at one clock reading the first walks, the next `QL_SCAN_PARKED_MAX` park
/// with nothing staged, and the one past them answers `Busy` at once,
/// nothing walked and nothing carried; the cell's gauges read the parked
/// legs' bytes and the refusal. Stepping the clock one token interval a
/// round past the tokens, the cell's timer walks the parked legs, one a
/// token, and the gauges read them gone. The legs arrive half a
/// millisecond off the timer set's grid, where a token an interval past the
/// read would fall due a millisecond late and walk one leg every other
/// round. The plant `inf_canary_scan_pace_no_cap` walks the 65th.
#[test]
fn a_peer_scan_leg_past_the_parked_cap_answers_busy() {
    use crate::limits::{QL_SCAN_PARKED_MAX, QL_SCAN_TOKEN_INTERVAL};
    use inf_fabric::{ScanEnd, decode_scan_reply};
    let (mut rig, _) = scan_rig(3);
    rig.clock.advance(Nanos(500_000));
    rig.rounds(1);
    let documents = scan_program(Projection::Documents);
    let (staged, walked) = scan_staged(&rig, &documents, 1);
    assert_eq!((staged, walked.is_some()), (1, true), "the first leg walks at once");
    for token in 0..QL_SCAN_PARKED_MAX as u64 {
        assert_eq!(scan_staged(&rig, &documents, 2 + token), (0, None), "parked {token}");
    }
    let parked = rig.cells[1].plane.shared.scan.gauges();
    assert_eq!(parked.paced_waits, QL_SCAN_PARKED_MAX as u64);
    assert!(parked.parked_bytes >= (QL_SCAN_PARKED_MAX * documents.len()) as u64, "{parked:?}");
    let (_, busy) = scan_staged(&rig, &documents, 99);
    let busy = busy.expect("answered at once");
    let nz = |n| core::num::NonZeroU32::new(n).expect("nonzero");
    let reply = decode_scan_reply(&busy, inf_query::limits::QL_SCAN_QUOTA, nz(1)).expect("read");
    let read = (reply.end, reply.next, reply.body.len());
    assert_eq!(read, (ScanEnd::Busy, None, 0), "the 65th: Busy");
    assert_eq!(rig.cells[1].plane.shared.scan.gauges().parked_refusals, 1);
    let legs = rig.cells[1].plane.shared.scan.gauges().legs;
    for _ in 0..=QL_SCAN_PARKED_MAX {
        rig.clock.advance(QL_SCAN_TOKEN_INTERVAL);
        rig.rounds(1);
    }
    let after = rig.cells[1].plane.shared.scan.gauges();
    assert_eq!(after.legs - legs, QL_SCAN_PARKED_MAX as u64, "each parked leg walked once");
    assert_eq!(after.parked_bytes, 0, "a walked leg's bytes leave the gauge");
}

/// A scan leg's program is read inside its pace's walk alone: bytes that are
/// no program are refused where a token walks them, park unread behind it,
/// are refused at their turn's fire, each with its reply to the cell that
/// sent it, and at a full parked set answer `Busy`, so a leg the pace has not
/// started costs its cell no reading. No statement of the sender's awaits
/// these legs' tokens, so its fabric counts each reply it meets as an orphan.
#[test]
fn a_scan_legs_program_is_read_by_its_walk_alone() {
    use crate::limits::{QL_SCAN_PARKED_MAX, QL_SCAN_TOKEN_INTERVAL};
    let (mut rig, _) = scan_rig(1);
    let shared = Rc::clone(&rig.cells[1].plane.shared);
    let unread: &[u8] = b"no program";
    assert_eq!(scan_leg(&rig, unread, None, (2_048, 1)), None, "refused by its walk");
    for token in 0..QL_SCAN_PARKED_MAX as u64 {
        assert_eq!(scan_staged(&rig, unread, 2 + token), (0, None), "parked unread {token}");
    }
    let (_, busy) = scan_staged(&rig, unread, 99);
    assert!(busy.is_some(), "a full parked set answers before the program is read");
    let legs = shared.scan.gauges().legs;
    let replies = |rig: &Rig| rig.cells[0].plane.fabric_stats().orphan_replies;
    let before = replies(&rig);
    for _ in 0..=QL_SCAN_PARKED_MAX {
        rig.clock.advance(QL_SCAN_TOKEN_INTERVAL);
        rig.rounds(1);
    }
    // The last fire's reply lands at its sender's next round.
    rig.rounds(1);
    let answered = replies(&rig) - before;
    assert_eq!(answered, QL_SCAN_PARKED_MAX as u64, "each refusal's reply reached its sender");
    let after = shared.scan.gauges();
    assert_eq!((after.legs - legs, after.parked_bytes), (0, 0), "refused at their turns");
}

/// `n` documents `{"v":i}` on keys cell 1 owns.
fn scan_rig(n: usize) -> (Rig, Vec<Vec<u8>>) {
    let rig = Rig::new(2);
    let keys: Vec<Vec<u8>> = (0..n).map(|i| key_on(&rig, &format!("w{i}-"), 1)).collect();
    let never = Nanos(u64::MAX / 2);
    for (i, key) in keys.iter().enumerate() {
        set_until(&rig, key, &format!(r#"{{"v":{i}}}"#), never);
    }
    (rig, keys)
}

/// A scan leg walks its cell's record table (ADR-0237 A2.2): a documents
/// leg answers each record once across its legs, each leg's `next` the
/// next one's `at`; a count leg its counts. Each pairing off A2.2's rows is
/// the peer's protocol refusal, `None`, read before anything is walked.
#[test]
fn a_peer_scan_leg_walks_its_table_once_and_refuses_off_its_rows() {
    use inf_fabric::{ScanEnd, ScanPosition, decode_scan_count_reply, decode_scan_reply};
    let (rig, keys) = scan_rig(3);
    let nz = |n| core::num::NonZeroU32::new(n).expect("nonzero");
    let documents = scan_program(Projection::Documents);
    let count = scan_program(Projection::Count);
    let whole = scan_leg(&rig, &documents, None, (2_048, 100)).expect("a reply");
    let whole = decode_scan_reply(&whole, nz(2_048), nz(100)).expect("the codec reads it");
    assert_eq!((whole.end, whole.next, whole.body.len()), (ScanEnd::Exhausted, None, 3));
    let (mut seen, mut at, mut legs) = (Vec::new(), None, 0);
    loop {
        legs += 1;
        let bytes = scan_leg(&rig, &documents, at, (2_048, 1)).expect("a reply");
        let reply = decode_scan_reply(&bytes, nz(2_048), nz(1)).expect("read");
        seen.extend(reply.body.iter().map(|item| item.pk.to_vec()));
        at = reply.next;
        if reply.end == ScanEnd::Exhausted {
            break;
        }
        assert!(legs < 10, "every leg moves");
    }
    seen.sort();
    let mut want = keys.clone();
    want.sort();
    assert_eq!(seen, want, "each record once across its legs");
    let counted = scan_leg(&rig, &count, None, (2_048, 0)).expect("a reply");
    let counted = decode_scan_count_reply(&counted, nz(2_048)).expect("read");
    assert_eq!((counted.body.matched, counted.body.examined), (3, 3));
    let off = [
        (&documents, None, (16, 100), "work under a group's"),
        (&documents, None, (2_049, 100), "work over the quota"),
        (&documents, None, (2_048, 1_001), "items over the page's"),
        (&documents, None, (2_048, 0), "a documents program on a count leg"),
        (&count, None, (2_048, 1), "a count program on a documents leg"),
    ];
    for (program, at, bounds, why) in off {
        assert_eq!(scan_leg(&rig, program, at, bounds), None, "{why}");
    }
    let range = program(Projection::Documents, 1);
    assert_eq!(scan_leg(&rig, &range, None, (2_048, 1)), None, "a program that is no scan");
    let instance = core::num::NonZeroU64::MIN;
    let slot = ScanPosition::InGroup { instance, home: 0, epoch: 0, stride: 0, slot: 16 };
    assert_eq!(scan_leg(&rig, &documents, Some(slot), (2_048, 1)), None, "a slot past a group");
}

/// A position the live table did not issue restarts its statement with
/// nothing read (ADR-0141 A1.2; ADR-0241 D4.1): another instance, an
/// in-group position at another epoch, a stride past the live mask.
#[test]
fn a_peer_scan_leg_at_a_position_not_the_tables_answers_restart_reading_nothing() {
    use inf_fabric::{ScanEnd, ScanPosition, decode_scan_reply};
    let (rig, _) = scan_rig(3);
    let nz = |n| core::num::NonZeroU32::new(n).expect("nonzero");
    let documents = scan_program(Projection::Documents);
    let first = scan_leg(&rig, &documents, None, (2_048, 1)).expect("a reply");
    let first = decode_scan_reply(&first, nz(2_048), nz(1)).expect("read");
    let (instance, home, epoch, stride, slot) = match first.next.expect("a budget's next") {
        ScanPosition::Boundary { instance, home } => (instance, home, 0, 0, 0),
        ScanPosition::InGroup { instance, home, epoch, stride, slot } => {
            (instance, home, epoch, stride, slot)
        }
    };
    let other = instance.checked_add(1).expect("a stamp under the maximum");
    let positions = [
        ScanPosition::Boundary { instance: other, home },
        ScanPosition::InGroup { instance, home, epoch: epoch + 1, stride, slot },
        ScanPosition::InGroup { instance, home, epoch, stride: u32::MAX, slot },
    ];
    for at in positions {
        let bytes = scan_leg(&rig, &documents, Some(at), (2_048, 1)).expect("a reply");
        let reply = decode_scan_reply(&bytes, nz(2_048), nz(1)).expect("read");
        assert_eq!(
            (reply.end, reply.next, reply.body.len()),
            (ScanEnd::Restart, None, 0),
            "{at:?}"
        );
    }
}

/// D8.2's `Scan` row (ADR-0237 A2): a scan page's stub is fetched at
/// `(b"", pk)` on its owner and judged now, as a point: found, its one item;
/// absent or expired, nothing; not a document, its position alone. A `Scan`
/// fetch with no `at`, a key in `at`, a count program, or off its owner is
/// the peer's refusal. The plant `inf_canary_ql_scan_fetch_refused` refuses
/// the row: the found stub answers `None`, red.
#[test]
fn a_scan_pages_stub_is_fetched_as_a_point_on_its_owner() {
    use inf_fabric::{LegPosition, QueryLeg, decode_fetch_reply};
    let (rig, keys) = scan_rig(1);
    let deadline = Nanos(rig.clock.now().0 + 10_000_000);
    let (gone, string, theirs) = (key_on(&rig, "g", 1), key_on(&rig, "s", 1), key_on(&rig, "t", 0));
    let expired = key_on(&rig, "e", 1);
    set_until(&rig, &string, "hello", Nanos(u64::MAX / 2));
    set_until(&rig, &expired, r#"{"v":1}"#, deadline);
    let documents = scan_program(Projection::Documents);
    let fetch = |program: &[u8], key: &'static [u8], pk: &[u8]| {
        answered(&rig, QueryLeg::Fetch { program, at: Some(LegPosition { key, pk }) })
    };
    let at = LegPosition { key: b"", pk: &keys[0] };
    let found = fetch(&documents, b"", &keys[0]).expect("the row is served");
    let page = decode_fetch_reply(&found, at).expect("one record at its position");
    assert_eq!((page.end, page.items.len()), (LegEnd::Exhausted, 1), "found");
    assert_eq!(fetch(&documents, b"", &gone).expect("a page"), b"\x00\x00\x00", "absent");
    let not_doc = fetch(&documents, b"", &string).expect("a page");
    let page = decode_fetch_reply(&not_doc, LegPosition { key: b"", pk: &string }).expect("a page");
    assert_eq!(page.items.len(), 0, "not a document: rejected");
    let shared = &rig.cells[1].plane.shared;
    let before = shared.now.replace(Nanos(deadline.0 + 1_000_000));
    let past = fetch(&documents, b"", &expired);
    shared.now.set(before);
    assert_eq!(past.expect("a page"), b"\x00\x00\x00", "expired: absent at the read");
    let none = answered(&rig, QueryLeg::Fetch { program: &documents, at: None });
    assert_eq!(none, None, "a scan fetch with no record");
    assert_eq!(fetch(&documents, b"k", &keys[0]), None, "a key in its at");
    assert_eq!(fetch(&scan_program(Projection::Count), b"", &keys[0]), None, "a count program");
    assert_eq!(fetch(&documents, b"", &theirs), None, "off its owner");
}

/// D8.2's `Scan` row judges a stub's record by the residual now (ADR-0237
/// D8.3): a live document the residual refuses is rejected, no item, as a
/// point's is; the same record under a residual it meets is found, the
/// control. Red with the row's residual dropped.
#[test]
fn a_scan_pages_stub_the_residual_refuses_now_is_rejected() {
    use inf_fabric::{LegPosition, QueryLeg, decode_fetch_reply};
    use inf_query::predicate::{CmpOp, Constant, Predicate, encode as encode_predicate};
    let (rig, keys) = scan_rig(1);
    let gated = |at_least: i64| {
        let path = inf_doc::path::compile(b"$.v").expect("path");
        let residual = Predicate::Cmp { op: CmpOp::Ge, path, constant: Constant::I64(at_least) };
        let residual = Some(encode_predicate(&residual).expect("a predicate"));
        let (projection, step) = (Projection::Documents, AccessStep::Scan);
        let access = Access { ns: NsId(0), projection, limit: None, step, residual };
        encode(&access).expect("a valid program").as_bytes().to_vec()
    };
    let at = LegPosition { key: b"", pk: &keys[0] };
    for (at_least, items) in [(0, 1), (1, 0)] {
        let program = gated(at_least);
        let leg = QueryLeg::Fetch { program: &program, at: Some(at) };
        let bytes = answered(&rig, leg).expect("the row is served");
        let page = decode_fetch_reply(&bytes, at).expect("one record at its position");
        assert_eq!((page.end, page.items.len()), (LegEnd::Exhausted, items), "v >= {at_least}");
    }
}

use crate::json::path_limit_charges::{self as charges, Leg};

/// A named namespace `id` on cell 1 of `rig`, created at `limit`, holding
/// [`charges::ql_document`] under `key`, and a `$.price` `f64` index of its
/// own `Ready` and converged over it: the index's id is the namespace's.
fn limited_ns(rig: &Rig, id: u32, limit: u64, key: &[u8]) {
    let census = inf_foundation::bounded::CapCensus::new(CellId(1)).0;
    let now = rig.clock.now();
    let mut ks = rig.cells[1].plane.shared.store.borrow_mut();
    let spec = inf_store::NsSpec {
        id: NsId(id),
        name: format!("lim{id}").into_bytes(),
        mode: inf_store::NsMode::Memory,
        fsync: None,
        policy: None,
        maxmemory: None,
        tier: None,
        path_entries_max: Some(inf_store::PathEntriesMax::new(limit).expect("in range")),
    };
    ks.ns_create(spec, &census).expect("a namespace");
    let doc = JsonParser::new().parse(charges::ql_document(1).as_bytes()).expect("json");
    let doc = CanonicalDoc::validate(&doc).expect("canonical");
    let set = ks.ns_store_mut(NsId(id)).expect("the store").json_set(
        key,
        &doc,
        JsonSetOptions::default(),
        now,
    );
    set.expect("set");
    let index = IndexId(id);
    let program = compile(charges::QL_INDEX_PATH.as_bytes()).expect("path").as_bytes().to_vec();
    let (name, key_type, state) = (b"by-price".to_vec(), IndexKeyType::F64, IndexState::Declared);
    let spec = IndexSpec { id: index, generation: 1, ns: NsId(id), name, program, key_type, state };
    ks.idx_create(spec).expect("declare");
    ks.idx_set_catalog_state(index, IndexState::Backfilling).expect("edge");
    ks.idx_set_catalog_state(index, IndexState::Ready).expect("edge");
    ks.idx_set_converged(NsId(id), index);
    let binding = IndexBinding { id: index, generation: 1 };
    let entry_ref = ks.with_index(NsId(id), binding, Nanos(0), |view| view.entry_ref_of(key));
    let entry_ref = entry_ref.expect("serving").expect("the copy exists");
    let mut price = IndexKeyBuf::new();
    index_key_encode(IndexKeyType::F64, IndexScalar::F64(1.0), &mut price).expect("f64");
    ks.idx_tree_insert(NsId(id), index, price.as_bytes(), entry_ref)
        .expect("attached")
        .expect("put");
}

/// `leg`'s program over namespace `id`, its residual the table's
/// [`charges::QL_RESIDUAL`], compiled here as the statement compiles it.
fn limited_program(leg: Leg, id: u32, key: &[u8]) -> Vec<u8> {
    use inf_query::predicate::{CmpOp, Constant, Predicate};
    let path = compile(b"$.a[*]").expect("path");
    let residual = Predicate::Cmp { op: CmpOp::Eq, path, constant: Constant::I64(1) };
    let residual = Some(inf_query::predicate::encode(&residual).expect("a residual"));
    let projection = match leg {
        Leg::PointPage | Leg::RangePage | Leg::ScanPage => Projection::Documents,
        Leg::PointCount | Leg::RangeCount | Leg::ScanCount => Projection::Count,
    };
    let step = match leg {
        Leg::PointPage | Leg::PointCount => AccessStep::PkGet { key: key.to_vec() },
        Leg::RangePage | Leg::RangeCount => AccessStep::IndexRange {
            index: IndexId(id),
            generation: 1,
            key_type: IndexKeyType::F64,
            lo: RangeEdge::Unbounded,
            hi: RangeEdge::Unbounded,
        },
        Leg::ScanPage | Leg::ScanCount => AccessStep::Scan,
    };
    let access = Access { ns: NsId(id), projection, limit: None, step, residual };
    encode(&access).expect("a valid program").as_bytes().to_vec()
}

/// `leg` over a new namespace of cell 1 created at `limit`: its reply.
fn leg_at(rig: &Rig, id: u32, limit: u64, leg: Leg) -> Vec<u8> {
    use inf_fabric::QueryLeg;
    let key = key_on(rig, "q", 1);
    limited_ns(rig, id, limit, &key);
    let program = limited_program(leg, id, &key);
    let one = core::num::NonZeroU32::new(1).expect("one");
    let ten = core::num::NonZeroU32::new(10).expect("ten");
    let quota = inf_query::limits::QL_SCAN_QUOTA;
    let reply = match leg {
        Leg::PointPage => answered(rig, QueryLeg::Fetch { program: &program, at: None }),
        Leg::PointCount => {
            answered(rig, QueryLeg::Count { program: &program, resume: None, bound: one })
        }
        Leg::RangePage => {
            let leg = QueryLeg::Range { program: &program, resume: None, items: ten, limit: None };
            answered(rig, leg)
        }
        Leg::RangeCount => {
            answered(rig, QueryLeg::Count { program: &program, resume: None, bound: quota })
        }
        Leg::ScanPage => {
            past_any_push(rig);
            scan_leg(rig, &program, None, (quota.get(), ten.get()))
        }
        Leg::ScanCount => {
            past_any_push(rig);
            scan_leg(rig, &program, None, (quota.get(), 0))
        }
    };
    unstamped(leg, &reply.expect("a leg's reply"), ten)
}

/// Moves cell 1's clock past any token a scan leg before this one pushed,
/// so this leg walks rather than parks. A leg past its quota moves the next
/// token an interval for each quota past the first, on its error as on its
/// answer (ADR-0241 A2.1), and it spends at most its program's reading, its
/// group and slot, a record's whole cap and the meter's whole limit, each
/// step counted here as a unit, which is more than the reading adds.
fn past_any_push(rig: &Rig) {
    use inf_query::limits::{QL_PREDICATE_FUEL, QL_SCAN_QUOTA};
    let units = QL_PREDICATE_FUEL.saturating_add(inf_doc::limits::PATH_WALK_ENTRIES_MAX);
    let intervals = units.saturating_add(2).div_ceil(u64::from(QL_SCAN_QUOTA.get()));
    let push = crate::limits::QL_SCAN_TOKEN_INTERVAL.0.saturating_mul(intervals);
    let shared = &rig.cells[1].plane.shared;
    shared.now.set(shared.now.get().saturating_add(inf_foundation::time::Nanos(push)));
}

/// A leg's reply with a scan position's table stamp read as one. The stamp
/// names the namespace's own table (ADR-0245 D5), so two namespaces whose
/// legs answer alike differ there, and a scan leg whose record spends past
/// its work ends at a position (ADR-0245 D7.6). Any other reply, a
/// statement's error among them, is returned as it is. `items`: what a
/// scan page leg was sent.
fn unstamped(leg: Leg, reply: &[u8], items: core::num::NonZeroU32) -> Vec<u8> {
    use inf_fabric::{ScanPosition, decode_scan_count_reply, decode_scan_reply, encode_scan_reply};
    let one = core::num::NonZeroU64::MIN;
    let stamped_one = |next: Option<ScanPosition>| {
        next.map(|at| match at {
            ScanPosition::Boundary { home, .. } => ScanPosition::Boundary { instance: one, home },
            ScanPosition::InGroup { home, epoch, stride, slot, .. } => {
                ScanPosition::InGroup { instance: one, home, epoch, stride, slot }
            }
        })
    };
    let quota = inf_query::limits::QL_SCAN_QUOTA;
    let mut out = Vec::new();
    match leg {
        Leg::PointPage | Leg::PointCount | Leg::RangePage | Leg::RangeCount => {
            out.extend_from_slice(reply);
        }
        Leg::ScanPage => match decode_scan_reply(reply, quota, items) {
            Ok(mut page) => {
                page.next = stamped_one(page.next);
                encode_scan_reply(&page, &mut out);
            }
            Err(_) => out.extend_from_slice(reply),
        },
        Leg::ScanCount => match decode_scan_count_reply(reply, quota) {
            Ok(mut count) => {
                count.next = stamped_one(count.next);
                encode_scan_reply(&count, &mut out);
            }
            Err(_) => out.extend_from_slice(reply),
        },
    }
    out
}

/// ADR-0244 D1, OD-3 (a): every `INF.QL` leg start meters at its
/// namespace's path entry limit on its cell. Each row's V is read as the
/// least limit at which its leg answers as at the ceiling (a search over
/// fresh namespaces), and held equal to the table's, which the binary's
/// rows read: at V the leg answers as at the ceiling, at V − 1 the leg's
/// spent line, which no other refusal answers.
#[test]
fn every_ql_leg_meters_at_its_namespaces_limit() {
    let ceiling = inf_doc::limits::PATH_WALK_ENTRIES_MAX;
    let spent = b"path examined too many entries";
    let is_spent = |bytes: &[u8]| bytes.windows(spent.len()).any(|w| w == spent);
    let legs = [Leg::PointPage, Leg::PointCount, Leg::RangePage, Leg::RangeCount];
    let legs = [legs.as_slice(), &[Leg::ScanPage, Leg::ScanCount]].concat();
    let rows: Vec<Leg> = charges::QL_CHARGES.iter().map(|row| row.leg).collect();
    assert_eq!(rows, legs, "one row a leg start, in the table's order");
    let mut measured = Vec::new();
    for row in charges::QL_CHARGES {
        let rig = Rig::new(2);
        let mut id = 15;
        let mut at = |limit: u64| {
            id += 1;
            leg_at(&rig, id, limit, row.leg)
        };
        let open = at(ceiling);
        assert!(!is_spent(&open), "VACUOUS: {:?} answers at the ceiling", row.leg);
        let (mut low, mut high) = (1, ceiling);
        while low < high {
            let mid = low + (high - low) / 2;
            if at(mid) == open { high = mid } else { low = mid + 1 }
        }
        let v = low;
        assert!(v >= 2, "{:?}: no limit binds the leg, V = {v}", row.leg);
        let elements = u64::try_from(charges::QL_ELEMENTS).expect("few");
        assert!(v >= elements, "VACUOUS: {:?}'s residual reads the array, V = {v}", row.leg);
        assert_eq!(at(v), open, "{:?} at V answers as at the ceiling", row.leg);
        let below = at(v - 1);
        assert!(is_spent(&below), "{:?} at V - 1 answers the leg's spent line", row.leg);
        measured.push((row.leg, v));
    }
    let drift: Vec<_> = measured
        .iter()
        .zip(charges::QL_CHARGES)
        .filter(|((_, v), row)| *v != row.entries)
        .collect();
    assert!(drift.is_empty(), "the table's V drifts from the legs: {measured:?}");
}
