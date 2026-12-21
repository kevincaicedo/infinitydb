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
use inf_query::leg::{
    CountLeg, CountLegEnd, CountRequest, LegError, LegMeter, LegRequest, LegResume, LegSink, Unfit,
    Unheld, run_count_leg, run_leg,
};
use inf_query::merge::{OrderKey, seek_for};
use inf_query::page::{PageEnd, Seek};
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
    ks.idx_set_catalog_state(ID, IndexState::Backfilling).expect("edge");
    ks.idx_set_catalog_state(ID, IndexState::Ready).expect("edge");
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

/// The test sink's allowance, as wide as the server's leg reply.
const ROOM: usize = 64 << 10;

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
        items: core::num::NonZeroU32::new(100).expect("a hundred"),
        limit_remaining: None,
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
/// the server's does, each match's bytes read back as written. It holds the
/// allowance as the server's step writer does, charging `item_bytes` before
/// an item is written and refusing a stub beside an item, and measures each
/// body against its stated length; `skewed` states one byte more, as a
/// store whose measure and writer disagree. `closed` is set by `close`,
/// which takes the sink.
#[derive(Default)]
struct Collect {
    frame: Vec<u8>,
    freeze: FreezeScratch,
    room: usize,
    skewed: bool,
    items: Vec<LegItem>,
    closed: Option<(PageEnd, Frontier)>,
}

type Frontier = Option<(Vec<u8>, Vec<u8>)>;

impl Collect {
    fn with_room(room: usize) -> Collect {
        Collect { room, ..Collect::default() }
    }

    fn charge(&mut self, cost: usize, crowded: bool) -> Result<(), Unfit> {
        if crowded {
            return Err(Unfit);
        }
        self.room = self.room.checked_sub(cost).ok_or(Unfit)?;
        Ok(())
    }
}

impl LegSink for Collect {
    type Closed = Collect;

    fn inline(
        &mut self,
        key: &[u8],
        pk: &[u8],
        stored_len: usize,
        write: impl FnOnce(&mut Vec<u8>, &mut FreezeScratch) -> Result<(), inf_store::OpError>,
    ) -> Result<(), Unheld> {
        let stubbed = self.items.iter().any(|item| matches!(item.body, LegBody::Stub { .. }));
        let cost = item_bytes(key.len(), pk.len(), Some(stored_len));
        self.charge(cost, stubbed).map_err(|Unfit| Unheld::Unfit)?;
        let at = self.frame.len();
        write(&mut self.frame, &mut self.freeze).map_err(Unheld::Store)?;
        let stated = stored_len + usize::from(self.skewed);
        if self.frame.len() - at != stated {
            self.frame.truncate(at);
            return Err(Unheld::BodyLength);
        }
        let body = LegBody::Inline(self.frame[at..].to_vec());
        self.items.push(LegItem { key: key.to_vec(), pk: pk.to_vec(), body });
        Ok(())
    }

    fn stub(&mut self, key: &[u8], pk: &[u8], stored_len: u64) -> Result<(), Unfit> {
        self.charge(item_bytes(key.len(), pk.len(), None), !self.items.is_empty())?;
        let body = LegBody::Stub { stored_len };
        self.items.push(LegItem { key: key.to_vec(), pk: pk.to_vec(), body });
        Ok(())
    }

    fn close(mut self, end: PageEnd, frontier: Option<(&[u8], &[u8])>) -> Collect {
        self.closed = Some((end, frontier.map(|(k, p)| (k.to_vec(), p.to_vec()))));
        self
    }
}

fn leg(ks: &mut Keyspace, request: &LegRequest<'_>) -> Result<LegPage, LegError> {
    leg_in(ks, request, ROOM)
}

/// The leg into a sink whose allowance is `room`, its clock `T0`.
fn leg_in(ks: &mut Keyspace, request: &LegRequest<'_>, room: usize) -> Result<LegPage, LegError> {
    leg_at(ks, request, room, T0)
}

/// The leg into a sink whose allowance is `room`, its read's clock `now`.
fn leg_at(
    ks: &mut Keyspace,
    request: &LegRequest<'_>,
    room: usize,
    now: Nanos,
) -> Result<LegPage, LegError> {
    let mut meter = LegMeter::start(ks, NS);
    let read = ks.with_index(NS, BINDING, now, |view| {
        run_leg(view, request, &mut meter, Collect::with_room(room)).outcome
    });
    let sink = read.expect("the binding holds").expect("the store and its copy exist")?;
    let (end, frontier) = sink.closed.expect("a leg that answers closes its page");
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
    let mut meter = LegMeter::start(&ks, NS);
    let request = request(&lo, &hi);
    let read = ks.with_index(NS, BINDING, T0, |view| {
        run_leg(view, &request, &mut meter, Collect::with_room(ROOM)).outcome
    });
    let sink = read.expect("serves").expect("exists").expect("a page");
    let expected: Vec<u8> = [stored(1), stored(2), stored(3)].concat();
    assert_eq!(sink.frame, expected, "each match written once, in T, into the one frame");
}

/// A match the store writes at another length than it measured is no
/// page's: the sink cuts it back and the leg answers `BodyLength`, the
/// statement's error, never a page whose item states a body it lacks.
#[test]
fn a_match_written_off_its_measured_length_is_the_legs_error() {
    let docs: [(&[u8], i64, Option<Nanos>); 2] = [(b"a", 1, None), (b"b", 2, None)];
    let mut ks = fixture(&docs);
    let all = RangeEdge::Unbounded;
    let mut meter = LegMeter::start(&ks, NS);
    let request = request(&all, &all);
    let skewed = Collect { skewed: true, ..Collect::with_room(ROOM) };
    let read =
        ks.with_index(NS, BINDING, T0, |view| run_leg(view, &request, &mut meter, skewed).outcome);
    let answer = read.expect("serves").expect("exists").map(|sink| sink.items.len());
    assert_eq!(answer, Err(LegError::BodyLength), "the leg's error, no page");
}

#[test]
fn a_leg_ends_at_its_chunk_or_its_limit() {
    let docs: [(&[u8], i64, Option<Nanos>); 3] =
        [(b"a", 1, None), (b"b", 2, None), (b"c", 3, None)];
    let mut ks = fixture(&docs);
    let all = RangeEdge::Unbounded;
    let mut chunk = request(&all, &all);
    chunk.items = core::num::NonZeroU32::new(2).expect("two");
    let page = leg(&mut ks, &chunk).expect("a page");
    assert_eq!((page.end, page.items.len()), (PageEnd::Budget, 2));
    assert_eq!(page.frontier, Some((enc(2), b"b".to_vec())));
    chunk.limit_remaining = Some(core::num::NonZeroU32::MIN);
    let page = leg(&mut ks, &chunk).expect("a page");
    assert_eq!((page.end, pks(&page)), (PageEnd::Limit, vec![b"a".to_vec()]));
}

/// A statement's `LIMIT` bounds it across pages, not a page: each page's leg
/// holds what the earlier pages left of it, resumed after the last page's
/// frontier, and the page that reaches it ends `Limit` though the range
/// holds more.
#[test]
fn a_limit_caps_the_total_across_pages() {
    let keys: Vec<[u8; 1]> = (b'a'..=b'h').map(|key| [key]).collect();
    let docs: Vec<(&[u8], i64, Option<Nanos>)> =
        keys.iter().zip(1..).map(|(key, v)| (&key[..], v, None)).collect();
    let mut ks = fixture(&docs);
    let all = RangeEdge::Unbounded;
    let (mut served, mut left, mut pages) = (Vec::new(), 5u32, 0);
    let mut resume: Frontier = None;
    let end = loop {
        let mut page = request(&all, &all);
        page.items = core::num::NonZeroU32::new(3).expect("three");
        page.limit_remaining = core::num::NonZeroU32::new(left);
        page.resume = resume.as_ref().map(|(key, pk)| LegResume { seek: Seek::After, key, pk });
        let answer = leg(&mut ks, &page).expect("a page");
        served.extend(pks(&answer));
        left -= u32::try_from(answer.items.len()).expect("a page's items");
        pages += 1;
        if answer.end != PageEnd::Budget {
            break answer.end;
        }
        resume = answer.frontier;
    };
    assert_eq!((end, pages), (PageEnd::Limit, 2), "LIMIT ends the statement, not the range");
    let first_five: Vec<Vec<u8>> = keys[..5].iter().map(|key| key.to_vec()).collect();
    assert_eq!(served, first_five, "LIMIT bounds the statement, not the page");
}

/// The frontier rule (ADR-0141 D4): a match that does not fit while the leg
/// holds an item is not consumed, so the next page meets it. Planted
/// (`leg_passes_unfit`), `F` passes it and the resume skips it.
#[test]
fn a_match_over_the_allowance_ends_the_leg_before_it() {
    let docs: [(&[u8], i64, Option<Nanos>); 2] = [(b"a", 1, None), (b"b", 2, None)];
    let mut ks = fixture(&docs);
    let all = RangeEdge::Unbounded;
    let tight = item_bytes(enc(1).len(), 1, Some(stored(1).len()));
    let page = leg_in(&mut ks, &request(&all, &all), tight).expect("a page");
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
    let stub = item_bytes(enc(1).len(), 1, None);
    let page = leg_in(&mut ks, &request(&all, &all), stub).expect("a page");
    let stored_len = u64::try_from(stored(1).len()).expect("small");
    assert_eq!(page.end, PageEnd::Budget);
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].body, LegBody::Stub { stored_len });
    assert_eq!(page.frontier, Some((enc(1), b"a".to_vec())));
}

/// A first match the sink refuses even as a stub has no page that can
/// carry it: the leg answers `Unfit`, never a page that consumed nothing.
#[test]
fn a_first_match_no_stub_fits_is_unfit() {
    let docs: [(&[u8], i64, Option<Nanos>); 1] = [(b"a", 1, None)];
    let mut ks = fixture(&docs);
    let all = RangeEdge::Unbounded;
    let under = item_bytes(enc(1).len(), 1, None) - 1;
    assert_eq!(leg_in(&mut ks, &request(&all, &all), under), Err(LegError::Unfit));
}

/// TTL truth beats index staleness: an expired record under its entry is
/// passed as rejected, by the store's one predicate at the read's clock:
/// the deadline's millisecond still serves it, the next does not. Planted
/// (`leg_serves_expired`), it is served.
#[test]
fn an_expired_record_is_passed_not_served() {
    let deadline_ms = T0.0 / 1_000_000 + 1_000;
    let deadline = Some(Nanos(deadline_ms * 1_000_000));
    let docs: [(&[u8], i64, Option<Nanos>); 2] = [(b"a", 1, deadline), (b"b", 2, None)];
    let mut ks = fixture(&docs);
    let all = RangeEdge::Unbounded;
    let both = vec![b"a".to_vec(), b"b".to_vec()];
    let live = leg(&mut ks, &request(&all, &all)).expect("a page");
    assert_eq!(pks(&live), both, "before its deadline it serves");
    let last_ns = Nanos(deadline_ms * 1_000_000 + 999_999);
    let at = leg_at(&mut ks, &request(&all, &all), ROOM, last_ns).expect("a page");
    assert_eq!(pks(&at), both, "the deadline's millisecond still serves it");
    let next_ms = Nanos((deadline_ms + 1) * 1_000_000);
    let page = leg_at(&mut ks, &request(&all, &all), ROOM, next_ms).expect("a page");
    assert_eq!(pks(&page), vec![b"b".to_vec()], "the next millisecond it is absent");
}

/// An expired record a leg meets under its stale entry is listed by the
/// read and reaped by the store's expiry path once the gate returns, its
/// entry with it; a live one is kept. Planted (`idx_read_reaps_none`),
/// nothing is listed, so the record and its entry stay until the wheel.
#[test]
fn an_expired_record_a_leg_meets_is_reaped_after_the_read() {
    let deadline = Some(Nanos(T0.0 + 1_000_000_000));
    let docs: [(&[u8], i64, Option<Nanos>); 2] = [(b"a", 1, deadline), (b"b", 2, None)];
    let mut ks = fixture(&docs);
    let all = RangeEdge::Unbounded;
    let records = |ks: &Keyspace| ks.db(0).expect("db 0").len();
    assert_eq!(records(&ks), 2);
    let later = Nanos(T0.0 + 2_000_000_000);
    let page = leg_at(&mut ks, &request(&all, &all), ROOM, later).expect("a page");
    assert_eq!(pks(&page), vec![b"b".to_vec()]);
    assert_eq!(records(&ks), 1, "the expired record met was reaped");
    assert_eq!(ks.db(0).expect("db 0").stats().expired_lazy, 1, "by the expiry path");
    let again = leg_at(&mut ks, &request(&all, &all), ROOM, later).expect("a page");
    assert_eq!(pks(&again), vec![b"b".to_vec()], "its entry went with it");
    assert_eq!(records(&ks), 1, "the live record is kept");
}

/// An index read lists at most `IDX_READ_REAPS_MAX` expired records to reap
/// after it (ADR-0241 D7): a leg that meets 257 passes each as absent, 256
/// are reaped, and the 257th stays for the wheel. Planted
/// (`read_reaps_uncapped`), the cap is no cap at the listing site, and the
/// 257th is reaped.
#[test]
fn an_index_read_reaps_at_most_its_cap_of_expired_records() {
    let over = inf_store::limits::IDX_READ_REAPS_MAX + 1;
    let deadline = Some(Nanos(T0.0 + 1_000_000_000));
    let keys: Vec<Vec<u8>> = (0..over).map(|i| format!("k:{i}").into_bytes()).collect();
    let docs: Vec<(&[u8], i64, Option<Nanos>)> =
        keys.iter().zip(0i64..).map(|(key, v)| (&key[..], v, deadline)).collect();
    let mut ks = fixture(&docs);
    let all = RangeEdge::Unbounded;
    let later = Nanos(T0.0 + 2_000_000_000);
    let page = leg_at(&mut ks, &request(&all, &all), ROOM, later).expect("a page");
    assert!(pks(&page).is_empty(), "an expired record is passed as absent");
    let db = ks.db(0).expect("db 0");
    assert_eq!(db.stats().expired_lazy, over as u64 - 1, "the list's reaps");
    assert_eq!(db.len(), 1, "the 257th is reaped by the wheel, not the read");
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
    let one = LegRequest { items: core::num::NonZeroU32::MIN, ..request(&all, &all) };
    let first = leg(&mut ks, &one).expect("a page");
    assert_eq!(pks(&first), vec![x.clone()], "the group in full-key order");
    let entry_ref = PkRef::from_key_hash(KeyHasher::default().hash(&x));
    let (key, cell) = (first.items[0].key.clone(), CellId(0));
    let w = OrderKey { key: key.clone(), entry_ref, cell, pk: x.clone() };
    let resume = LegResume { seek: seek_for(&w, cell), key: &key, pk: &x };
    let next = LegRequest { resume: Some(resume), ..request(&all, &all) };
    let page = leg(&mut ks, &next).expect("a page");
    assert_eq!(pks(&page), vec![y.clone(), b"z".to_vec()], "the group's later record is read");
}

/// A member of collision group `group`: every member of one group shares
/// one entry ref, so two values make two entries of one group's refs.
fn group_key(group: u8, member: u8) -> Vec<u8> {
    let mut out = vec![0u8; 48];
    out[..16].copy_from_slice(COLLISION_KEY_PREFIX);
    out[16..32].copy_from_slice(&[group; 16]);
    out[32..].copy_from_slice(&[member; 16]);
    out
}

/// The count leg over `ks` from `resume`, at `bound`, its read's clock `now`.
fn count(ks: &mut Keyspace, resume: Option<(&[u8], &[u8])>, bound: u32, now: Nanos) -> CountLeg {
    let all = RangeEdge::Unbounded;
    let bound = core::num::NonZeroU32::new(bound).expect("a leg may examine an entry");
    let request = CountRequest { lo: &all, hi: &all, residual: None, resume, bound };
    let mut meter = LegMeter::start(ks, NS);
    let read = ks.with_index(NS, BINDING, now, |view| run_count_leg(view, &request, &mut meter));
    read.expect("the binding holds").expect("the store and its copy exist").expect("a count")
}

/// The count leg's peer rows (ADR-0237 D7.2): two entries of two members
/// each, the first entry's first member rejected (its deadline passed:
/// `judge`'s `Expired`, consumed as rejected, as the residual's verdict
/// is). A count leg counts members, not entries,
/// ends only between entries, and resumed `After` its position reads no
/// member twice. Planted, `count_leg_counts_entries` counts the 2 entries
/// with a match for the 3 members, and `count_leg_stops_in_entry` stops at bound 1 on the first
/// member, so the resumed page passes the second: 2 over both pages.
#[test]
fn a_count_leg_counts_members_and_resumes_after_its_entry() {
    let (a1, a2, b1, b2) = (group_key(7, 1), group_key(7, 2), group_key(7, 3), group_key(7, 4));
    let deadline = Some(Nanos(T0.0 + 1_000_000_000));
    let docs: [(&[u8], i64, Option<Nanos>); 4] =
        [(&a1, 5, deadline), (&a2, 5, None), (&b1, 6, None), (&b2, 6, None)];
    let mut ks = fixture(&docs);
    let later = Nanos(T0.0 + 2_000_000_000);
    let whole = count(&mut ks, None, 2_048, later);
    assert_eq!((whole.end, whole.matched, whole.examined), (CountLegEnd::Exhausted, 3, 2));
    let spent = count(&mut ks, None, 2, later);
    assert_eq!((spent.end, spent.matched, spent.examined), (CountLegEnd::Exhausted, 3, 2));
    assert_eq!(spent.position(), Some((enc(6).as_slice(), b2.as_slice())), "the last member");
    let first = count(&mut ks, None, 1, later);
    assert_eq!((first.end, first.matched, first.examined), (CountLegEnd::Budget, 1, 1));
    let (key, pk) = first.position().expect("a spent leg names its position");
    assert_eq!((key, pk), (enc(5).as_slice(), a2.as_slice()), "the first entry's last member");
    let (key, pk) = (key.to_vec(), pk.to_vec());
    let next = count(&mut ks, Some((&key, &pk)), 2_048, later);
    assert_eq!((next.end, next.matched, next.examined), (CountLegEnd::Exhausted, 2, 1));
    assert_eq!(first.matched + next.matched, 3, "the pages sum to the whole drain's matched");
}

/// A count leg from no entry: `Exhausted`, nothing counted, no position.
#[test]
fn an_empty_count_leg_names_no_position() {
    let docs: [(&[u8], i64, Option<Nanos>); 0] = [];
    let mut ks = fixture(&docs);
    let empty = count(&mut ks, None, 1, T0);
    assert_eq!((empty.end, empty.matched, empty.examined), (CountLegEnd::Exhausted, 0, 0));
    assert_eq!(empty.position(), None);
}

/// A scan leg's reply as a test reads it: its pks, end and next position's
/// raw fields.
#[derive(Default)]
struct ScanCollect {
    pks: Vec<Vec<u8>>,
    bytes: u64,
    room: u64,
}

type ScanRaw = (u64, u64, Option<inf_store::ScanWithin>);

impl inf_query::leg::ScanSink for ScanCollect {
    type Closed = (Vec<Vec<u8>>, inf_query::leg::ScanLegEnd, Option<ScanRaw>);

    fn inline(
        &mut self,
        pk: &[u8],
        stored_len: usize,
        write: impl FnOnce(&mut Vec<u8>, &mut FreezeScratch) -> Result<(), inf_store::OpError>,
    ) -> Result<(), Unheld> {
        if self.bytes + stored_len as u64 > self.room {
            return Err(Unheld::Unfit);
        }
        let mut out = Vec::new();
        write(&mut out, &mut FreezeScratch::default()).map_err(Unheld::Store)?;
        self.bytes += out.len() as u64;
        self.pks.push(pk.to_vec());
        Ok(())
    }

    fn stub(&mut self, pk: &[u8], _: u64) -> Result<(), Unfit> {
        if !self.pks.is_empty() {
            return Err(Unfit);
        }
        self.pks.push(pk.to_vec());
        Ok(())
    }

    fn bytes(&self) -> (u64, u64) {
        (self.bytes, self.room)
    }

    fn close(
        self,
        end: inf_query::leg::ScanLegEnd,
        next: Option<inf_store::ScanPos<'_>>,
    ) -> Self::Closed {
        let raw = next.map(|pos| (pos.instance().get(), pos.home(), pos.within()));
        (self.pks, end, raw)
    }
}

/// One scan leg over `ks`'s table from `at`, at most `items` matches.
fn scan_leg(
    ks: &mut Keyspace,
    at: Option<ScanRaw>,
    items: u32,
) -> <ScanCollect as inf_query::leg::ScanSink>::Closed {
    use inf_query::leg::{ScanRequest, run_scan_leg};
    use inf_store::ScanPos;
    let items = core::num::NonZeroU32::new(items).expect("items");
    let work = inf_store::ScanWork::new(inf_query::limits::QL_SCAN_QUOTA.get()).expect("a group");
    let request = ScanRequest { residual: None, items, work };
    let mut meter = LegMeter::start(ks, NS);
    ks.with_scan(NS, T0, |view| {
        let from = at.map(|(instance, home, within)| match within {
            None => ScanPos::boundary(view, instance, home),
            Some(within) => ScanPos::in_group(view, instance, home, within),
        });
        let from = from.transpose().expect("the position is the live table's");
        let sink = ScanCollect { room: ROOM as u64, ..ScanCollect::default() };
        run_scan_leg(view, from, &request, &mut meter, sink).outcome.expect("a scan page")
    })
    .expect("the store exists")
}

/// A scan leg ends at its items wherever its walk is (ADR-0141 D5): over one
/// home group of 1,200 documents, a leg of 1, 100 or 1,000 items holds at
/// most that many, ends inside the group before the next record, and the
/// drain reads each document once. Planted (`scan_quota_to_group_end`),
/// the leg rounds its items up to the group's end.
#[test]
fn a_scan_leg_ends_at_its_items_inside_one_home_group() {
    let keys: Vec<Vec<u8>> = (0..1_200u32)
        .map(|i| {
            let mut key = alias_key(0);
            key[32..36].copy_from_slice(&i.to_le_bytes());
            key
        })
        .collect();
    let docs: Vec<(&[u8], i64, Option<Nanos>)> = keys.iter().map(|k| (&k[..], 1, None)).collect();
    let mut ks = fixture(&docs);
    for items in [1u32, 100, 1_000] {
        let mut seen = std::collections::BTreeSet::new();
        let (mut at, mut in_group) = (None, 0u32);
        for _ in 0..5_000 {
            let (pks, end, next) = scan_leg(&mut ks, at, items);
            assert!(pks.len() as u32 <= items, "items {items}: a page over its items");
            for pk in pks {
                assert!(seen.insert(pk), "items {items}: a document twice");
            }
            if next.is_some_and(|(_, _, within)| within.is_some()) {
                in_group += 1;
            }
            if end == inf_query::leg::ScanLegEnd::Exhausted {
                break;
            }
            at = next;
        }
        assert_eq!(seen.len(), keys.len(), "items {items}: the drain reads every document");
        assert!(in_group > 0, "VACUOUS: items {items}: no leg ended inside the group");
    }
}

// A leg's work counts its residual (ADR-0245 D7): `judge` charges each
// record's steps, its fuel and its meter charges, at the scale, to the leg's
// one counter; a record the leg cannot pay is left whole for the next leg.
// The oracle is the test's own count: each record's units read off the VM
// on its own, the naive model's matches, and the quota's arithmetic.

/// A document as the residual's tests seed it: its key, its `v`, its JSON.
type Doc = (Vec<u8>, i64, String);

/// The residual's namespace as a statement names it; no index is needed,
/// since a rows leg takes its edges and its residual as given.
struct Docs;

impl inf_query::partiql::CatalogView for Docs {
    fn resolve_ns(&self, name: &[u8]) -> Option<NsId> {
        (name == b"docs").then_some(NS)
    }

    fn index_by_name(&self, _: NsId, _: &[u8]) -> Option<&IndexSpec> {
        None
    }

    fn indexes(&self, _: NsId) -> impl Iterator<Item = &IndexSpec> {
        core::iter::empty()
    }

    fn catalog_epoch(&self) -> u64 {
        1
    }
}

/// The residual of ADR-0245 Falsifier 1: an `IN` over every member of `a`,
/// no match among the test's numbers but 1001.
const FILTER: &str = "a[*] IN (1001, 1002, 1003, 1004)";

fn residual(filter: &str) -> inf_query::predicate::PredicateVm {
    let text = format!("SELECT COUNT(*) FROM docs.SCAN WHERE {filter}");
    let compiled = inf_query::partiql::compile(text.as_bytes(), &Docs).expect("compiles");
    compiled.vm.expect("a residual")
}

/// A document's steps under `vm`, read as `judge` reads them: its fuel used
/// and the charges it made to a fresh meter.
fn steps(vm: &inf_query::predicate::PredicateVm, json: &str) -> (u64, u64) {
    let doc = JsonParser::new().parse(json.as_bytes()).expect("json");
    let canonical = CanonicalDoc::validate(&doc).expect("canonical");
    let tape = inf_doc::TapeDoc::from_bytes(canonical.as_bytes()).expect("tape");
    #[allow(clippy::disallowed_methods, reason = "meter: one an evaluation, as a leg's")]
    let mut meter = EntryMeter::new();
    let before = meter.left();
    let outcome = vm.eval(tape.root(), u64::MAX, &mut meter).expect("evaluates");
    (outcome.fuel_used, before - meter.left())
}

/// A document's units: its steps at the scale.
fn units_of(vm: &inf_query::predicate::PredicateVm, json: &str) -> u64 {
    let (fuel, meter) = steps(vm, json);
    inf_query::limits::residual_units(fuel + meter)
}

/// A document `{"v":v,"p0":0,…,"a":[…]}`: `pads` keys before `a`, each an
/// entry its lookup passes, and an array of `numbers` numbers and `texts`
/// strings, with 1001 first when it matches.
fn shaped(v: i64, hit: bool, (numbers, texts, pads): (usize, usize, usize)) -> String {
    let mut members: Vec<String> = Vec::new();
    if hit {
        members.push("1001".to_string());
    }
    members.extend((0..numbers).map(|i| i.to_string()));
    members.extend((0..texts).map(|i| format!("\"t{i}\"")));
    let pads: String = (0..pads).map(|i| format!(r#""p{i}":0,"#)).collect();
    format!(r#"{{"v":{v},{pads}"a":[{}]}}"#, members.join(","))
}

/// A shape of `want` by `measure`, the array's members tried from the
/// fewest: the VM's schedule decides each member's price, so the test finds
/// a shape rather than assuming one. Up to 4 texts, so a want at any scale
/// is reached: a number's fuel is 5 under `FILTER` and a text's 2, and 4
/// texts reach every remainder of 5.
fn shape_of(
    vm: &inf_query::predicate::PredicateVm,
    hit: bool,
    want: u64,
    measure: impl Fn(&inf_query::predicate::PredicateVm, &str) -> u64,
) -> (usize, usize, usize) {
    for numbers in 0..=usize::try_from(want).expect("a shape's size") {
        for texts in 0..5 {
            for pads in 0..4 {
                let shape = (numbers, texts, pads);
                if measure(vm, &shaped(0, hit, shape)) == want {
                    return shape;
                }
            }
        }
    }
    panic!("no array of {want} (hit {hit}) under the residual's schedule");
}

/// The documents `(pk, v, json)` and the strings `(pk, value)`, a `$.v`
/// index `Ready` and converged, each document's entry put in by hand.
fn residual_fixture(docs: &[Doc], strings: &[Vec<u8>]) -> Keyspace {
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    let mut ks = Keyspace::new(StoreConfig::default(), &census);
    for (key, _, json) in docs {
        let doc = JsonParser::new().parse(json.as_bytes()).expect("json");
        let doc = CanonicalDoc::validate(&doc).expect("canonical");
        ks.db_mut(0).json_set(key, &doc, JsonSetOptions::default(), T0).expect("no index yet");
    }
    for key in strings {
        ks.db_mut(0).set(key, b"text", inf_store::SetOptions::default(), T0).expect("set");
    }
    let program = compile(b"$.v").expect("valid path").as_bytes().to_vec();
    let (name, key_type, state) = (b"by-v".to_vec(), IndexKeyType::I64, IndexState::Declared);
    let spec = IndexSpec { id: ID, generation: 1, ns: NS, name, program, key_type, state };
    ks.idx_create(spec).expect("declare");
    ks.idx_set_catalog_state(ID, IndexState::Backfilling).expect("edge");
    ks.idx_set_catalog_state(ID, IndexState::Ready).expect("edge");
    ks.idx_set_converged(NS, ID);
    for (key, v, _) in docs {
        let entry_ref = PkRef::from_key_hash(KeyHasher::default().hash(key));
        ks.idx_tree_insert(NS, ID, &enc(*v), entry_ref).expect("attached").expect("put");
    }
    ks
}

/// A scan position as the test carries it between legs.
fn scan_from<'v>(
    view: &inf_store::ScanView<'v>,
    at: Option<ScanRaw>,
) -> Option<inf_store::ScanPos<'v>> {
    let from = at.map(|(instance, home, within)| match within {
        None => inf_store::ScanPos::boundary(view, instance, home),
        Some(within) => inf_store::ScanPos::in_group(view, instance, home, within),
    });
    from.transpose().expect("the position is the live table's")
}

fn raw_of(pos: inf_store::ScanPos<'_>) -> ScanRaw {
    (pos.instance().get(), pos.home(), pos.within())
}

/// One scan count leg's answer: its counts, where it stopped, its counter.
struct CountOut {
    matched: u32,
    examined: u32,
    next: Option<ScanRaw>,
    work: inf_store::LegWork,
}

fn scan_count(
    ks: &mut Keyspace,
    at: Option<ScanRaw>,
    vm: Option<&inf_query::predicate::PredicateVm>,
    work: u32,
) -> CountOut {
    let work = inf_store::ScanWork::new(work).expect("a group's work");
    let mut meter = LegMeter::start(ks, NS);
    ks.with_scan(NS, T0, |view| {
        let from = scan_from(view, at);
        let spent = inf_query::leg::run_scan_count_leg(view, from, vm, work, &mut meter);
        let count = spent.outcome.expect("no statement error");
        let next = count.next.map(raw_of);
        CountOut { matched: count.matched, examined: count.examined, next, work: spent.work }
    })
    .expect("the store exists")
}

/// One scan documents leg's answer: its matches' pks, where it stopped, its
/// counter.
fn scan_docs(
    ks: &mut Keyspace,
    at: Option<ScanRaw>,
    vm: Option<&inf_query::predicate::PredicateVm>,
    (work, items): (u32, u32),
) -> (Vec<Vec<u8>>, Option<ScanRaw>, inf_store::LegWork) {
    use inf_query::leg::{ScanRequest, run_scan_leg};
    let items = core::num::NonZeroU32::new(items).expect("items");
    let work = inf_store::ScanWork::new(work).expect("a group's work");
    let request = ScanRequest { residual: vm, items, work };
    let mut meter = LegMeter::start(ks, NS);
    ks.with_scan(NS, T0, |view| {
        let from = scan_from(view, at);
        let sink = ScanCollect { room: ROOM as u64, ..ScanCollect::default() };
        let spent = run_scan_leg(view, from, &request, &mut meter, sink);
        let (pks, _, next) = spent.outcome.expect("no statement error");
        (pks, next, spent.work)
    })
    .expect("the store exists")
}

/// One index rows leg from `resume` (`Within` its entry, as `W`'s own cell
/// seeks): its matches' pks, its end, `F`, its counter.
fn rows(
    ks: &mut Keyspace,
    resume: &Frontier,
    vm: Option<&inf_query::predicate::PredicateVm>,
) -> (LegPage, inf_store::LegWork) {
    let all = RangeEdge::Unbounded;
    let mut page = request(&all, &all);
    page.residual = vm;
    page.resume = resume.as_ref().map(|(key, pk)| LegResume { seek: Seek::Within, key, pk });
    let mut meter = LegMeter::start(ks, NS);
    let read = ks.with_index(NS, BINDING, T0, |view| {
        run_leg(view, &page, &mut meter, Collect::with_room(ROOM))
    });
    let spent = read.expect("the binding holds").expect("the store and its copy exist");
    let sink = spent.outcome.expect("no statement error");
    let (end, frontier) = sink.closed.expect("a leg that answers closes its page");
    (LegPage { end, frontier, items: sink.items }, spent.work)
}

/// The most records a leg sent the quota consumes under `u` units a record:
/// its quota less the walk's group and slot before the first, a unit of
/// slot or entry and `u` a record, and the record that passes it.
fn records_bound(u: u64) -> u64 {
    (u64::from(QUOTA) - 2) / (1 + u) + 1
}

const QUOTA: u32 = inf_query::limits::QL_SCAN_QUOTA.get();

/// ADR-0245 Falsifier 1's table: 4,096 documents `{"v":i,"a":[0..100]}`, no match.
fn wide_arrays() -> Vec<Doc> {
    (0..4_096i64)
        .map(|i| {
            let members: Vec<String> = (0..100).map(|n| n.to_string()).collect();
            (
                format!("w:{i}").into_bytes(),
                i,
                format!(r#"{{"v":{i},"a":[{}]}}"#, members.join(",")),
            )
        })
        .collect()
}

/// ADR-0245 Falsifier 1 on a `.SCAN` `COUNT(*)` leg (D7.1, D7.6): over 4,096
/// arrays of 100 numbers under an `IN` of four members, no match, a leg
/// consumes at most what its quota pays at `u` units a record, and spends at
/// most its quota but for its last record's meter part; each record is read
/// once, and the units `judge` charged, summed over the drain, are over 0.
/// Control: the same table with no residual, a leg about 1,900 records.
/// Planted (`ql_residual_uncharged`), the units sum 0 and a leg consumes
/// about 1,900 records.
#[test]
fn a_leg_charges_its_residual_on_a_scan_leg() {
    let docs = wide_arrays();
    let mut ks = residual_fixture(&docs, &[]);
    let vm = residual(FILTER);
    let u = units_of(&vm, &docs[0].2);
    assert!(u > 100, "a residual of many steps: {u} units a record");
    let (mut at, mut examined, mut charged, mut legs) = (None, 0u64, 0u64, 0u32);
    loop {
        let leg = scan_count(&mut ks, at, Some(&vm), QUOTA);
        legs += 1;
        let bound = records_bound(u);
        let consumed = u64::from(leg.examined);
        assert!(consumed <= bound, "a scan leg consumed past its quota: {consumed} > {bound}");
        let spent = leg.work.spent();
        assert!(spent <= u64::from(QUOTA) + leg.work.late(), "a scan leg spent {spent} units");
        assert_eq!(leg.matched, 0, "no record matches");
        examined += consumed;
        charged += leg.work.debited();
        let Some(next) = leg.next else { break };
        at = Some(next);
        assert!(legs <= 4_096, "every leg consumes a record");
    }
    assert_eq!(examined, docs.len() as u64, "the drain reads each record once");
    assert!(charged > 0, "VACUOUS: the units judge charged, summed over the drain, are 0");
    let (mut at, mut most) = (None, 0u32);
    loop {
        let leg = scan_count(&mut ks, at, None, QUOTA);
        most = most.max(leg.examined);
        let Some(next) = leg.next else { break };
        at = Some(next);
    }
    assert!(u64::from(most) > 1_000, "the control: a leg with no residual reads {most} records");
}

/// ADR-0245 Falsifier 1 on an index rows leg (`SELECT *`, the rows leg's
/// charge, D3): the same table and bound, each leg's consumed records read
/// off its frontier `F`, each record once. Control: no residual, a leg ends
/// at its items. Planted (`ql_residual_uncharged`), a leg consumes its 2,048
/// entries.
#[test]
fn a_leg_charges_its_residual_on_an_index_leg() {
    let docs = wide_arrays();
    let mut ks = residual_fixture(&docs, &[]);
    let vm = residual(FILTER);
    let u = units_of(&vm, &docs[0].2);
    let v_of: std::collections::BTreeMap<Vec<u8>, i64> =
        docs.iter().map(|(_, v, _)| (enc(*v), *v)).collect();
    let (mut resume, mut last, mut charged, mut legs): (Frontier, i64, u64, u32) = (None, -1, 0, 0);
    loop {
        let (page, work) = rows(&mut ks, &resume, Some(&vm));
        legs += 1;
        assert!(page.items.is_empty(), "no record matches");
        let at = page.frontier.as_ref().map_or(last, |(key, _)| v_of[key]);
        let consumed = u64::try_from(at - last).expect("F moves forward");
        let bound = records_bound(u);
        assert!(consumed <= bound, "an index leg consumed past its quota: {consumed} > {bound}");
        let spent = work.spent();
        assert!(spent <= u64::from(QUOTA) + work.late(), "an index leg spent {spent} units");
        charged += work.debited();
        last = at;
        if page.end != PageEnd::Budget {
            break;
        }
        resume = page.frontier;
        assert!(legs <= 4_096, "every leg consumes a record");
    }
    assert_eq!(last, 4_095, "the drain reads each record once, to the last");
    assert!(charged > 0, "VACUOUS: the units judge charged, summed over the drain, are 0");
    let (page, _) = rows(&mut ks, &None, None);
    assert_eq!((page.end, page.items.len()), (PageEnd::Budget, 100), "the control's items");
}

/// The fuel a document's residual uses, alone.
fn fuel_of(vm: &inf_query::predicate::PredicateVm, json: &str) -> u64 {
    steps(vm, json).0
}

/// ADR-0245 Falsifier 2's mixed table: strings, which cost a leg their slot alone;
/// documents with no `a`, the least a residual costs; a cheap match; and
/// documents of 300 and `QL_SCAN_QUOTA` − 2 units, matching or not:
/// `(docs, strings)`.
fn mixed(vm: &inf_query::predicate::PredicateVm) -> (Vec<Doc>, Vec<Vec<u8>>) {
    let whole = u64::from(QUOTA) - 2;
    let shapes = [
        (false, shape_of(vm, false, 300, units_of)),
        (true, shape_of(vm, true, 300, units_of)),
        (false, shape_of(vm, false, whole, units_of)),
        (true, shape_of(vm, true, whole, units_of)),
    ];
    let docs = (0..256i64)
        .map(|i| {
            let json = match i % 6 {
                0 => format!(r#"{{"v":{i}}}"#),
                1 => shaped(i, true, (0, 0, 0)),
                k => {
                    let (hit, shape) = shapes[usize::try_from(k - 2).expect("a shape")];
                    shaped(i, hit, shape)
                }
            };
            (format!("m:{i}").into_bytes(), i, json)
        })
        .collect();
    let strings = (0..32).map(|i| format!("s:{i}").into_bytes()).collect();
    (docs, strings)
}

/// ADR-0245 Falsifier 2, its drain rows: `.SCAN` documents, `.SCAN` `COUNT(*)` and an
/// index rows drain each read every record once, the documents and counts
/// the naive model's, and the summed `ScannedCount` the records; with no
/// residual, every document. Engagement, on each of the three drains: it
/// charged more units than its records cost, the unpaid records' hand-offs
/// (`paid_once`).
fn every_record_once(ks: &mut Keyspace, vm: Option<&inf_query::predicate::PredicateVm>) {
    let (docs, strings) = mixed(&residual(FILTER));
    let model = |json: &str| vm.is_none() || json.contains("1001");
    let mut want: Vec<Vec<u8>> =
        docs.iter().filter(|(_, _, json)| model(json)).map(|(pk, _, _)| pk.clone()).collect();
    want.sort();
    let cost: u64 = vm.map_or(0, |vm| docs.iter().map(|(_, _, json)| units_of(vm, json)).sum());
    let (mut at, mut seen, mut charged, mut legs) = (None, Vec::new(), 0u64, 0u32);
    loop {
        let (pks, next, work) = scan_docs(ks, at, vm, (QUOTA, 100));
        assert!(at.is_none() || next != at, "a leg answers its own position");
        seen.extend(pks);
        charged += work.debited();
        legs += 1;
        assert!(legs <= 4_096, "a drain past its page bound");
        let Some(next) = next else { break };
        at = Some(next);
    }
    seen.sort();
    assert_eq!(seen.len(), want.len(), "a match lost, or emitted twice");
    assert_eq!(seen, want, "the documents are the naive model's, each once");
    paid_once(vm, (charged, cost), "the documents drain");
    let (mut at, mut counted, mut scanned, mut charged) = (None, 0u64, 0u64, 0u64);
    loop {
        let leg = scan_count(ks, at, vm, QUOTA);
        assert!(at.is_none() || leg.next != at, "a leg answers its own position");
        counted += u64::from(leg.matched);
        scanned += u64::from(leg.examined);
        charged += leg.work.debited();
        let Some(next) = leg.next else { break };
        at = Some(next);
    }
    assert_eq!(counted, want.len() as u64, "the summed COUNT(*) is the naive model's");
    let records = (docs.len() + strings.len()) as u64;
    assert_eq!(scanned, records, "the summed ScannedCount over the records read");
    paid_once(vm, (charged, cost), "the COUNT(*) drain");
    let (mut resume, mut served, mut charged): (Frontier, Vec<Vec<u8>>, u64) =
        (None, Vec::new(), 0);
    loop {
        let (page, work) = rows(ks, &resume, vm);
        served.extend(pks(&page));
        charged += work.debited();
        if page.end != PageEnd::Budget {
            break;
        }
        assert!(page.frontier != resume, "a leg answers its own position");
        resume = page.frontier;
    }
    served.sort();
    assert_eq!(served, want, "the index drain's documents are the naive model's, each once");
    paid_once(vm, (charged, cost), "the index rows drain");
}

/// A drain's charge under a residual: each record paid once, so at least
/// the records' cost, and more by the hand-offs of the records a leg stopped
/// before, unpaid, which the next leg paid whole. Equal is `VACUOUS`: no leg
/// of the drain reached the unpaid stop (ADR-0245 D7.3's second row), and
/// the drain's exactness proved nothing about it.
fn paid_once(
    vm: Option<&inf_query::predicate::PredicateVm>,
    (charged, cost): (u64, u64),
    arm: &str,
) {
    if vm.is_none() {
        assert_eq!(charged, 0, "{arm}: no residual, no charge");
        return;
    }
    assert!(charged >= cost, "{arm}: every record paid once: {charged} of {cost}");
    assert!(charged > cost, "VACUOUS: {arm}: no leg stopped before a record it could not pay");
}

/// The live table's stamp, which a boundary position carries.
fn live_instance(ks: &mut Keyspace) -> u64 {
    ks.with_scan(NS, T0, |view| view.live_instance().get()).expect("the store exists")
}

/// The `i`th key of one home group: every such key hashes alike.
fn aliased(i: i64) -> Vec<u8> {
    let mut key = alias_key(0);
    key[32..40].copy_from_slice(&i.to_le_bytes());
    key
}

/// 64 matching documents of `shape` in one home group, the position of a
/// record's slot inside it and that record: a leg of one item stops inside
/// the group, before the next record.
fn one_home(shape: (usize, usize, usize)) -> (Keyspace, ScanRaw, Vec<Vec<u8>>) {
    let docs: Vec<Doc> = (0..64i64).map(|i| (aliased(i), i, shaped(i, true, shape))).collect();
    let mut ks = residual_fixture(&docs, &[]);
    let mut at = None;
    loop {
        let (pks, next, _) = scan_docs(&mut ks, at, None, (QUOTA, 1));
        let next = next.expect("a record past the first, inside its group");
        if next.2.is_some() {
            let (record, _, _) = scan_docs(&mut ks, Some(next), None, (QUOTA, 1));
            return (ks, next, record);
        }
        assert_eq!(pks.len(), 1, "a leg of one item");
        at = Some(next);
    }
}

/// ADR-0245 Falsifier 2, a leg at its start (D7.3, D7.4, A1.3): over
/// documents of `QL_SCAN_QUOTA` − 2 units each, all matching, a leg sent
/// `work` 17 at a record's slot pays the record whole, so it moves and spends
/// at most the quota and its program's reading. Planted
/// (`ql_unpaid_at_start`), it is handed what its work has left, stops before
/// the record, and answers its own position.
fn a_leg_at_its_start_pays_its_record(vm: &inf_query::predicate::PredicateVm) {
    let whole = u64::from(QUOTA) - 2;
    let shape = shape_of(vm, true, whole, units_of);
    let (mut ks, at_record, record) = one_home(shape);
    let (pks, next, work) = scan_docs(&mut ks, Some(at_record), Some(vm), (17, 100));
    assert_ne!(next, Some(at_record), "a leg sent 17 answers its own position");
    assert_eq!(pks, record, "a leg at its start pays its record whole");
    let whole = u64::from(QUOTA) + work.reading();
    assert!(work.spent() <= whole, "a leg at its start spent {} of {whole}", work.spent());
}

/// Every boundary leg over `docs`, each from a home's boundary under the
/// quota: its items, where it stopped and its counter. Homes past the mask
/// read under it, so every home of the table is sent.
fn boundary_legs(
    docs: &[Doc],
    vm: &inf_query::predicate::PredicateVm,
) -> Vec<(Vec<Vec<u8>>, Option<ScanRaw>, inf_store::LegWork)> {
    let mut ks = residual_fixture(docs, &[]);
    let instance = live_instance(&mut ks);
    let budget = (QUOTA, 100);
    (0..256u64)
        .map(|home| scan_docs(&mut ks, Some((instance, home, None)), Some(vm), budget))
        .collect()
}

/// Documents whose residual's fuel is the whole cap, all matching: six, so
/// some homes of the table are empty and a leg sent their boundary walks
/// another home's group or slot before its first record.
fn cap_fuel_docs(vm: &inf_query::predicate::PredicateVm) -> Vec<Doc> {
    let shape = shape_of(vm, true, inf_query::limits::QL_PREDICATE_FUEL, fuel_of);
    (0..6i64).map(|i| (format!("c:{i}").into_bytes(), i, shaped(i, true, shape))).collect()
}

/// ADR-0245 D7.3's start flag at a boundary: a leg sent a boundary is
/// never at its start, so with another home's slot before a record whose
/// fuel is the cap, its hand-off is under the cap and it stops before the
/// record; a boundary leg that consumes its first record walked no slot
/// before it, and spends at most the quota but for its meter part.
/// Engagement: some boundary leg stopped before its first record. Planted
/// (`scan_start_flag_at_boundary`), a boundary leg's first record is at its
/// start, handed the cap and consumed one unit past the quota.
fn a_boundary_leg_is_never_at_its_start(vm: &inf_query::predicate::PredicateVm) {
    let mut stopped = 0u32;
    for (pks, next, work) in boundary_legs(&cap_fuel_docs(vm), vm) {
        let over = work.spent() - work.late();
        assert!(
            pks.is_empty() || over <= u64::from(QUOTA),
            "a boundary leg consumes the record past its quota: {over}"
        );
        stopped += u32::from(pks.is_empty() && next.is_some_and(|(_, _, within)| within.is_some()));
    }
    assert!(stopped > 0, "VACUOUS: no boundary leg stopped before a record it could not pay");
}

/// ADR-0245 Falsifier 2 (D7.3, D7.4): a record a leg cannot pay is judged
/// whole by the next; every record is read once, on `.SCAN` and index legs;
/// a leg at its start pays its record; a boundary leg is never at its
/// start. Control: the same drains with no residual. Planted:
/// `ql_unpaid_consumed`, a match lost; `ql_unpaid_counted`, the summed
/// `ScannedCount` one over each unpaid stop; `ql_unpaid_at_start`, a leg
/// answers its own position; `scan_start_flag_at_boundary`, a boundary leg
/// consumes the record.
#[test]
fn a_record_a_leg_cannot_pay_is_judged_by_the_next() {
    let vm = residual(FILTER);
    let (docs, strings) = mixed(&vm);
    let mut ks = residual_fixture(&docs, &strings);
    every_record_once(&mut ks, None);
    every_record_once(&mut ks, Some(&vm));
    a_leg_at_its_start_pays_its_record(&vm);
    a_boundary_leg_is_never_at_its_start(&vm);
}

/// ADR-0245 D7.1's error charge: an error carries no fuel used, so an unpaid
/// record is charged the fuel it was handed and the meter's difference; a
/// boundary leg sent the quota that stops before a record whose fuel is the
/// cap, its `[*]` walk charging the meter, returns the quota and that
/// difference, over the quota. Planted (`ql_unpaid_meter_uncharged`), the
/// leg's units read the quota.
#[test]
fn an_unpaid_records_meter_is_charged_with_its_handoff() {
    let vm = residual(FILTER);
    let mut unpaid = 0u32;
    for (pks, next, work) in boundary_legs(&cap_fuel_docs(&vm), &vm) {
        let stopped_before = next.is_some_and(|(_, _, within)| within.is_some());
        if !(pks.is_empty() && stopped_before) {
            continue;
        }
        unpaid += 1;
        let (spent, quota) = (work.spent(), u64::from(QUOTA));
        assert!(spent > quota, "an unpaid record's meter uncharged: the leg returns {spent}");
        assert_eq!(spent, quota + work.late(), "the quota and the record's meter difference");
    }
    assert!(unpaid > 0, "VACUOUS: no boundary leg stopped before a record it could not pay");
}

// A leg's work counts its program's reading (ADR-0245 A1): its counter opens
// with it spent. The oracle is the test's own sum: the groups, slots and
// entries a leg examined and its records' units, against its counter's; what
// is left is the reading, by the counts the test built the program with.

/// A residual with its pools' counts, as the test wrote them.
struct Built {
    vm: inf_query::predicate::PredicateVm,
    paths: u64,
    constants: u64,
}

impl Built {
    /// Its reading by A1.1's rule: one, one a path, one a constant and one
    /// every 48 bytes, the last part whole; never the engine's own function.
    fn reading(&self) -> u64 {
        let bytes = self.vm.program().as_bytes().len() as u64;
        1 + self.paths + self.constants + bytes.div_ceil(48)
    }
}

/// A residual at both pools' caps, 64 paths and 512 constants, that a
/// document matches by `FILTER`, its first leaf, alone.
fn both_caps() -> Built {
    let members: Vec<String> = (0..508).map(|n| n.to_string()).collect();
    let mut leaves = vec![FILTER.to_string()];
    leaves.extend(members.chunks(100).map(|list| format!("k00 IN ({})", list.join(","))));
    leaves.extend((1..63).map(|i| format!("exists(k{i:02})")));
    let groups: Vec<String> =
        leaves.chunks(60).map(|leaves| format!("({})", leaves.join(" OR "))).collect();
    Built { vm: residual(&groups.join(" OR ")), paths: 64, constants: 512 }
}

fn one_constant() -> Built {
    Built { vm: residual("a = 1"), paths: 1, constants: 1 }
}

/// A leg's counter less the units it `walked` and its records' own is its
/// program's reading. Planted (`ql_reading_uncharged`), nothing is left.
fn read_its_program(built: &Built, work: &inf_store::LegWork, walked: u64, records: u64) {
    assert_eq!(work.debited(), records, "the units judge charged are the records' own");
    let left = work.spent() - walked - records;
    assert!(left > 0, "a leg read its program for no unit");
    assert_eq!(left, built.reading(), "a program's reading, by its pools and its bytes");
}

/// A record whose fuel under `vm` is the whole cap, matching: its shape and
/// its units.
fn cap_record(vm: &inf_query::predicate::PredicateVm) -> ((usize, usize, usize), u64) {
    let shape = shape_of(vm, true, inf_query::limits::QL_PREDICATE_FUEL, fuel_of);
    (shape, units_of(vm, &shaped(0, true, shape)))
}

/// Slots a `.SCAN` leg examines from a home's boundary over a chain of
/// strings longer than its work, `at` where it stopped: by its position, all
/// its groups full. `pays` is what the test's rule leaves its walk, a group's
/// load and its 16 slots 17 units.
fn walks_what_its_reading_leaves(next: Option<ScanRaw>, reading: u64) -> u64 {
    let (_, _, within) = next.expect("a chain past a leg's work");
    let at = within.expect("stopped inside the chain");
    let slots = u64::from(at.stride) * 16 + u64::from(at.slot);
    let pays = u64::from(QUOTA) - reading;
    assert_eq!(slots, pays - pays.div_ceil(17), "the slots its reading left it");
    slots
}

/// ADR-0245 A1 on a `.SCAN` leg, documents and `COUNT(*)`, under a residual at
/// both pools' caps. At its start a leg sent the quota, or 17 units, consumes
/// a record of the whole cap, moves, and spends that record's units, its
/// group's load, its slot and its program's reading. Over one home's chain of
/// strings, which cost a residual nothing, it examines the slots its reading
/// leaves of the quota, fewer than under one constant; control, no residual,
/// the whole quota's. Planted (`ql_reading_uncharged`), a leg read its program
/// for no unit.
#[test]
fn a_leg_charges_its_programs_reading_on_a_scan_leg() {
    let caps = both_caps();
    let (shape, units) = cap_record(&caps.vm);
    let (mut ks, at, record) = one_home(shape);
    for sent in [QUOTA, 17] {
        let (pks, next, work) = scan_docs(&mut ks, Some(at), Some(&caps.vm), (sent, 100));
        assert_eq!(pks, record, "sent {sent}: a leg at its start pays its record whole");
        assert_ne!(next, Some(at), "sent {sent}: a leg answers its own position");
        read_its_program(&caps, &work, 2, units);
        if sent == 17 {
            assert_eq!(work.limit(), caps.reading() + 17, "its reading and one group's work");
        }
        let count = scan_count(&mut ks, Some(at), Some(&caps.vm), sent);
        assert_eq!((count.matched, count.examined), (1, 1), "sent {sent}: the same record");
        assert_eq!(count.next, next, "sent {sent}: both legs stop at one slot");
        read_its_program(&caps, &count.work, 2, units);
    }
    let strings: Vec<Vec<u8>> = (0..2_048).map(aliased).collect();
    let mut ks = residual_fixture(&[], &strings);
    let home = chain_home(&mut ks);
    let one = one_constant();
    let legs = [(Some(&caps.vm), caps.reading()), (Some(&one.vm), one.reading()), (None, 0)];
    let slots = legs.map(|(vm, reading)| {
        let (pks, next, _) = scan_docs(&mut ks, Some(home), vm, (QUOTA, 100));
        assert_eq!(pks, Vec::<Vec<u8>>::new(), "a string is no match");
        let slots = walks_what_its_reading_leaves(next, reading);
        let count = scan_count(&mut ks, Some(home), vm, QUOTA);
        assert_eq!((count.next, u64::from(count.examined)), (next, slots), "a string a slot");
        slots
    });
    assert!(slots[0] < slots[1], "VACUOUS: a longer program left its leg as many slots");
    assert!(slots[1] < slots[2], "VACUOUS: a residual left its leg as many slots as none");
}

/// The boundary of the one home a table of `aliased` keys has: where a leg
/// that read records stopped inside a group.
fn chain_home(ks: &mut Keyspace) -> ScanRaw {
    let mut at = None;
    loop {
        let leg = scan_count(ks, at, None, QUOTA);
        let next = leg.next.expect("a chain longer than a leg's work");
        if leg.examined > 0 && next.2.is_some() {
            return (next.0, next.1, None);
        }
        at = Some(next);
    }
}

/// ADR-0245 A1 on an index rows leg, under a residual at both pools' caps: a
/// leg that reads its range to its end spends an entry a record, its records'
/// units and its program's reading; one whose first record costs the whole cap
/// consumes it and ends there. Control, no residual: its entries alone.
/// Planted (`ql_reading_uncharged`), a leg read its program for no unit.
#[test]
fn a_leg_charges_its_programs_reading_on_an_index_leg() {
    let caps = both_caps();
    let docs: Vec<Doc> =
        (0..3i64).map(|i| (vec![b'a', i as u8], i, shaped(i, true, (0, 0, 0)))).collect();
    let entries = docs.len() as u64;
    let mut ks = residual_fixture(&docs, &[]);
    let (page, work) = rows(&mut ks, &None, Some(&caps.vm));
    assert_eq!((page.end, page.items.len()), (PageEnd::Exhausted, docs.len()), "the whole range");
    read_its_program(&caps, &work, entries, entries * units_of(&caps.vm, &docs[0].2));
    let (page, work) = rows(&mut ks, &None, None);
    assert_eq!((page.end, work.spent()), (PageEnd::Exhausted, entries), "the control's entries");
    let (shape, units) = cap_record(&caps.vm);
    let docs: Vec<Doc> =
        (0..2i64).map(|i| (vec![b'c', i as u8], i, shaped(i, true, shape))).collect();
    let mut ks = residual_fixture(&docs, &[]);
    let (page, work) = rows(&mut ks, &None, Some(&caps.vm));
    let first = Some((enc(0), docs[0].0.clone()));
    assert_eq!((page.end, page.frontier), (PageEnd::Budget, first), "the record at its start");
    read_its_program(&caps, &work, 1, units);
}

/// Three small matching documents under a `$.v` index.
fn three_docs() -> Vec<Doc> {
    (0..3i64).map(|i| (vec![b'a', i as u8], i, shaped(i, true, (0, 0, 0)))).collect()
}

/// ADR-0245 A1.2 on a statement's first `.SCAN` leg, sent no position: documents or
/// `COUNT(*)`, it spends what the same walk spends with no residual, its records' units and
/// its program's reading.
#[test]
fn a_statements_first_scan_leg_charges_its_programs_reading() {
    let caps = both_caps();
    let docs = three_docs();
    let mut ks = residual_fixture(&docs, &[]);
    let walked = scan_count(&mut ks, None, None, QUOTA).work.spent();
    let records = 3 * units_of(&caps.vm, &docs[0].2);
    let count = scan_count(&mut ks, None, Some(&caps.vm), QUOTA);
    assert_eq!((count.matched, count.next), (3, None), "the whole table");
    read_its_program(&caps, &count.work, walked, records);
    let (pks, _, work) = scan_docs(&mut ks, None, Some(&caps.vm), (QUOTA, 100));
    assert_eq!(pks.len(), 3, "the whole table");
    read_its_program(&caps, &work, walked, records);
}

/// ADR-0245 A1.2 on an index rows leg resumed `Within` an entry: the entry is read again and
/// its record passed unjudged, and the leg spends its entries, the two records' units left
/// and its program's reading, as its statement's first leg did.
#[test]
fn a_resumed_index_leg_charges_its_programs_reading() {
    let caps = both_caps();
    let docs = three_docs();
    let mut ks = residual_fixture(&docs, &[]);
    let first = Some((enc(0), docs[0].0.clone()));
    let (page, work) = rows(&mut ks, &first, Some(&caps.vm));
    assert_eq!((page.end, page.items.len()), (PageEnd::Exhausted, 2), "the rest of the range");
    read_its_program(&caps, &work, 3, 2 * units_of(&caps.vm, &docs[1].2));
}

/// ADR-0245 A1.2, D5: the soft mark reads the whole counter, the reading among it. Over a
/// table of strings in many homes a leg under both pools' caps ends at the first boundary
/// past three quarters of its quota, its reading counted; were it left out, the leg would
/// run on to its quota and end inside a group.
#[test]
fn a_scan_legs_soft_mark_reads_its_programs_reading() {
    let caps = both_caps();
    let strings: Vec<Vec<u8>> = (0..4_096).map(|i| format!("s:{i}").into_bytes()).collect();
    let mut ks = residual_fixture(&[], &strings);
    let leg = scan_count(&mut ks, None, Some(&caps.vm), QUOTA);
    let (_, _, within) = leg.next.expect("a table past a leg's work");
    let (spent, mark) = (leg.work.spent(), u64::from(QUOTA) * 3 / 4);
    assert!(within.is_none() && spent >= mark, "a boundary past the mark: {spent} of {mark}");
}
