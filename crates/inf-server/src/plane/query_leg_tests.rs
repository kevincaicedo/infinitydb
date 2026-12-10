//! A peer's `QueryOp` leg through the fabric arm (ADR-0141 D3, D4): its
//! page in the leg reply's bytes, the codec's decoder the reader, and a
//! program that is no documents range refused, never read.

use inf_doc::path::compile;
use inf_doc::{CanonicalDoc, JsonParser};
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
    ks.idx_registry_mut().set_catalog_state(ID, IndexState::Backfilling).expect("edge");
    ks.idx_registry_mut().set_catalog_state(ID, IndexState::Ready).expect("edge");
    ks.idx_set_converged(NsId(0), ID);
    let binding = IndexBinding { id: ID, generation: 1 };
    for (key, v) in docs {
        // The entry's ref is the cell's keyed hash of its key, as the view
        // derives a position's.
        let entry_ref = ks.with_index(NsId(0), binding, 0, |view| view.entry_ref_of(key));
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
    let leg = inf_fabric::QueryLeg::Range { program, resume: None, items: 10, limit: None };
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
