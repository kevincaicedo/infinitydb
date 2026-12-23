//! `PUBSUB NUMPAT` (ADR-0248 D5, D14): a name is counted when some cell counts a receiver for it
//! at the step that reads that cell, whatever the routing index holds. Each test drives the cells
//! of one node on one thread; a frozen cell runs no iteration, so what its peers sent it stays in
//! flight. The oracle is Redis's reply to the same order of commands, written here.

use super::numsub_tests::{half_closed, reserved_names};
use super::push_order_tests::{Client, bulk, exchange, settle};
use super::wire_rig::Rig;
use super::*;

/// The kinds a list is asked of.
const KINDS: [SubKind; 1] = [SubKind::Pattern];

/// `verb`, a subscription's or its end's, for `kind`.
fn verb(kind: SubKind, ends: bool) -> &'static [u8] {
    match (kind, ends) {
        (SubKind::Channel, false) => b"SUBSCRIBE",
        (SubKind::Channel, true) => b"UNSUBSCRIBE",
        (SubKind::Pattern, false) => b"PSUBSCRIBE",
        (SubKind::Pattern, true) => b"PUNSUBSCRIBE",
    }
}

/// `verb`'s name as its confirmation spells it.
fn confirms(kind: SubKind, ends: bool) -> String {
    String::from_utf8_lossy(verb(kind, ends)).to_lowercase()
}

/// The command that lists `kind`.
fn lists(kind: SubKind) -> [&'static [u8]; 2] {
    match kind {
        SubKind::Channel => [b"PUBSUB", b"CHANNELS"],
        SubKind::Pattern => [b"PUBSUB", b"NUMPAT"],
    }
}

/// Its answer where `names`, in the order of their bytes, are live.
fn listed(kind: SubKind, names: &[&[u8]]) -> String {
    match kind {
        SubKind::Channel => {
            let names_listed: String = names.iter().map(|name| bulk(name)).collect();
            format!("*{}\r\n{names_listed}", names.len())
        }
        SubKind::Pattern => format!(":{}\r\n", names.len()),
    }
}

/// A subscriber that hung up with a reply unread is listed on no cell count, as `PUBLISH` counts
/// it on none. Control: the same subscriber before its end of stream.
#[test]
fn a_half_closed_subscriber_is_not_listed() {
    for kind in KINDS {
        for cells in [1u16, 2, 4] {
            let mut rig = Rig::new(cells);
            let mut a = Client::connect(&mut rig, 0, 100, Protocol::Resp3);
            let asker_cell = usize::from(cells) - 1;
            let mut asker = Client::connect(&mut rig, asker_cell, 101, Protocol::Resp2);
            let name = rig.key_on(cells - 1, "ch");
            exchange(&mut rig, &mut a, &[&[verb(kind, false), &name]]);
            let ask = lists(kind);
            let before = exchange(&mut rig, &mut asker, &[&ask]);
            assert_eq!(before, listed(kind, &[&name]), "live-missed: {kind:?}, {cells} cells");
            rig.hold_sends(0, a.fd, true);
            a.send(&rig, &[&[b"PING"]]);
            rig.rounds(2);
            rig.eof(0, a.fd);
            settle(&mut rig);
            assert_eq!(half_closed(&rig, 0), 1, "engagement");
            let read = exchange(&mut rig, &mut asker, &[&ask, &[b"PUBLISH", &name, b"m"]]);
            let want = listed(kind, &[]) + ":0\r\n";
            assert_eq!(read, want, "live-window-listed: {kind:?}, {cells} cells");
        }
    }
}

/// A name whose subscription waits for a frozen owner's ack is not listed, and is from its
/// confirmation. Control: none frozen.
#[test]
fn a_reservation_is_not_listed() {
    const A: usize = 0;
    const OWNER: usize = 1;
    const ASKER: usize = 2;
    for kind in KINDS {
        for frozen in [true, false] {
            let leg = format!("{kind:?}, frozen: {frozen}");
            let mut rig = Rig::new(3);
            let mut a = Client::connect(&mut rig, A, 100, Protocol::Resp3);
            let mut asker = Client::connect(&mut rig, ASKER, 101, Protocol::Resp2);
            let n = rig.key_on(1, "n");
            rig.freeze(OWNER, frozen);
            let mut confirmed = exchange(&mut rig, &mut a, &[&[verb(kind, false), &n]]);
            // The owner's ack and the asker's leg reach A's cell in one drain.
            rig.freeze(A, frozen);
            rig.freeze(OWNER, false);
            let early = exchange(&mut rig, &mut asker, &[&lists(kind)]);
            assert_eq!(reserved_names(&rig, A), usize::from(frozen), "engagement: {leg}");
            rig.freeze(A, false);
            settle(&mut rig);
            confirmed += &a.taken(&rig);
            assert_eq!(confirmed, a.confirmed(&confirms(kind, false), &n, 1), "{leg}");
            let read = early.clone() + &asker.taken(&rig);
            let live: &[&[u8]] = if frozen { &[] } else { &[&n] };
            assert_eq!(read, listed(kind, live), "live-window-listed: {leg}");
            assert_eq!(early.is_empty(), frozen, "engagement: A's cell had not answered: {leg}");
            let after = exchange(&mut rig, &mut asker, &[&lists(kind)]);
            assert_eq!(after, listed(kind, &[&n]), "the confirmed subscription is listed: {leg}");
        }
    }
}

/// B's reservation holds the owner's 0→1 unacknowledged, and C, on B's cell, is confirmed with no
/// delta of its own: the name is listed, whichever cell's operations the owner drains first.
/// Control: no cell frozen.
#[test]
fn a_second_subscriber_is_listed_while_its_cells_delta_waits() {
    const OWNER: usize = 1;
    for kind in KINDS {
        for frozen in [true, false] {
            for (near, asker_cell) in [(2, 0), (0, 2)] {
                let leg = format!("{kind:?}, B and C on {near}, frozen: {frozen}");
                let mut rig = Rig::new(3);
                let mut b = Client::connect(&mut rig, near, 100, Protocol::Resp3);
                let mut c = Client::connect(&mut rig, near, 101, Protocol::Resp3);
                let mut asker = Client::connect(&mut rig, asker_cell, 102, Protocol::Resp2);
                let n = rig.key_on(1, "n");
                rig.freeze(OWNER, frozen);
                exchange(&mut rig, &mut b, &[&[verb(kind, false), &n]]);
                let confirmed = exchange(&mut rig, &mut c, &[&[verb(kind, false), &n]]);
                assert_eq!(confirmed, c.confirmed(&confirms(kind, false), &n, 1), "{leg}");
                assert_eq!(reserved_names(&rig, near), usize::from(frozen), "engagement: {leg}");
                let early = exchange(&mut rig, &mut asker, &[&lists(kind)]);
                rig.freeze(OWNER, false);
                settle(&mut rig);
                let read = early.clone() + &asker.taken(&rig);
                assert_eq!(read, listed(kind, &[&n]), "live-second-missed: {leg}");
                assert_eq!(early.is_empty(), frozen, "engagement: the owner waited: {leg}");
            }
        }
    }
}

/// A name whose last subscription is confirmed ended is not listed while its delta waits on a
/// frozen cell, whichever cell's operations that one drains first. Control: no cell frozen.
#[test]
fn an_ended_name_is_not_listed_while_its_delta_waits() {
    const OWNER: usize = 1;
    for kind in KINDS {
        for frozen in [true, false] {
            for (a_cell, asker_cell) in [(2, 0), (0, 2)] {
                let leg = format!("{kind:?}, A on {a_cell}, frozen: {frozen}");
                let mut rig = Rig::new(3);
                let mut a = Client::connect(&mut rig, a_cell, 100, Protocol::Resp3);
                let mut asker = Client::connect(&mut rig, asker_cell, 101, Protocol::Resp2);
                let n = rig.key_on(1, "n");
                exchange(&mut rig, &mut a, &[&[verb(kind, false), &n]]);
                rig.freeze(OWNER, frozen);
                let left = exchange(&mut rig, &mut a, &[&[verb(kind, true), &n]]);
                assert_eq!(left, a.confirmed(&confirms(kind, true), &n, 0), "engagement: {leg}");
                let early = exchange(&mut rig, &mut asker, &[&lists(kind)]);
                rig.freeze(OWNER, false);
                settle(&mut rig);
                let read = early.clone() + &asker.taken(&rig);
                assert_eq!(read, listed(kind, &[]), "live-window-listed: {leg}");
                assert_eq!(early.is_empty(), frozen, "engagement: the owner waited: {leg}");
            }
        }
    }
}

/// One name subscribed on every cell is one name, each cell in turn the asker's; and a cell with a
/// name of its own beside it adds that one.
#[test]
fn a_name_on_every_cell_is_listed_once() {
    for kind in KINDS {
        for cells in [1usize, 2, 4] {
            let mut rig = Rig::new(cells as u16);
            let mut subscribers: Vec<Client> = (0..cells)
                .map(|cell| Client::connect(&mut rig, cell, 100 + cell as RawFd, Protocol::Resp3))
                .collect();
            for client in &mut subscribers {
                exchange(&mut rig, client, &[&[verb(kind, false), b"every"]]);
            }
            for asker_cell in 0..cells {
                let fd = 200 + asker_cell as RawFd;
                let mut asker = Client::connect(&mut rig, asker_cell, fd, Protocol::Resp2);
                let leg = format!("{kind:?}, asked on {asker_cell} of {cells}");
                let read = exchange(&mut rig, &mut asker, &[&lists(kind)]);
                assert_eq!(read, listed(kind, &[b"every"]), "live-listed-twice: {leg}");
            }
            let last = &mut subscribers[cells - 1];
            exchange(&mut rig, last, &[&[verb(kind, false), b"apart"]]);
            let mut asker = Client::connect(&mut rig, 0, 300, Protocol::Resp2);
            let read = exchange(&mut rig, &mut asker, &[&lists(kind)]);
            assert_eq!(read, listed(kind, &[b"apart", b"every"]), "{kind:?}, {cells} cells");
        }
    }
}

/// Rounds that a command's names, sent and answered a buffer an iteration, may take.
const NAMES_ROUNDS: usize = 256;

/// `client` subscribed to `names` of `kind`, in commands of 1,000.
fn subscribed(rig: &mut Rig, client: &mut Client, kind: SubKind, names: &[Vec<u8>]) {
    for names in names.chunks(1_000) {
        let mut argv: Vec<&[u8]> = vec![verb(kind, false)];
        argv.extend(names.iter().map(Vec::as_slice));
        client.send(rig, &[&argv]);
        rig.rounds(NAMES_ROUNDS);
    }
    let last = String::from_utf8_lossy(names.last().expect("a name")).into_owned();
    assert!(client.taken(rig).contains(&last), "engagement: the last name is confirmed");
}

/// What `asker` reads of `ask` once the node is quiet.
fn asked(rig: &mut Rig, asker: &mut Client, ask: &[&[u8]]) -> String {
    asker.send(rig, &[ask]);
    rig.rounds(NAMES_ROUNDS);
    asker.taken(rig)
}

/// Every cell's names across the edges of its pages, each once: a page's names less one, exactly,
/// and one more, two pages, and none; the empty name, a name that begins the next one, and one
/// past a page's bytes amid small ones.
#[test]
fn every_page_of_names_is_listed_once() {
    for kind in KINDS {
        for cells in [1usize, 3] {
            for count in [255usize, 256, 257, 512, 0] {
                let mut rig = Rig::new(cells as u16);
                let mut all: Vec<Vec<u8>> = Vec::new();
                for cell in 0..cells {
                    let mut client =
                        Client::connect(&mut rig, cell, 100 + cell as RawFd, Protocol::Resp3);
                    let mut names: Vec<Vec<u8>> =
                        (0..count).map(|n| format!("n{n:03}:{cell}").into_bytes()).collect();
                    if count == 0 && cell == 0 {
                        names.extend([&b""[..], b"n", b"n001", b"z"].map(<[u8]>::to_vec));
                        names.push(vec![b'q'; crate::limits::LIVE_PAGE_BYTES + 1]);
                    } else if count == 0 {
                        names.push(b"n".to_vec());
                    }
                    subscribed(&mut rig, &mut client, kind, &names);
                    all.append(&mut names);
                }
                all.sort();
                all.dedup();
                let all: Vec<&[u8]> = all.iter().map(Vec::as_slice).collect();
                for asker_cell in 0..cells {
                    let fd = 200 + asker_cell as RawFd;
                    let mut asker = Client::connect(&mut rig, asker_cell, fd, Protocol::Resp2);
                    let read = asked(&mut rig, &mut asker, &lists(kind));
                    let leg = format!("{kind:?}, {count} names, cell {asker_cell} of {cells}");
                    assert!(read == listed(kind, &all), "live-listed-twice: {leg}: {read:.60}");
                }
            }
        }
    }
}

/// The work of one page, and of one poll of the asker: 1,000 names, then three of 30,002 bytes, on
/// a lone cell and on a peer.
#[test]
fn a_page_visits_no_more_than_its_bounds() {
    const LONG: usize = 30_002;
    let small: Vec<Vec<u8>> = (0..1_000).map(|n| format!("n{n:03}").into_bytes()).collect();
    let long: Vec<Vec<u8>> = (b'a'..=b'c').map(|byte| vec![byte; LONG]).collect();
    for kind in KINDS {
        for cells in [1u16, 2] {
            let mut most = pubsub::PageRun::default();
            publish::poll_meter::take_most();
            for names in [&small, &long] {
                let mut rig = Rig::new(cells);
                let holder = usize::from(cells) - 1;
                let mut client = Client::connect(&mut rig, holder, 100, Protocol::Resp3);
                let mut asker = Client::connect(&mut rig, 0, 101, Protocol::Resp2);
                subscribed(&mut rig, &mut client, kind, names);
                let all: Vec<&[u8]> = names.iter().map(Vec::as_slice).collect();
                let read = asked(&mut rig, &mut asker, &lists(kind));
                assert!(read == listed(kind, &all), "engagement: {read:.60}");
                let registry = rig.cells[holder].plane.shared.pubsub.borrow();
                let paged = registry.most_paged_for_test();
                most.names = most.names.max(paged.names);
                most.bytes = most.bytes.max(paged.bytes);
            }
            let leg = format!("{kind:?}, {cells} cells: {most:?}");
            assert!(most.names <= crate::limits::LIVE_PAGE_NAMES, "live-page-unbounded: {leg}");
            assert!(most.bytes <= crate::limits::LIVE_PAGE_BYTES, "live-page-unbounded: {leg}");
            assert_eq!((most.names, most.bytes), (256, LONG), "engagement: {leg}");
            let poll = publish::poll_meter::take_most();
            assert_eq!((poll.merged, poll.pages), (256, 1), "live-poll-unbounded: {leg}");
        }
    }
}
