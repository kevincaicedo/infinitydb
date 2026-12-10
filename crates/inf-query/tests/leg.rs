#![allow(
    clippy::disallowed_types,
    reason = "test target: std containers in test code, outside cell code (ADR-0163 D2)"
)]
//! One leg of an `INF.QL` range on its cell (ADR-0141 D2 to D4, ADR-0142
//! A1.3): matches in T as stored bytes, the frontier `F` at the last record
//! consumed, a match over the allowance ended before or stubbed, an expired
//! record passed, and a resume inside an alias group by its full key.
//!
//! The documents are written before the index is declared and the entries
//! put in by hand, so each tree is exactly what the row names. The oracle is
//! the row's own list of `(pk, value)` and the stored bytes `JSON.SET` took.

use inf_doc::FreezeScratch;
use inf_doc::path::{EntryMeter, compile};
use inf_doc::{CanonicalDoc, JsonParser};
use inf_foundation::CellId;
use inf_foundation::time::Nanos;
use inf_query::access::RangeEdge;
use inf_query::leg::{LegError, LegRequest, LegResume, LegSink, run_leg};
use inf_query::merge::{OrderKey, seek_for};
use inf_query::page::PageEnd;
use inf_store::{
    COLLISION_KEY_PREFIX, IndexBinding, IndexId, IndexKeyBuf, IndexKeyType, IndexScalar, IndexSpec,
    IndexState, JsonSetOptions, KeyHasher, Keyspace, NsId, PkRef, SetExpire, StoreConfig,
    index_key_encode,
};

const NS: NsId = NsId(0);
const ID: IndexId = IndexId(1);
const BINDING: IndexBinding = IndexBinding { id: ID, generation: 1 };
const T0: Nanos = Nanos(1_000_000_000);

fn enc(v: i64) -> Vec<u8> {
    let mut buf = IndexKeyBuf::new();
    index_key_encode(IndexKeyType::I64, IndexScalar::I64(v), &mut buf).expect("i64");
    buf.as_bytes().to_vec()
}

fn alias_key(member: u8) -> Vec<u8> {
    let mut out = vec![0u8; 48];
    out[..16].copy_from_slice(COLLISION_KEY_PREFIX);
    out[16..32].copy_from_slice(&[7; 16]);
    out[32..].copy_from_slice(&[member; 16]);
    out
}

fn idoc(v: i64) -> Vec<u8> {
    JsonParser::new().parse(format!(r#"{{"v":{v}}}"#).as_bytes()).expect("json")
}

/// The documents `(pk, v, deadline)`, a `$.v` index `Ready` and converged,
/// and each document's entry put in by hand.
fn fixture(docs: &[(&[u8], i64, Option<Nanos>)]) -> Keyspace {
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    let mut ks = Keyspace::new(StoreConfig::default(), &census);
    for (key, v, at) in docs {
        let doc = idoc(*v);
        let doc = CanonicalDoc::validate(&doc).expect("canonical");
        let expire = at.map_or(SetExpire::Clear, SetExpire::At);
        let options = JsonSetOptions { expire, ..JsonSetOptions::default() };
        ks.db_mut(0).json_set(key, &doc, options, T0).expect("no index yet");
    }
    let program = compile(b"$.v").expect("valid path").as_bytes().to_vec();
    let (name, key_type, state) = (b"by-v".to_vec(), IndexKeyType::I64, IndexState::Declared);
    let spec = IndexSpec { id: ID, generation: 1, ns: NS, name, program, key_type, state };
    ks.idx_create(spec).expect("declare");
    ks.idx_registry_mut().set_catalog_state(ID, IndexState::Backfilling).expect("edge");
    ks.idx_registry_mut().set_catalog_state(ID, IndexState::Ready).expect("edge");
    ks.idx_set_converged(NS, ID);
    // Aliases of one value share one entry: it is put once.
    let mut put = Vec::new();
    for (key, v, _) in docs {
        let entry = (enc(*v), PkRef::from_key_hash(KeyHasher::default().hash(key)));
        if !put.contains(&entry) {
            ks.idx_tree_insert(NS, ID, &entry.0, entry.1).expect("attached").expect("put");
            put.push(entry);
        }
    }
    ks
}

/// A reply's charge for an item: its three lengths and a byte of framing
/// each, which the codec's measure exceeds; a stub's body is 8 bytes.
fn item_bytes(key: usize, pk: usize, stored: Option<usize>) -> usize {
    key + pk + stored.unwrap_or(8) + 4
}

fn request<'r>(lo: &'r RangeEdge, hi: &'r RangeEdge) -> LegRequest<'r> {
    LegRequest {
        lo,
        hi,
        residual: None,
        resume: None,
        items: 100,
        limit_remaining: None,
        bytes_max: 64 << 10,
        item_bytes,
        now_ms: T0.0 / 1_000_000,
    }
}

/// A match as the test reads it back from its sink.
#[derive(Clone, Debug, PartialEq, Eq)]
enum LegBody {
    Inline(Vec<u8>),
    Stub { stored_len: u64 },
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct LegItem {
    key: Vec<u8>,
    pk: Vec<u8>,
    body: LegBody,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct LegPage {
    end: PageEnd,
    frontier: Frontier,
    items: Vec<LegItem>,
}

/// The test's sink: one frame the store writes every inline match into, as
/// the server's does; each match's bytes are read back from the frame at
/// the next call. `closed` counts closes, which the leg makes exactly once.
#[derive(Default)]
struct Collect {
    frame: Vec<u8>,
    freeze: FreezeScratch,
    open: Option<(Vec<u8>, Vec<u8>, usize)>,
    items: Vec<LegItem>,
    closed: Vec<(PageEnd, Frontier)>,
}

type Frontier = Option<(Vec<u8>, Vec<u8>)>;

impl Collect {
    fn settle(&mut self) {
        if let Some((key, pk, at)) = self.open.take() {
            let body = LegBody::Inline(self.frame[at..].to_vec());
            self.items.push(LegItem { key, pk, body });
        }
    }
}

impl LegSink for Collect {
    fn inline(&mut self, key: &[u8], pk: &[u8], _: usize) -> (&mut Vec<u8>, &mut FreezeScratch) {
        self.settle();
        self.open = Some((key.to_vec(), pk.to_vec(), self.frame.len()));
        (&mut self.frame, &mut self.freeze)
    }

    fn stub(&mut self, key: &[u8], pk: &[u8], stored_len: u64) {
        self.settle();
        let body = LegBody::Stub { stored_len };
        self.items.push(LegItem { key: key.to_vec(), pk: pk.to_vec(), body });
    }

    fn close(&mut self, end: PageEnd, frontier: Option<(&[u8], &[u8])>) {
        self.settle();
        self.closed.push((end, frontier.map(|(k, p)| (k.to_vec(), p.to_vec()))));
    }
}

fn leg(ks: &mut Keyspace, request: &LegRequest<'_>) -> Result<LegPage, LegError> {
    #[allow(clippy::disallowed_methods, reason = "meter: one a leg, as a command's")]
    let mut meter = EntryMeter::new();
    let mut sink = Collect::default();
    let read = ks.with_index(NS, BINDING, request.now_ms, |view| {
        run_leg(view, request, &mut meter, &mut sink)
    });
    read.expect("the binding holds and the copy serves").expect("the store and its copy exist")?;
    assert_eq!(sink.closed.len(), 1, "a leg that answers closes its page once");
    let (end, frontier) = sink.closed.pop().expect("closed once");
    Ok(LegPage { end, frontier, items: sink.items })
}

fn pks(page: &LegPage) -> Vec<Vec<u8>> {
    page.items.iter().map(|item| item.pk.clone()).collect()
}

/// The stored bytes `JSON.SET` took for `{"v":v}`.
fn stored(v: i64) -> Vec<u8> {
    CanonicalDoc::validate(&idoc(v)).expect("canonical").as_bytes().to_vec()
}

#[test]
fn a_leg_buffers_its_matches_in_order_as_stored_bytes() {
    let docs: [(&[u8], i64, Option<Nanos>); 4] =
        [(b"a", 1, None), (b"b", 2, None), (b"c", 3, None), (b"d", 4, None)];
    let mut ks = fixture(&docs);
    let (lo, hi) = (RangeEdge::Included(enc(2)), RangeEdge::Included(enc(3)));
    let page = leg(&mut ks, &request(&lo, &hi)).expect("a page");
    assert_eq!(page.end, PageEnd::Exhausted);
    assert_eq!(pks(&page), vec![b"b".to_vec(), b"c".to_vec()]);
    assert_eq!(page.items[0].body, LegBody::Inline(stored(2)));
    assert_eq!(page.frontier, Some((enc(3), b"c".to_vec())));
}

/// The leg writes every match into one frame, each match's bytes once, in
/// T: the frame is the matches' stored bytes back to back, nothing else.
#[test]
fn a_leg_writes_its_matches_once_into_one_frame() {
    let docs: [(&[u8], i64, Option<Nanos>); 3] =
        [(b"a", 1, None), (b"b", 2, None), (b"c", 3, None)];
    let mut ks = fixture(&docs);
    let (lo, hi) = (RangeEdge::Unbounded, RangeEdge::Unbounded);
    #[allow(clippy::disallowed_methods, reason = "meter: one a leg, as a command's")]
    let mut meter = EntryMeter::new();
    let mut sink = Collect::default();
    let request = request(&lo, &hi);
    let read = ks.with_index(NS, BINDING, request.now_ms, |view| {
        run_leg(view, &request, &mut meter, &mut sink)
    });
    read.expect("serves").expect("exists").expect("a page");
    let expected: Vec<u8> = [stored(1), stored(2), stored(3)].concat();
    assert_eq!(sink.frame, expected, "each match written once, in T, into the one frame");
}

#[test]
fn a_leg_ends_at_its_chunk_or_its_limit() {
    let docs: [(&[u8], i64, Option<Nanos>); 3] =
        [(b"a", 1, None), (b"b", 2, None), (b"c", 3, None)];
    let mut ks = fixture(&docs);
    let all = RangeEdge::Unbounded;
    let mut chunk = request(&all, &all);
    chunk.items = 2;
    let page = leg(&mut ks, &chunk).expect("a page");
    assert_eq!((page.end, page.items.len()), (PageEnd::Budget, 2));
    assert_eq!(page.frontier, Some((enc(2), b"b".to_vec())));
    chunk.limit_remaining = Some(1);
    let page = leg(&mut ks, &chunk).expect("a page");
    assert_eq!((page.end, pks(&page)), (PageEnd::Limit, vec![b"a".to_vec()]));
}

/// The frontier rule (ADR-0141 D4): a match that does not fit while the leg
/// holds an item is not consumed, so the next page meets it. Planted
/// (`leg_passes_unfit`), `F` passes it and the resume skips it.
#[test]
fn a_match_over_the_allowance_ends_the_leg_before_it() {
    let docs: [(&[u8], i64, Option<Nanos>); 2] = [(b"a", 1, None), (b"b", 2, None)];
    let mut ks = fixture(&docs);
    let all = RangeEdge::Unbounded;
    let mut tight = request(&all, &all);
    tight.bytes_max = item_bytes(enc(1).len(), 1, Some(stored(1).len()));
    let page = leg(&mut ks, &tight).expect("a page");
    assert_eq!((page.end, pks(&page)), (PageEnd::Budget, vec![b"a".to_vec()]));
    assert_eq!(page.frontier, Some((enc(1), b"a".to_vec())), "F stays before the unfit match");
}

/// A first match over the allowance is a stub: its position and stored
/// length, consumed, and the leg ends (ADR-0141 D4).
#[test]
fn a_first_match_over_the_allowance_is_a_stub() {
    let docs: [(&[u8], i64, Option<Nanos>); 2] = [(b"a", 1, None), (b"b", 2, None)];
    let mut ks = fixture(&docs);
    let all = RangeEdge::Unbounded;
    let mut none = request(&all, &all);
    none.bytes_max = 0;
    let page = leg(&mut ks, &none).expect("a page");
    let stored_len = u64::try_from(stored(1).len()).expect("small");
    assert_eq!(page.end, PageEnd::Budget);
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].body, LegBody::Stub { stored_len });
    assert_eq!(page.frontier, Some((enc(1), b"a".to_vec())));
}

/// TTL truth beats index staleness: an expired record under its entry is
/// passed as rejected. Planted (`leg_serves_expired`), it is served.
#[test]
fn an_expired_record_is_passed_not_served() {
    let deadline = Some(Nanos(T0.0 + 1_000_000_000));
    let docs: [(&[u8], i64, Option<Nanos>); 2] = [(b"a", 1, deadline), (b"b", 2, None)];
    let mut ks = fixture(&docs);
    let all = RangeEdge::Unbounded;
    let mut later = request(&all, &all);
    later.now_ms = T0.0 / 1_000_000 + 1_001;
    let page = leg(&mut ks, &later).expect("a page");
    assert_eq!(pks(&page), vec![b"b".to_vec()], "the expired record is absent");
    let live = leg(&mut ks, &request(&all, &all)).expect("a page");
    assert_eq!(pks(&live), vec![b"a".to_vec(), b"b".to_vec()], "before its deadline it serves");
}

/// Inside an alias group resume goes by the full primary key (ADR-0141 D2):
/// `W`'s own cell seeks within `W`'s entry and passes the group's records
/// up to `W.pk`. Planted (`merge_own_cell_after`), `seek_for` sends the own
/// cell after the entry and the group's later record is lost.
#[test]
fn ws_own_cell_resumes_within_its_group_after_its_record() {
    let (x, y) = (alias_key(1), alias_key(2));
    let docs: [(&[u8], i64, Option<Nanos>); 3] = [(&x, 5, None), (&y, 5, None), (b"z", 6, None)];
    let mut ks = fixture(&docs);
    let all = RangeEdge::Unbounded;
    let first = leg(&mut ks, &LegRequest { items: 1, ..request(&all, &all) }).expect("a page");
    assert_eq!(pks(&first), vec![x.clone()], "the group in full-key order");
    let entry_ref = PkRef::from_key_hash(KeyHasher::default().hash(&x));
    let (key, cell) = (first.items[0].key.clone(), CellId(0));
    let w = OrderKey { key: key.clone(), entry_ref, cell, pk: x.clone() };
    let resume = LegResume { seek: seek_for(&w, cell), key: &key, pk: &x };
    let next = LegRequest { resume: Some(resume), ..request(&all, &all) };
    let page = leg(&mut ks, &next).expect("a page");
    assert_eq!(pks(&page), vec![y.clone(), b"z".to_vec()], "the group's later record is read");
}
