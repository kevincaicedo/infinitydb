#![allow(
    clippy::disallowed_types,
    reason = "test target: std containers in test code, outside cell code (ADR-0163 D2)"
)]
//! A read of an index (ADR-0215 D5): the
//! gate `Keyspace::with_index` and the resolver.
//!
//! Collisions are real: 48-byte keys under the collision prefix hash their
//! first 32 bytes only (`collision-oracle`), so aliases share one ref. The
//! documents are written before the index is declared and the entries put
//! in by hand, so no maintenance runs: each row's tree is exactly what it
//! names, a missed removal included. The oracle is the row's own list of
//! `(pk, value)`: what each entry must resolve to.

#![cfg(feature = "doc")]

#[path = "../../../tests/crash-matrix/receipt.rs"]
mod receipt;

use inf_doc::path::compile;
use inf_doc::{CanonicalDoc, JsonParser};
use inf_foundation::time::Nanos;
use inf_store::limits::QL_ALIAS_LOG_INTERVAL_MS;
use inf_store::{
    AliasLimit, COLLISION_KEY_PREFIX, IdxMaintRefusal, IndexBindError, IndexBinding, IndexId,
    IndexKeyBuf, IndexKeyType, IndexReadRefusal, IndexScalar, IndexSpec, IndexState,
    JsonSetOptions, KeyHasher, Keyspace, NsId, OrderedCursor, PkRef, Resolved, StoreConfig,
    index_key_encode,
};

const NS: NsId = NsId(0);
const ID: IndexId = IndexId(1);
const GENERATION: u64 = 1;
const BINDING: IndexBinding = IndexBinding { id: ID, generation: GENERATION };
const T0: Nanos = Nanos(1_000_000_000);

fn alias_key(tag: u64, member: u8) -> [u8; 48] {
    let mut out = [0u8; 48];
    out[..16].copy_from_slice(COLLISION_KEY_PREFIX);
    out[16..24].copy_from_slice(&tag.wrapping_mul(0x9E37_79B9_7F4A_7C15).to_le_bytes());
    out[24..32].copy_from_slice(&tag.to_le_bytes());
    out[32..].copy_from_slice(&[member; 16]);
    out
}

fn enc(v: i64) -> Vec<u8> {
    let mut buf = IndexKeyBuf::new();
    index_key_encode(IndexKeyType::I64, IndexScalar::I64(v), &mut buf).expect("i64");
    buf.as_bytes().to_vec()
}

fn pk_ref(key: &[u8]) -> PkRef {
    PkRef::from_key_hash(KeyHasher::default().hash(key))
}

/// The documents `(pk, v)` written, then a `$.v` index declared `Ready`
/// and converged with an empty tree.
fn fixture(docs: &[(&[u8], i64)]) -> Keyspace {
    let mut ks = declared(docs);
    ks.idx_set_converged(NS, ID);
    ks
}

/// `fixture` with the copy on this cell queued, its walk not begun.
fn declared(docs: &[(&[u8], i64)]) -> Keyspace {
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    for (key, v) in docs {
        let idoc = JsonParser::new().parse(format!(r#"{{"v":{v}}}"#).as_bytes()).expect("json");
        let doc = CanonicalDoc::validate(&idoc).expect("canonical");
        let set = ks.db_mut(0).json_set(key, &doc, JsonSetOptions::default(), T0);
        set.expect("a store with no index takes any write");
    }
    let program = compile(b"$.v").expect("valid path").as_bytes().to_vec();
    ks.idx_create(IndexSpec {
        id: ID,
        generation: GENERATION,
        ns: NS,
        name: b"by-v".to_vec(),
        program,
        key_type: IndexKeyType::I64,
        state: IndexState::Declared,
    })
    .expect("declare");
    ks.idx_registry_mut().set_catalog_state(ID, IndexState::Backfilling).expect("edge");
    ks.idx_registry_mut().set_catalog_state(ID, IndexState::Ready).expect("edge");
    ks
}

fn entry(ks: &mut Keyspace, v: i64, pk: &[u8]) {
    let put = ks.idx_tree_insert(NS, ID, &enc(v), pk_ref(pk)).expect("attached");
    put.expect("the tree takes the entry");
}

/// Every entry of the tree, each resolved: `Ok` its members' keys, or the
/// refusal the gate answered.
fn read_all(ks: &mut Keyspace, now_ms: u64) -> Result<Vec<Vec<Vec<u8>>>, IndexReadRefusal> {
    #[allow(clippy::disallowed_methods, reason = "test: one meter a read, as a command's")]
    let mut meter = inf_doc::path::EntryMeter::with_limit(1 << 22);
    let read = ks.with_index(NS, BINDING, Nanos(now_ms * 1_000_000), |view| {
        let mut out = Vec::new();
        let mut cursor = OrderedCursor::from_start();
        while let Some((key, entry_ref)) = view.tree().cursor_next(&mut cursor) {
            let key = key.to_vec();
            match view.resolve(&key, entry_ref, &mut meter).expect("fuel") {
                Resolved::Members(members) => {
                    out.push(members.iter().map(|m| m.key().to_vec()).collect());
                }
                Resolved::Empty | Resolved::Over(_) => break,
            }
        }
        out
    });
    read.map(|read| read.expect("the store and its copy exist"))
}

#[test]
fn each_entry_resolves_to_the_one_document_that_holds_it() {
    let (a, b) = (b"doc:a".as_slice(), b"doc:b".as_slice());
    let mut ks = fixture(&[(a, 1), (b, 2)]);
    entry(&mut ks, 1, a);
    entry(&mut ks, 2, b);
    assert_eq!(read_all(&mut ks, 0), Ok(vec![vec![a.to_vec()], vec![b.to_vec()]]));
}

#[test]
fn two_aliases_of_one_value_are_one_entry_resolved_in_key_order() {
    let (x, y) = (alias_key(7, 2), alias_key(7, 1));
    let mut ks = fixture(&[(&x, 5), (&y, 5)]);
    entry(&mut ks, 5, &x);
    // One entry denotes both, ordered by the full primary key (ADR-0141 D2).
    assert_eq!(read_all(&mut ks, 0), Ok(vec![vec![y.to_vec(), x.to_vec()]]));
}

/// The resolver's identity rule: with two values, each entry is its
/// holder's alone, never the first hash match's.
#[test]
fn two_aliases_of_two_values_resolve_each_to_its_own_holder() {
    let (x, y) = (alias_key(9, 1), alias_key(9, 2));
    let mut ks = fixture(&[(&x, 3), (&y, 4)]);
    entry(&mut ks, 3, &x);
    entry(&mut ks, 4, &y);
    let read = read_all(&mut ks, 0);
    assert_eq!(read, Ok(vec![vec![x.to_vec()], vec![y.to_vec()]]), "each entry its holder's");
}

/// An entry no record holds: the read refuses with the window's
/// reply, and the index closes on this cell with its rebuild asked for, so
/// the next read is refused before any entry is read.
#[test]
fn an_entry_with_no_member_refuses_and_closes_the_index() {
    let a = b"doc:a".as_slice();
    let mut ks = fixture(&[(a, 1)]);
    entry(&mut ks, 1, a);
    entry(&mut ks, 2, b"doc:gone");
    let busy = Err(IndexReadRefusal::Window(IdxMaintRefusal::RebuildWindowWalking));
    assert_eq!(read_all(&mut ks, 0), busy, "the stale entry refuses the read");
    let counters = ks.idx_counters(NS, ID).expect("attached");
    assert_eq!(counters.stale_reads, 1);
    assert_eq!(ks.idx_rebuild_request(NS, ID), Some(inf_store::RebuildRequest::Asked));
    let mut ran = false;
    let again = ks.with_index(NS, BINDING, Nanos(0), |_| ran = true);
    assert_eq!(again, Err(IndexReadRefusal::Window(IdxMaintRefusal::RebuildWindowWalking)));
    assert!(!ran, "a closed index is refused before its tree is read");
}

/// The gate reads the cell's state first: a copy still walking is
/// refused before its tree is read.
#[test]
fn a_copy_that_does_not_serve_is_refused_before_its_tree_is_read() {
    let mut ks = declared(&[]);
    let mut ran = false;
    let read = ks.with_index(NS, BINDING, Nanos(0), |_| ran = true);
    let busy = Err(IndexReadRefusal::Window(IdxMaintRefusal::RebuildWindowWalking));
    assert_eq!(read, busy, "a walking copy refuses");
    assert!(!ran, "the closure never ran");
}

#[test]
fn a_stale_binding_is_refused_before_the_cell_is_read() {
    let mut ks = fixture(&[]);
    let stale = IndexBinding { id: ID, generation: GENERATION + 1 };
    let read = ks.with_index(NS, stale, Nanos(0), |_| ());
    let bound = IndexBindError::StaleGeneration { bound: GENERATION + 1, current: GENERATION };
    assert_eq!(read, Err(IndexReadRefusal::Binding(bound)));
}

/// A ninth member: the read refuses `LimitReached`, the index stays
/// open and nothing rebuilds; each read counts; one log line an interval.
#[test]
fn an_alias_walk_past_a_limit_refuses_and_closes_nothing() {
    let keys: Vec<[u8; 48]> = (0..9).map(|m| alias_key(11, m)).collect();
    let docs: Vec<(&[u8], i64)> = keys.iter().map(|k| (k.as_slice(), 6)).collect();
    let mut ks = fixture(&docs);
    entry(&mut ks, 6, &keys[0]);
    let over = |log| Err(IndexReadRefusal::AliasOver { limit: AliasLimit::Members, log });
    let walk_over = ks.idx_counters_total().alias_walk_over;
    assert_eq!(read_all(&mut ks, 1_000), over(true), "the first read logs");
    assert_eq!(read_all(&mut ks, 1_000 + QL_ALIAS_LOG_INTERVAL_MS - 1), over(false));
    assert_eq!(read_all(&mut ks, 1_000 + QL_ALIAS_LOG_INTERVAL_MS), over(true));
    let counters = ks.idx_counters(NS, ID).expect("attached");
    assert_eq!(counters.alias_over_reads_members, 3, "one a read");
    assert_eq!(counters.alias_over_reads_groups + counters.alias_over_reads_rehashes, 0);
    assert_eq!(ks.idx_counters_total().alias_walk_over, walk_over + 3);
    assert_eq!(counters.stale_reads, 0);
    assert_eq!(ks.idx_rebuild_request(NS, ID), Some(inf_store::RebuildRequest::None));
    let open = ks.with_index(NS, BINDING, Nanos(0), |_| ());
    assert_eq!(open, Ok(Some(())), "the index stays open");
}

/// A tree-form record whose freeze into a leg's frame fails once its bytes
/// are written is cut back, by the freeze's own error path, to the frame's
/// length before the call, and the store's error answered: the bytes before
/// it stay, none of it does (fault point `idx_leg_freeze_fail`). The point
/// is the leg's alone: armed, a command's freeze of the record passes it.
#[test]
fn a_freeze_that_fails_into_a_frame_cuts_the_frame_back() {
    use inf_foundation::fault::{self, FaultSpec};
    let mut ks = fixture(&[(b"a", 1)]);
    assert!(ks.db_mut(0).json_morph(b"a", T0).expect("morph"), "tree form");
    entry(&mut ks, 1, b"a");
    #[allow(clippy::disallowed_methods, reason = "test: one meter a read, as a command's")]
    let mut meter = inf_doc::path::EntryMeter::with_limit(1 << 22);
    let mut write = |armed: bool| {
        if armed {
            fault::arm(inf_store::fault::IDX_LEG_FREEZE_FAIL, FaultSpec::Nth(1));
        }
        let read = ks.with_index(NS, BINDING, Nanos(0), |view| {
            let key = enc(1);
            let members = match view.resolve(&key, pk_ref(b"a"), &mut meter).expect("fuel") {
                Resolved::Members(members) => members,
                Resolved::Empty | Resolved::Over(_) => panic!("the entry holds its record"),
            };
            let member = members.iter().next().expect("one record");
            let mut frame = b"earlier".to_vec();
            let mut scratch = inf_doc::FreezeScratch::default();
            let written = view.write_stored(&member, &mut frame, &mut scratch);
            (written, frame)
        });
        fault::disarm(inf_store::fault::IDX_LEG_FREEZE_FAIL);
        read.expect("serves").expect("the store and its copy exist")
    };
    let (written, frame) = write(false);
    assert_eq!(written, Ok(()));
    assert!(frame.len() > b"earlier".len(), "the freeze wrote the record");
    let (failed, frame) = write(true);
    assert_eq!(failed, Err(inf_store::OpError::TooLarge), "the freeze failed past its bound");
    assert_eq!(frame, b"earlier", "the frame is cut back to its bytes before the call");
    fault::arm(inf_store::fault::IDX_LEG_FREEZE_FAIL, FaultSpec::Always);
    let frozen = ks.db_mut(0).json_freeze(b"a", T0);
    let fired = fault::fired(inf_store::fault::IDX_LEG_FREEZE_FAIL);
    fault::disarm(inf_store::fault::IDX_LEG_FREEZE_FAIL);
    assert_eq!(fired, 0, "a command's freeze does not reach the leg's point");
    assert!(matches!(frozen, Ok(Some(_))), "and freezes the record whole");
    receipt::verified("idx_leg_freeze_fail", "freeze-fail-cuts-frame-back");
}

/// The leg's freeze point fires only where its bound is read, a tree-form
/// record's freeze: armed, an inline record's leg write copies its bytes,
/// succeeds, and leaves the point unfired, so a plant counted as engaged
/// is one that failed a write.
#[test]
fn the_freeze_point_passes_a_record_that_is_not_a_tree() {
    use inf_foundation::fault::{self, FaultSpec};
    let mut ks = fixture(&[(b"a", 1)]);
    entry(&mut ks, 1, b"a");
    #[allow(clippy::disallowed_methods, reason = "test: one meter a read, as a command's")]
    let mut meter = inf_doc::path::EntryMeter::with_limit(1 << 22);
    fault::arm(inf_store::fault::IDX_LEG_FREEZE_FAIL, FaultSpec::Always);
    let read = ks.with_index(NS, BINDING, Nanos(0), |view| {
        let members = match view.resolve(&enc(1), pk_ref(b"a"), &mut meter).expect("fuel") {
            Resolved::Members(members) => members,
            Resolved::Empty | Resolved::Over(_) => panic!("the entry holds its record"),
        };
        let member = members.iter().next().expect("one record");
        let mut frame = Vec::new();
        let mut scratch = inf_doc::FreezeScratch::default();
        let written = view.write_stored(&member, &mut frame, &mut scratch);
        (written, frame.len(), view.stored_len(&member))
    });
    let fired = fault::fired(inf_store::fault::IDX_LEG_FREEZE_FAIL);
    fault::disarm(inf_store::fault::IDX_LEG_FREEZE_FAIL);
    let (written, len, stored) = read.expect("serves").expect("the store and its copy exist");
    assert_eq!(written, Ok(()), "an inline record's bytes are copied, not frozen");
    assert_eq!(len, stored as usize);
    assert_eq!(fired, 0, "the point fired on a write it did not fail");
}
