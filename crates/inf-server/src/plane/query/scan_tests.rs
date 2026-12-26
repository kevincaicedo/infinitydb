//! A `.SCAN` statement on its coordinator, through the rig's cells: a drain
//! pages each record once, one leg a page, cells in order; its `COUNT(*)`
//! pages sum to the records; a leg of this cell that parks is its fire's
//! receiver, read as a peer's reply; a full parked set answers `TRYAGAIN`;
//! a token of another run restarts; a scan page's stub rewritten, deleted or
//! expired between its leg and its fetch is served as its record now or
//! consumed, on a peer and on this cell; a `next` past a group is the leg's
//! error before a cursor is written; a leg's units past its quota, on its
//! error and on its answer, push its cell's next token.

use std::pin::pin;
use std::task::{Context, Poll, Waker};

use inf_doc::{CanonicalDoc, JsonParser};
use inf_fabric::FabricToken;
use inf_foundation::time::Clock;
use inf_store::{JsonSetOptions, NsMode, NsSpec};

use super::*;
use crate::limits::{QL_SCAN_PARKED_MAX, QL_SCAN_TOKEN_INTERVAL};
use crate::plane::wire_rig::Rig;

const DOCS: NsId = NsId(21);

/// A rig of `cells` cells whose `docs` namespace holds `{"v":i}` under
/// `per_cell` keys a cell.
fn rig_of(cells: u16, per_cell: usize) -> (Rig, Vec<Vec<u8>>) {
    let spec = NsSpec {
        id: DOCS,
        name: b"docs".to_vec(),
        mode: NsMode::Memory,
        fsync: None,
        policy: None,
        maxmemory: None,
        tier: None,
        path_entries_max: None,
    };
    let rig = Rig::with_namespaces(cells, &[spec]);
    let mut keys = Vec::new();
    for cell in 0..cells {
        for (i, key) in rig.keys_on(cell, "doc", per_cell).into_iter().enumerate() {
            write(&rig, cell, &key, &format!(r#"{{"v":{i}}}"#), None);
            keys.push(key);
        }
    }
    (rig, keys)
}

/// `json` at `key` on `cell`, until `deadline` if any.
fn write(rig: &Rig, cell: u16, key: &[u8], json: &str, deadline: Option<Nanos>) {
    let mut ks = rig.cells[usize::from(cell)].plane.shared.store.borrow_mut();
    let doc = JsonParser::new().parse(json.as_bytes()).expect("json");
    let doc = CanonicalDoc::validate(&doc).expect("canonical");
    let expire = deadline.map_or(inf_store::SetExpire::Clear, inf_store::SetExpire::At);
    let opts = JsonSetOptions { expire, ..JsonSetOptions::default() };
    let mut store = ks.ns_store_mut(DOCS).expect("the namespace's store");
    store.json_set(key, &doc, opts, rig.clock.now()).expect("set");
}

/// A pinned statement on cell 0, polled by the test, every cell run a round
/// between polls; `between` runs after each round until it answers true.
/// Its page, and the bytes its cell's statements held at each `Pending`.
fn page_with(
    rig: &mut Rig,
    statement: &[u8],
    token: Option<&[u8]>,
    between: &mut dyn FnMut(&mut Rig) -> bool,
) -> (Vec<u8>, Vec<u64>) {
    let shared = Rc::clone(&rig.cells[0].plane.shared);
    let units = shared.gate.borrow().units(32).expect("a task's units");
    let mut argv: Vec<&[u8]> = vec![b"INF.QL", statement];
    argv.extend(token);
    let conn = ConnKey { slot: 0, generation: 0 };
    let mut window = Window::for_test();
    let caller = (&mut window, conn);
    let mut answer = pin!(ql(&shared, &units, caller, Protocol::Resp2, &argv));
    let mut cx = Context::from_waker(Waker::noop());
    let (mut armed, mut readings) = (true, Vec::new());
    for _ in 0..256 {
        if let Poll::Ready(reply) = answer.as_mut().poll(&mut cx) {
            return match reply.expect("a vacant slot holds nothing") {
                QlReply::Whole(reply) => (reply.into_bytes(), readings),
                QlReply::Streamed(_) => panic!("a rig's page streams nothing"),
            };
        }
        readings.push(shared.node.query_gather_held_bytes.get());
        rig.clock.advance(QL_SCAN_TOKEN_INTERVAL);
        rig.rounds(1);
        if armed && between(rig) {
            armed = false;
        }
    }
    panic!("the statement never answered");
}

fn page(rig: &mut Rig, statement: &[u8], token: Option<&[u8]>) -> Vec<u8> {
    page_with(rig, statement, token, &mut |_| true).0
}

/// A page's cursor, or `None` for the null, and the rest of its bytes.
fn split(reply: &[u8]) -> (Option<Vec<u8>>, &[u8]) {
    let shown = String::from_utf8_lossy(reply).into_owned();
    let rest = reply.strip_prefix(b"*2\r\n").unwrap_or_else(|| panic!("a page: {shown}"));
    if let Some(rest) = rest.strip_prefix(b"$-1\r\n") {
        return (None, rest);
    }
    let rest = &rest[1..];
    let at = rest.iter().position(|&b| b == b'\r').expect("a length");
    let len: usize = std::str::from_utf8(&rest[..at]).expect("digits").parse().expect("a length");
    let token = rest[at + 2..at + 2 + len].to_vec();
    (Some(token), &rest[at + 2 + len + 2..])
}

/// A rows page's keys, in its order.
fn keys_of(body: &[u8]) -> Vec<Vec<u8>> {
    let text = String::from_utf8_lossy(body).into_owned();
    let mut lines = text.split("\r\n");
    let header = lines.next().expect("a body");
    let pairs: usize = header.strip_prefix('*').expect("an array").parse().expect("a count");
    let mut keys = Vec::new();
    for _ in 0..pairs / 2 {
        let _len = lines.next();
        keys.push(lines.next().expect("a key").as_bytes().to_vec());
        let _len = lines.next();
        let _doc = lines.next();
    }
    keys
}

/// A statement drained page by page: every page's keys, and its pages.
fn drain(rig: &mut Rig, statement: &[u8]) -> (Vec<Vec<u8>>, usize) {
    let (mut keys, mut pages, mut token) = (Vec::new(), 0, None);
    loop {
        pages += 1;
        let reply = page(rig, statement, token.as_deref());
        let (cursor, body) = split(&reply);
        keys.extend(keys_of(body));
        let Some(cursor) = cursor else { return (keys, pages) };
        token = Some(cursor);
        assert!(pages < 64, "every page moves");
    }
}

/// A drain at one cell, at two and at eight, the reference box's cells:
/// each record once, one leg a page, so a cell's table read whole is its
/// page and the drain one page a cell; its `COUNT(*)` pages sum to
/// `[records, records]`. Each cell walked one leg a page, none of them
/// inside a group.
#[test]
fn a_scan_drain_pages_each_record_once_cells_in_order() {
    for cells in [1u16, 2, 8] {
        let (mut rig, mut want) = rig_of(cells, 4);
        let (mut seen, pages) = drain(&mut rig, b"SELECT * FROM docs.SCAN");
        seen.sort();
        want.sort();
        assert_eq!(seen, want, "{cells} cells: each record once");
        assert_eq!(pages, usize::from(cells), "{cells} cells: one leg a page, a page a cell");
        let (mut sums, mut token) = ((0, 0), None);
        loop {
            let reply = page(&mut rig, b"SELECT COUNT(*) FROM docs.SCAN", token.as_deref());
            let (cursor, body) = split(&reply);
            let text = String::from_utf8_lossy(body).into_owned();
            let ints: Vec<u64> =
                text.split("\r\n").filter_map(|l| l.strip_prefix(':')?.parse().ok()).collect();
            sums = (sums.0 + ints[0], sums.1 + ints[1]);
            let Some(cursor) = cursor else { break };
            token = Some(cursor);
        }
        let records = want.len() as u64;
        assert_eq!(sums, (records, records), "{cells} cells: the counts sum to the records");
        let uses = rig.cells[0].plane.shared.scan.gauges().consent_uses;
        assert_eq!(uses, 2 * u64::from(cells), "{cells} cells: one use a page");
        for cell in &rig.cells {
            let gauges = cell.plane.shared.scan.gauges();
            assert_eq!((gauges.legs, gauges.legs_in_group), (2, 0), "{cells} cells");
        }
    }
}

/// A `LIMIT` caps the drain's documents across pages, and a page's items
/// are the `LIMIT` left at most: three of four records, then the null.
#[test]
fn a_scan_drain_ends_when_its_limit_is_spent() {
    let (mut rig, _) = rig_of(1, 4);
    let (seen, pages) = drain(&mut rig, b"SELECT * FROM docs.SCAN LIMIT 3");
    assert_eq!((seen.len(), pages), (3, 1), "the limit's documents, then the null");
}

/// A leg of the coordinator's own cell that finds no token parks behind the
/// cell's legs, and its fire walks it into a receiver of its statement,
/// which reads it as a peer's reply (ADR-0241 D6): with the
/// cell's token taken by a peer's leg at the statement's clock reading, the
/// page is the control's, a page of the same statement with the token free,
/// and the cell counts one paced wait.
#[test]
fn an_own_leg_that_parks_is_its_fires_receiver() {
    let (mut rig, _) = rig_of(1, 4);
    let statement = b"SELECT * FROM docs.SCAN";
    let control = page(&mut rig, statement, None);
    rig.clock.advance(QL_SCAN_TOKEN_INTERVAL);
    rig.rounds(1);
    let shared = Rc::clone(&rig.cells[0].plane.shared);
    let now = shared.now.get();
    let ask = query_leg::ScanAsk { at: None, work: inf_query::limits::QL_SCAN_QUOTA, items: None };
    let taken = shared.scan.arrive_peer(&shared, (CellId(0), FabricToken(7)), (b"", ask), now);
    assert!(matches!(taken, scan_cell::PeerArrival::Walk(_)), "the token is taken");
    let parked = page(&mut rig, statement, None);
    assert_eq!(parked, control, "the parked leg's page is the control's");
    assert_eq!(shared.scan.gauges().paced_waits, 1, "one paced wait");
}

/// The coordinator's own leg that finds its cell's parked set full answers
/// `TRYAGAIN scan capacity in use`, nothing walked (ADR-0241 D6).
#[test]
fn an_own_leg_at_a_full_parked_set_answers_tryagain() {
    let (rig, _) = rig_of(1, 2);
    let shared = Rc::clone(&rig.cells[0].plane.shared);
    let now = shared.now.get();
    let program = {
        let compiled = inf_query::partiql::compile(
            b"SELECT * FROM docs.SCAN",
            &Catalog(&shared.store.borrow()),
        )
        .expect("compiled");
        compiled.program.as_bytes().to_vec()
    };
    let items = core::num::NonZeroU32::new(1);
    let ask = query_leg::ScanAsk { at: None, work: inf_query::limits::QL_SCAN_QUOTA, items };
    for token in 0..=QL_SCAN_PARKED_MAX as u64 {
        let _ =
            shared.scan.arrive_peer(&shared, (CellId(0), FabricToken(token)), (&program, ask), now);
    }
    let argv: [&[u8]; 2] = [b"INF.QL", b"SELECT * FROM docs.SCAN"];
    let units = shared.gate.borrow().units(32).expect("a task's units");
    let conn = ConnKey { slot: 0, generation: 0 };
    let mut window = Window::for_test();
    let caller = (&mut window, conn);
    let mut answer = pin!(ql(&shared, &units, caller, Protocol::Resp2, &argv));
    let Poll::Ready(Ok(QlReply::Whole(reply))) =
        answer.as_mut().poll(&mut Context::from_waker(Waker::noop()))
    else {
        panic!("answered at once");
    };
    assert_eq!(reply.bytes(), b"-TRYAGAIN scan capacity in use\r\n");
}

/// An own leg's wait holds a route from its park until its task reads its
/// reply: with every route held by parked legs and a walked one not yet
/// read, an own arrival the pace has room for answers `Busy`, counted with
/// the parked set's refusals, and takes nothing.
#[test]
fn an_own_leg_with_every_wait_route_held_answers_busy() {
    let (rig, _) = rig_of(1, 0);
    let shared = Rc::clone(&rig.cells[0].plane.shared);
    let now = shared.now.get();
    let work = inf_query::limits::QL_SCAN_QUOTA;
    let ask = query_leg::ScanAsk { at: None, work, items: None };
    let taken = shared.scan.arrive_peer(&shared, (CellId(0), FabricToken(1)), (b"", ask), now);
    assert!(matches!(taken, scan_cell::PeerArrival::Walk(_)), "the token is taken");
    let mut waits = Vec::new();
    for _ in 0..QL_SCAN_PARKED_MAX {
        match shared.scan.arrive_here(&shared, (b"", ask), now) {
            scan_cell::HereArrival::Parked(wait) => waits.push(wait),
            scan_cell::HereArrival::Walk(_) | scan_cell::HereArrival::Busy => panic!("parked"),
        }
    }
    let at = now.saturating_add(QL_SCAN_TOKEN_INTERVAL);
    assert!(shared.scan.fire(&shared, at).is_some(), "one walked, the rest re-armed");
    let refused = shared.scan.arrive_here(&shared, (b"", ask), at);
    assert!(matches!(refused, scan_cell::HereArrival::Busy), "every route held");
    let gauges = shared.scan.gauges();
    assert_eq!((gauges.parked_refusals, gauges.paced_waits), (1, QL_SCAN_PARKED_MAX as u64));
    drop(waits);
}

/// A token of another run is void (ADR-0141 D6): its page answers the
/// restart's line, not a stale index cursor's, and the coordinator counts a
/// restart of its cursor.
#[test]
fn a_token_of_another_run_restarts_its_statement() {
    let (mut rig, _) = rig_of(2, 2);
    let reply = page(&mut rig, b"SELECT * FROM docs.SCAN", None);
    let (Some(token), _) = split(&reply) else { panic!("a cursor to the next cell") };
    let node = &rig.cells[0].plane.shared.node;
    let [a, b, c] = node.run_id.get();
    node.run_id.set([a.wrapping_add(1), b, c]);
    let restarted = page(&mut rig, b"SELECT * FROM docs.SCAN", Some(&token));
    assert_eq!(restarted, b"-ERR scan restarted, re-issue the statement\r\n");
    assert_eq!(rig.cells[0].plane.shared.scan.gauges().restarts_cursor, 1);
}

/// How a stub's record changes between its leg and its fetch.
#[derive(Clone, Copy)]
enum Change {
    None,
    Write(&'static str),
    Delete,
    Expire,
}

/// A document past one leg's bytes is its leg's one item, a stub, fetched
/// at `(b"", pk)` from its cell: changed between its leg and its fetch it is
/// served as its record now, or consumed (ADR-0237 D8.2's `Scan` row, D8.3),
/// on a peer (its leg answered, the fetch not yet arrived) and on this cell
/// (its leg parked and walked by the fire, the fetch at its task's next
/// poll). The control: unchanged, the document whole, read whole on this
/// cell and written in that step (ADR-0241 D2.4): at every `Pending` the
/// page holds at most its one receiver, 2 × 65,536 = 131,072 B. A peer's
/// document past one leg streams, which the rig does not read, so a peer's
/// rows change it. The plant `inf_canary_ql_fetch_here_across_yield` yields
/// once holding the whole read: a `Pending` past the bound.
#[test]
fn a_scan_stub_changed_between_its_leg_and_its_fetch_is_its_record_now() {
    let big: &'static str =
        Box::leak(format!(r#"{{"v":1,"pad":"{}"}}"#, "x".repeat(1 << 20)).into_boxed_str());
    let rows = [
        ("unchanged", Change::None, true),
        ("shrunk under one chunk", Change::Write(r#"{"v":1}"#), true),
        ("rewritten to fail the residual", Change::Write(r#"{"v":2}"#), false),
        ("deleted", Change::Delete, false),
        ("expired", Change::Expire, false),
    ];
    for (cell, label_cell) in [(1u16, "on a peer"), (0, "on this cell")] {
        for (label, change, found) in rows {
            if cell == 1 && matches!(change, Change::None) {
                continue;
            }
            let label = format!("{label_cell}, {label}");
            let (reply, pk) = stub_page(cell, (change, big), &label);
            let (_, body) = split(&reply);
            let want: Vec<Vec<u8>> = if found { vec![pk] } else { Vec::new() };
            assert_eq!(keys_of(body), want, "{label}");
            // Engagement: unchanged, the page's pair is the whole document.
            let whole = reply.len() > 1 << 20;
            assert_eq!(whole, matches!(change, Change::None), "{label}: {} B", reply.len());
        }
    }
}

/// The page of a stub on `cell` changed by `change` once its leg walked,
/// with the held gauge read at each `Pending` within one receiver's bound.
fn stub_page(cell: u16, (change, big): (Change, &str), label: &str) -> (Vec<u8>, Vec<u8>) {
    let statement = b"SELECT * FROM docs.SCAN WHERE v = 1";
    let (mut rig, _) = rig_of(2, 0);
    let pk = rig.key_on(cell, "big");
    write(&rig, cell, &pk, big, None);
    // Cell 0 holds nothing on a peer's row: its page is the cursor to cell 1.
    let token = (cell == 1).then(|| {
        let start = page(&mut rig, statement, None);
        split(&start).0.expect("a cursor to cell 1")
    });
    let shared = Rc::clone(&rig.cells[0].plane.shared);
    if cell == 0 {
        // The token taken, so the own leg parks and the fire walks it.
        let now = shared.now.get();
        let work = inf_query::limits::QL_SCAN_QUOTA;
        let ask = query_leg::ScanAsk { at: None, work, items: None };
        let taken = shared.scan.arrive_peer(&shared, (CellId(1), FabricToken(9)), (b"", ask), now);
        assert!(matches!(taken, scan_cell::PeerArrival::Walk(_)), "the token is taken");
    }
    let owner = usize::from(cell);
    let legs = rig.cells[owner].plane.shared.scan.gauges().legs;
    let (reply, readings) = page_with(&mut rig, statement, token.as_deref(), &mut |rig| {
        let walked = rig.cells[owner].plane.shared.scan.gauges().legs > legs;
        if walked {
            changed(rig, cell, &pk, (change, big));
        }
        walked
    });
    assert!(!readings.is_empty(), "{label}: no Pending read");
    if cell == 1 {
        // The stub's pk, a position copy, is billed across its peer fetch.
        let pk_len = pk.len() as u64;
        let billed = readings.iter().any(|&held| held >= pk_len);
        assert!(billed, "{label}: the stub's pk unbilled across its fetch: {readings:?}");
    }
    for held in readings {
        assert!(held <= 131_072, "{label}: {held} B held at a Pending, past 131,072 B");
    }
    assert_eq!(shared.node.query_gather_held_bytes.get(), 0, "{label}: held after the page");
    (reply, pk)
}

/// `change` made to `pk` on `cell`; an expiry falls due at the cell's next
/// read.
fn changed(rig: &Rig, cell: u16, pk: &[u8], (change, big): (Change, &str)) {
    match change {
        Change::None => {}
        Change::Write(json) => write(rig, cell, pk, json, None),
        Change::Expire => {
            // A store's deadline is in whole milliseconds.
            let ms = Nanos(1_000_000);
            let deadline = rig.clock.now().saturating_add(ms);
            write(rig, cell, pk, big, Some(deadline));
            // The cell's clock at its next read, past the deadline: a peer's
            // next round, or this cell's task at its next poll.
            rig.cells[usize::from(cell)].plane.shared.now.set(deadline.saturating_add(ms));
        }
        Change::Delete => {
            let mut ks = rig.cells[usize::from(cell)].plane.shared.store.borrow_mut();
            let mut store = ks.ns_store_mut(DOCS).expect("the store");
            assert!(store.del(pk, rig.clock.now()), "deleted");
        }
    }
}

/// A leg's `next` with a slot past a group is the leg's error before a
/// cursor is written (ADR-0237 A2.4): the token's decoder would refuse it as
/// `BadCursor` on the next page. The last slot of a group is a position.
#[test]
fn a_next_past_a_group_is_the_legs_error() {
    use inf_fabric::{ScanEnd, ScanPosition};
    let cells = core::num::NonZeroU16::new(2).expect("cells");
    let instance = core::num::NonZeroU64::MIN;
    let at = |slot| ScanPosition::InGroup { instance, home: 3, epoch: 0, stride: 1, slot };
    let slots = inf_store::limits::INDEX_GROUP_SLOTS as u8;
    let past = after_leg(cells, CellId(0), (ScanEnd::Budget, Some(at(slots))));
    assert!(matches!(past, Err(QlFailure::LegInternal)), "a slot past a group");
    let last = after_leg(cells, CellId(0), (ScanEnd::Budget, Some(at(slots - 1))));
    assert!(last.is_ok(), "the group's last slot");
}

/// A one-cell `.SCAN` statement over `json` alone, the page of the leg that
/// judges the record whole: the reply, and the token intervals that page's
/// leg pushed (`scan_pace_pushed_intervals`). A leg from the null has spent
/// its reading, its group and its slot before the record, so it leaves one
/// that costs the cap to the next leg, a cursor with nothing read beside it.
fn pushed_by(json: &str, statement: &str) -> (Vec<u8>, u64) {
    let (mut rig, _) = rig_of(1, 0);
    write(&rig, 0, b"doc:costly", json, None);
    let pushed = |rig: &Rig| rig.cells[0].plane.shared.scan.gauges().pushed_intervals;
    let (mut token, mut before) = (None, 0);
    for _ in 0..2 {
        let reply = page(&mut rig, statement.as_bytes(), token.as_deref());
        let unread = [&b"*0\r\n"[..], b"*2\r\n:0\r\n:0\r\n"];
        let left = reply.starts_with(b"*2\r\n$").then(|| split(&reply));
        match left {
            Some((Some(cursor), body)) if unread.contains(&body) => token = Some(cursor),
            Some(_) | None => return (reply, pushed(&rig) - before),
        }
        before = pushed(&rig);
    }
    panic!("a leg at its start left the record a second time");
}

/// A scan leg's units reach its cell's pace from its real walk, on its
/// error as on its answer (ADR-0241 A2.1; ADR-0245 D7.1, D7.6, A1.3). On one
/// cell, a record whose `[*]` walk passes the fuel cap answers the
/// statement's error on a documents leg and a `COUNT(*)` leg, at its start:
/// the leg is charged its program's reading, its group, its slot, the cap and
/// the walk's meter charges, past `QL_SCAN_QUOTA`. A record whose lookup
/// passes a quota of units in keys, `QL_RESIDUAL_STEPS_PER_WORK` keys a unit,
/// before its array is served, its meter part past the quota. Each pushes the
/// cell's next token. Control: the array alone, a leg within its quota, no
/// push. Planted (`scan_pace_overrun_undebited`), nothing is pushed; a scan
/// leg's error arm that returns no units leaves both errors unpushed.
#[test]
fn a_scan_legs_units_past_its_quota_push_its_cells_token() {
    use inf_query::limits::{QL_PREDICATE_FUEL, QL_RESIDUAL_STEPS_PER_WORK, QL_SCAN_QUOTA};
    let filter = "a[*] IN (1001, 1002, 1003, 1004)";
    let rows = format!("SELECT * FROM docs.SCAN WHERE {filter}");
    let count = format!("SELECT COUNT(*) FROM docs.SCAN WHERE {filter}");
    let (reply, pushed) = pushed_by(r#"{"a":[1001]}"#, &count);
    assert_eq!(reply, b"*2\r\n$-1\r\n*2\r\n:1\r\n:1\r\n", "the control's count");
    assert_eq!(pushed, 0, "the control: a leg within its quota pushes nothing");
    // About five fuel a number under an `IN` of four members: past the cap.
    let numbers: Vec<String> = (0..QL_PREDICATE_FUEL.div_ceil(4)).map(|n| n.to_string()).collect();
    let past_cap = format!(r#"{{"a":[{}]}}"#, numbers.join(","));
    for statement in [&rows, &count] {
        let (reply, pushed) = pushed_by(&past_cap, statement);
        assert_eq!(reply, b"-ERR predicate fuel exhausted\r\n", "{statement}");
        assert!(pushed > 0, "a leg that erred past its quota pushes the next token: {statement}");
    }
    // A key looked up is a meter step; the quota is in units, at the scale.
    let keys = u64::from(QL_SCAN_QUOTA.get()) * QL_RESIDUAL_STEPS_PER_WORK.get();
    let pads: String = (0..keys).map(|i| format!(r#""p{i}":0,"#)).collect();
    let (reply, pushed) = pushed_by(&format!(r#"{{{pads}"a":[1001]}}"#), &rows);
    let (_, body) = split(&reply);
    assert_eq!(keys_of(body), vec![b"doc:costly".to_vec()], "the record is served");
    assert!(pushed > 0, "a leg whose meter part passes its quota pushes the next token");
}

/// A leg's reading of its program reaches its cell's pace (ADR-0245 A1.3): under `a[*].b =
/// 1001`, whose reading is four units, a record of `n` objects takes 4n + 3 steps, two a unit,
/// beside its group and its slot. At 1,020 objects the leg spends its quota to the unit and
/// pushes nothing; at 1,021 it passes the quota by its reading alone and pushes one interval.
#[test]
fn a_scan_legs_reading_is_among_the_units_its_cells_pace_debits() {
    let statement = "SELECT COUNT(*) FROM docs.SCAN WHERE a[*].b = 1001";
    let record = |objects: u64| {
        let objects: Vec<String> = (0..objects).map(|n| format!(r#"{{"b":{n}}}"#)).collect();
        format!(r#"{{"a":[{}]}}"#, objects.join(","))
    };
    for (objects, intervals) in [(1_020, 0), (1_021, 1)] {
        let (reply, pushed) = pushed_by(&record(objects), statement);
        let (_, body) = split(&reply);
        assert_eq!(body, b"*2\r\n:1\r\n:1\r\n", "{objects} objects: the record's one match");
        assert_eq!(pushed, intervals, "{objects} objects: the intervals its leg pushed");
    }
}
