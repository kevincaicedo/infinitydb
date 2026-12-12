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
    CountLeg, CountLegEnd, CountRequest, LegError, LegRequest, LegResume, LegSink, Unfit, Unheld,
    run_count_leg, run_leg,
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
    #[allow(clippy::disallowed_methods, reason = "meter: one a leg, as a command's")]
    let mut meter = EntryMeter::new();
    let read = ks.with_index(NS, BINDING, now, |view| {
        run_leg(view, request, &mut meter, Collect::with_room(room))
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
    #[allow(clippy::disallowed_methods, reason = "meter: one a leg, as a command's")]
    let mut meter = EntryMeter::new();
    let request = request(&lo, &hi);
    let read = ks.with_index(NS, BINDING, T0, |view| {
        run_leg(view, &request, &mut meter, Collect::with_room(ROOM))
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
    #[allow(clippy::disallowed_methods, reason = "meter: one a leg, as a command's")]
    let mut meter = EntryMeter::new();
    let request = request(&all, &all);
    let skewed = Collect { skewed: true, ..Collect::with_room(ROOM) };
    let read = ks.with_index(NS, BINDING, T0, |view| run_leg(view, &request, &mut meter, skewed));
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
    #[allow(clippy::disallowed_methods, reason = "meter: one a leg, as a command's")]
    let mut meter = EntryMeter::new();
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
    #[allow(clippy::disallowed_methods, reason = "meter: one a leg, as a command's")]
    let mut meter = EntryMeter::new();
    ks.with_scan(NS, T0, |view| {
        let from = at.map(|(instance, home, within)| match within {
            None => ScanPos::boundary(view, instance, home),
            Some(within) => ScanPos::in_group(view, instance, home, within),
        });
        let from = from.transpose().expect("the position is the live table's");
        let sink = ScanCollect { room: ROOM as u64, ..ScanCollect::default() };
        run_scan_leg(view, from, &request, &mut meter, sink).expect("a scan page")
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
