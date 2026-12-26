//! `PUBSUB CHANNELS` and `NUMPAT` (ADR-0248 D4, D5, D14): a name is listed when some cell counts a
//! receiver for it at the step that reads that cell, whatever the routing index holds. Each test
//! drives the cells of one node on one thread; a frozen cell runs no iteration, so what its peers
//! sent it stays in flight. The oracle is Redis's reply to the same order of commands, written
//! here.

use super::numsub_tests::{half_closed, reserved_names};
use super::push_order_tests::{Client, bulk, exchange, settle};
use super::wire_rig::Rig;
use super::*;

/// The kinds a list is asked of.
const KINDS: [SubKind; 2] = [SubKind::Pattern, SubKind::Channel];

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
            // `INFO`'s gauges are the routing index's: it bears the name until the slot is gone.
            let node = &rig.cells[usize::from(cells) - 1].plane.shared.node;
            let gauge = match kind {
                SubKind::Channel => &node.pubsub_channels,
                SubKind::Pattern => &node.pubsub_patterns,
            };
            assert_eq!(gauge.get(), 1, "live-gauge: {kind:?}, {cells} cells");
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

/// The work of one page, and of one poll of the asker: 1,000 names, then three long ones, the
/// second as long as the bound on a page's bytes past its first name, on a lone cell and on a peer.
#[test]
fn a_page_visits_no_more_than_its_bounds() {
    const LONG: usize = 30_002;
    const BOUND: usize = crate::limits::LIVE_PAGE_BYTES;
    let small: Vec<Vec<u8>> = (0..1_000).map(|n| format!("n{n:03}").into_bytes()).collect();
    let long = [(b'a', LONG), (b'b', BOUND), (b'c', LONG)];
    let long: Vec<Vec<u8>> = long.iter().map(|&(byte, length)| vec![byte; length]).collect();
    for kind in KINDS {
        for cells in [1u16, 2] {
            let mut most = pubsub::PageRun::default();
            publish::poll_meter::take_most();
            // `CHANNELS` is asked of a pattern that lists none too: a page's bounds are of the
            // names it visits.
            let patterns: &[Option<&[u8]>] = match kind {
                SubKind::Channel => &[None, Some(b"?none*")],
                SubKind::Pattern => &[None],
            };
            for (names, pattern) in [&small, &long]
                .into_iter()
                .flat_map(|names| patterns.iter().map(move |p| (names, p)))
            {
                let mut rig = Rig::new(cells);
                let holder = usize::from(cells) - 1;
                let mut client = Client::connect(&mut rig, holder, 100, Protocol::Resp3);
                let mut asker = Client::connect(&mut rig, 0, 101, Protocol::Resp2);
                subscribed(&mut rig, &mut client, kind, names);
                let all: Vec<&[u8]> = names.iter().map(Vec::as_slice).collect();
                let ask: Vec<&[u8]> = lists(kind).into_iter().chain(*pattern).collect();
                let read = asked(&mut rig, &mut asker, &ask);
                let all = if pattern.is_some() { &[][..] } else { &all[..] };
                assert!(read == listed(kind, all), "engagement: {read:.60}");
                let registry = rig.cells[holder].plane.shared.pubsub.borrow();
                let (_, paged) = registry.paged_for_test();
                most.names = most.names.max(paged.names);
                most.bytes = most.bytes.max(paged.bytes);
            }
            let leg = format!("{kind:?}, {cells} cells: {most:?}");
            assert!(most.names <= crate::limits::LIVE_PAGE_NAMES, "live-page-unbounded: {leg}");
            assert!(most.bytes <= crate::limits::LIVE_PAGE_BYTES, "live-page-unbounded: {leg}");
            assert_eq!((most.names, most.bytes), (256, BOUND), "engagement: {leg}");
            let poll = publish::poll_meter::take_most();
            assert_eq!((poll.merged, poll.pages), (256, 1), "live-poll-unbounded: {leg}");
        }
    }
}

/// The names of the asking cell are read a page a turn, however many lists ask for them and
/// whatever its peers hold, and the cell does not park while one waits.
#[test]
fn a_lists_own_pages_are_a_turn_apart() {
    const NEAR: usize = 0;
    const PAGES: usize = 6;
    for kind in KINDS {
        for cells in [1u16, 2] {
            let leg = format!("{kind:?}, {cells} cells");
            let mut rig = Rig::new(cells);
            let mut client = Client::connect(&mut rig, NEAR, 100, Protocol::Resp3);
            let count = PAGES * crate::limits::LIVE_PAGE_NAMES - 1;
            let names: Vec<Vec<u8>> = (0..count).map(|n| format!("{n:04}").into_bytes()).collect();
            subscribed(&mut rig, &mut client, kind, &names);
            let mut askers =
                [200, 201].map(|fd| Client::connect(&mut rig, NEAR, fd, Protocol::Resp2));
            askers.iter().for_each(|asker| asker.send(&rig, &[&lists(kind)]));
            let read = |rig: &Rig| rig.cells[NEAR].plane.shared.pubsub.borrow().paged_for_test().0;
            let mut turns = Vec::new();
            let mut waited = 0;
            for _ in 0..NAMES_ROUNDS {
                let before = read(&rig);
                rig.rounds(1);
                turns.extend(Some(read(&rig) - before).filter(|&pages| pages > 0));
                // The plane's own word at the loop's park decision.
                let waiting = rig.cells[NEAR].plane.shared.page_waiters.waiting();
                let vetoed = rig.cells[NEAR].plane.before_park();
                assert!(vetoed || waiting == 0, "live-page-parks: {waiting} lists wait: {leg}");
                waited += waiting;
            }
            let all: Vec<&[u8]> = names.iter().map(Vec::as_slice).collect();
            for asker in &mut askers {
                assert!(asker.taken(&rig) == listed(kind, &all), "live-missed: {leg}");
            }
            assert_eq!(turns.iter().sum::<usize>(), 2 * PAGES, "engagement: {leg}: {turns:?}");
            // The first turn takes both commands, each its first page.
            let paced = turns[0] == 2 && turns[1..].iter().all(|&pages| pages == 1);
            assert!(paced, "live-page-turns: {leg}: {turns:?}");
            assert!(waited > 0, "engagement: {leg}: a list waits past MAINTAIN's one");
        }
    }
}

/// A client half-closes behind a frozen owner's `GET`, its subscription and its list read: its own
/// `PUBLISH` would count it, so its name is listed, once beside another connection's of its cell.
/// Control: no cell frozen, so the slot is open.
#[test]
fn a_half_closed_asker_lists_itself() {
    const OWNER: usize = 1;
    for kind in KINDS {
        for frozen in [true, false] {
            let leg = format!("{kind:?}, frozen: {frozen}");
            let mut rig = Rig::new(3);
            let mut a = Client::connect(&mut rig, 0, 100, Protocol::Resp3);
            let mut other = Client::connect(&mut rig, 0, 101, Protocol::Resp3);
            let key = rig.key_on(1, "k");
            exchange(&mut rig, &mut other, &[&[verb(kind, false), b"m", b"o"]]);
            let ask = lists(kind);
            let before = exchange(&mut rig, &mut other, &[&ask]);
            assert_eq!(before, listed(kind, &[b"m", b"o"]), "engagement, another asker: {leg}");
            rig.freeze(OWNER, frozen);
            let pipeline: &[&[&[u8]]] =
                &[&[b"GET", &key], &[verb(kind, false), b"n"], &[verb(kind, false), b"o"], &ask];
            let mut read = exchange(&mut rig, &mut a, pipeline);
            assert_eq!(read.is_empty(), frozen, "engagement: the owner holds the GET: {leg}");
            rig.eof(a.cell, a.fd);
            settle(&mut rig);
            let ended = half_closed(&rig, 0);
            assert_eq!(ended, usize::from(frozen), "engagement: the slot at the thaw: {leg}");
            rig.freeze(OWNER, false);
            settle(&mut rig);
            read += &a.taken(&rig);
            let confirms = confirms(kind, false);
            let own = a.nil() + &a.confirmed(&confirms, b"n", 1) + &a.confirmed(&confirms, b"o", 2);
            assert_eq!(read, own + &listed(kind, &[b"m", b"n", b"o"]), "live-own-missed: {leg}");
        }
    }
}

/// The asker's end of stream is read between two pages of its walk, and with it a name behind the
/// walk's place ends and one before it, by another connection: the asker's own names, which leave
/// the lists for its own arm, are each listed once, before the walk's place and behind it; what
/// ended behind the place is not listed, and what began there is, once it is confirmed. A
/// pattern's subscription waits for the frozen cell, so its confirmation comes after the walk.
#[test]
fn a_walk_goes_on_by_name_past_a_change_of_its_set() {
    const PEER: usize = 1;
    for kind in KINDS {
        for ends in [true, false] {
            let leg = format!("{kind:?}, the asker's stream ends: {ends}");
            let mut rig = Rig::new(2);
            let mut asker = Client::connect(&mut rig, 0, 100, Protocol::Resp3);
            let mut near = Client::connect(&mut rig, 0, 101, Protocol::Resp3);
            let own: Vec<Vec<u8>> = (0..600).map(|n| format!("n{n:03}").into_bytes()).collect();
            subscribed(&mut rig, &mut asker, kind, &own);
            // The asking cell's channels, whose deltas wait for no peer.
            let [passed, ended, before, behind] =
                ["n000x", "n500x", "a", "n400x"].map(|stem| rig.key_on(0, stem));
            exchange(&mut rig, &mut near, &[&[verb(kind, false), &passed, &ended]]);
            rig.freeze(PEER, true);
            assert_eq!(exchange(&mut rig, &mut asker, &[&lists(kind)]), "", "engagement: {leg}");
            let changes: &[&[&[u8]]] =
                &[&[verb(kind, true), &passed, &ended], &[verb(kind, false), &before, &behind]];
            let read = exchange(&mut rig, &mut near, changes);
            let begun = read.ends_with(&near.confirmed(&confirms(kind, false), &behind, 2));
            assert_eq!(begun, kind == SubKind::Channel, "engagement: {leg}: {read}");
            if ends {
                rig.eof(asker.cell, asker.fd);
                settle(&mut rig);
            }
            assert_eq!(half_closed(&rig, 0), usize::from(ends), "engagement: {leg}");
            rig.freeze(PEER, false);
            rig.rounds(NAMES_ROUNDS);
            // Listed: the asker's, the one passed before it ended, the one begun behind the place.
            let mut all: Vec<&[u8]> = own.iter().map(Vec::as_slice).collect();
            all.push(&passed);
            all.extend(begun.then_some(&behind[..]));
            all.sort();
            let read = asker.taken(&rig);
            assert!(read == listed(kind, &all), "live-own-missed: {leg}: {read:.60}");
        }
    }
}

/// The deviation of a list that is no single instant's: a name that one connection or another held
/// all along is missed as it passes from a cell whose second page is unread to one read whole, and
/// one that passes the other way is listed once.
#[test]
fn a_list_spans_the_command() {
    const ASKER: usize = 0;
    const HELD: usize = 1;
    const LAST: usize = 3;
    /// Names of the last cell ahead of the one that passes: more than its first page.
    const AHEAD: usize = 300;
    // A pattern's subscription waits for the held cell, so only a channel can pass while it is.
    let ask = lists(SubKind::Channel);
    let ahead: Vec<Vec<u8>> = (0..AHEAD).map(|n| format!("a{n:03}").into_bytes()).collect();
    for (first, found) in [(ASKER, true), (LAST, false)] {
        let mut rig = Rig::new(4);
        let mut asker = Client::connect(&mut rig, ASKER, 100, Protocol::Resp2);
        let mut near = Client::connect(&mut rig, ASKER, 101, Protocol::Resp3);
        let mut far = Client::connect(&mut rig, LAST, 102, Protocol::Resp3);
        subscribed(&mut rig, &mut far, SubKind::Channel, &ahead);
        let ch = rig.key_on(0, "ch");
        let near_first = first == ASKER;
        let (leaves, enters, left_with, entered_with) = if near_first {
            (&mut near, &mut far, 0, AHEAD + 1)
        } else {
            (&mut far, &mut near, AHEAD, 1)
        };
        exchange(&mut rig, leaves, &[&[b"SUBSCRIBE", &ch]]);
        // The last cell's second page is asked once its first is merged, behind the held cell's.
        rig.freeze(HELD, true);
        assert_eq!(exchange(&mut rig, &mut asker, &[&ask]), "", "engagement: held");
        let entered = exchange(&mut rig, enters, &[&[b"SUBSCRIBE", &ch]]);
        assert_eq!(entered, enters.confirmed("subscribe", &ch, entered_with), "engagement");
        let left = exchange(&mut rig, leaves, &[&[b"UNSUBSCRIBE", &ch]]);
        assert_eq!(left, leaves.confirmed("unsubscribe", &ch, left_with), "engagement");
        rig.freeze(HELD, false);
        rig.rounds(NAMES_ROUNDS);
        let mut all: Vec<&[u8]> = ahead.iter().map(Vec::as_slice).collect();
        let without = listed(SubKind::Channel, &all);
        all.push(&ch);
        let with = listed(SubKind::Channel, &all);
        let read = asker.taken(&rig);
        assert!(
            read == if found { &with[..] } else { &without[..] },
            "first on {first}: {read:.60}"
        );
        let after = asked(&mut rig, &mut asker, &ask);
        assert!(after == with, "with nothing held, the one that stands: {after:.60}");
    }
}

/// `CHANNELS` of a pattern lists the names it matches, on every page of every cell's walk; one that
/// matches none, none. Control: the pattern that matches all.
#[test]
fn a_pattern_filters_every_page() {
    for cells in [1usize, 2] {
        let mut rig = Rig::new(cells as u16);
        let mut all: Vec<Vec<u8>> = Vec::new();
        for cell in 0..cells {
            let mut client = Client::connect(&mut rig, cell, 100 + cell as RawFd, Protocol::Resp3);
            let names: Vec<Vec<u8>> =
                (0..600).map(|n| format!("n{n:03}:{cell}").into_bytes()).collect();
            subscribed(&mut rig, &mut client, SubKind::Channel, &names);
            all.extend(names);
        }
        all.sort();
        let mut asker = Client::connect(&mut rig, 0, 200, Protocol::Resp2);
        // `n5*` lists none of a walk's first page.
        for (pattern, matched) in [("n?5*", Some((2, b'5'))), ("n5*", Some((1, b'5'))), ("*", None)]
        {
            let live = all.iter().map(Vec::as_slice);
            let live: Vec<&[u8]> =
                live.filter(|name| matched.is_none_or(|(at, byte)| name[at] == byte)).collect();
            let ask: &[&[u8]] = &[b"PUBSUB", b"CHANNELS", pattern.as_bytes()];
            let read = asked(&mut rig, &mut asker, ask);
            assert!(read == listed(SubKind::Channel, &live), "{pattern}, {cells}: {read:.60}");
        }
        for pattern in [&b"none*"[..], b"N*"] {
            let read = asked(&mut rig, &mut asker, &[b"PUBSUB", b"CHANNELS", pattern]);
            assert_eq!(read, "*0\r\n", "{cells} cells, {pattern:?}");
        }
    }
}

/// A pattern longer than a page's names goes out with no page: the asker matches it, and lists what
/// the same pattern a byte shorter lists, which each page's leg carries.
#[test]
fn a_long_pattern_stays_with_its_asker() {
    const SENT: usize = crate::limits::LIVE_LEG_PATTERN_BYTES;
    let mut names: Vec<Vec<u8>> = (0..600).map(|n| format!("n{n:03}").into_bytes()).collect();
    names.push(b"N500".to_vec());
    let live: Vec<&[u8]> = names[500..600].iter().map(Vec::as_slice).collect();
    for (length, sent) in [(SENT, true), (SENT + 1, false)] {
        let mut rig = Rig::new(2);
        for cell in 0..2 {
            let fd = 100 + cell as RawFd;
            let mut client = Client::connect(&mut rig, cell, fd, Protocol::Resp3);
            subscribed(&mut rig, &mut client, SubKind::Channel, &names);
        }
        let mut asker = Client::connect(&mut rig, 0, 200, Protocol::Resp2);
        let pattern = [&b"n5"[..], &vec![b'*'; length - 2]].concat();
        let read = asked(&mut rig, &mut asker, &[b"PUBSUB", b"CHANNELS", &pattern]);
        assert!(read == listed(SubKind::Channel, &live), "live-pattern: {length}: {read:.60}");
        let (_, most) = rig.cells[0].plane.shared.fabric.borrow().request_bytes();
        assert_eq!(most > SENT as u64, sent, "live-pattern-sent: {length}: {most} B out");
    }
}

/// Every page of every peer is listed however few units the command has: behind 30 and 31 `GET`s to
/// a frozen owner a leg goes out once the oldest is settled. Each cell holds two pages of names,
/// each asked for once; the last two cells hold the same, so their second pages are asked for
/// together. A poll takes a page's names at most, whatever the walks hold. Control: no `GET`, a
/// unit for each leg.
#[test]
fn a_full_window_lists_every_page() {
    const OWNER: usize = 1;
    for kind in KINDS {
        for gets in [31usize, 30, 0] {
            let leg = format!("{kind:?} behind {gets} GETs");
            let mut rig = Rig::new(4);
            let mut all: Vec<Vec<u8>> = Vec::new();
            for cell in 0..4 {
                let mut client =
                    Client::connect(&mut rig, cell, 100 + cell as RawFd, Protocol::Resp3);
                let names: Vec<Vec<u8>> =
                    (0..300).map(|n| format!("n{n:03}:{}", cell.min(2)).into_bytes()).collect();
                subscribed(&mut rig, &mut client, kind, &names);
                all.extend(names);
            }
            all.sort();
            all.dedup();
            let all: Vec<&[u8]> = all.iter().map(Vec::as_slice).collect();
            let mut asker = Client::connect(&mut rig, 0, 200, Protocol::Resp2);
            publish::poll_meter::take_most();
            let key = rig.key_on(1, "k");
            let get: &[&[u8]] = &[b"GET", &key];
            let ask = lists(kind);
            let mut pipeline = vec![get; gets];
            pipeline.push(&ask);
            rig.freeze(OWNER, true);
            assert_eq!(exchange(&mut rig, &mut asker, &pipeline), "", "engagement: {leg}");
            rig.freeze(OWNER, false);
            rig.rounds(NAMES_ROUNDS);
            let read = asker.taken(&rig);
            let want = asker.nil().repeat(gets) + &listed(kind, &all);
            assert!(read == want, "window-lost-a-page: {leg}: {} of {} B", read.len(), want.len());
            let pages =
                |cell: &wire_rig::RigCell| cell.plane.shared.pubsub.borrow().paged_for_test().0;
            let pages: Vec<usize> = rig.cells.iter().map(pages).collect();
            assert_eq!(pages, [2; 4], "window-asked-again: {leg}");
            let poll = publish::poll_meter::take_most();
            assert_eq!(poll.merged, crate::limits::LIVE_PAGE_NAMES, "live-poll-unbounded: {leg}");
        }
    }
}

/// A list gives back to the asking cell's pool every buffer it took: its walk's spent pages, the
/// last one, and its body. The pool begins with more than a list takes, or a buffer lost would be
/// made anew at the next take and the level read the same.
#[test]
fn a_list_gives_its_buffers_back() {
    const POOLED: usize = 64;
    for kind in KINDS {
        let mut rig = Rig::new(1);
        let mut client = Client::connect(&mut rig, 0, 100, Protocol::Resp3);
        // Two pages, and a reply within a pooled buffer's bound.
        let names: Vec<Vec<u8>> = (0..300).map(|n| format!("{n:03}").into_bytes()).collect();
        subscribed(&mut rig, &mut client, kind, &names);
        let mut asker = Client::connect(&mut rig, 0, 200, Protocol::Resp2);
        asked(&mut rig, &mut asker, &lists(kind));
        for _ in 0..POOLED {
            rig.cells[0].plane.shared.recycle_reply_buf(Vec::with_capacity(16));
        }
        let level = |rig: &Rig| rig.cells[0].plane.shared.reply_pool.borrow().len();
        let before = level(&rig);
        assert!(before >= POOLED, "engagement: {before}");
        for _ in 0..8 {
            asked(&mut rig, &mut asker, &lists(kind));
        }
        assert_eq!(level(&rig), before, "live-buffer-lost: {kind:?}");
    }
}

/// A leg that asks for neither a `NUMSUB` nor a `LIVE` answer is refused, never read as one of
/// them. Control: a `LIVE` leg.
#[test]
fn a_leg_of_another_question_is_refused() {
    let rig = Rig::new(2);
    for (question, answers) in [(&b"LIVE"[..], true), (b"CHANNELS", false)] {
        let argv: [&[u8]; 4] = [b"INF.PUBSUB", question, b"c", b"-"];
        let shared = &rig.cells[0].plane.shared;
        let (mut scratch, mut staged) = (ReplyStream::new(Vec::new()), Vec::new());
        let token = FabricToken(0);
        publish::handle_pubsub_apply(shared, CellId(1), token, &argv, &mut scratch, &mut staged);
        let answered = matches!(staged[..], [(_, _, StagedReply::Bytes(..))]);
        assert_eq!(answered, answers, "live-leg-misread");
        assert_eq!(matches!(staged[..], [(_, _, StagedReply::Refused)]), !answers);
    }
}

/// A cell that cannot answer a page is the list's error, whole: a list whose number is past its
/// members (which no transition makes) refuses its leg, and its own cell's command. Control: the
/// list as it was.
#[test]
fn a_cell_without_a_page_is_the_lists_error() {
    const NEAR: usize = 1;
    for (asker_cell, overcounted) in [(0, true), (NEAR, true), (0, false), (NEAR, false)] {
        let leg = format!("asker on {asker_cell}, overcounted: {overcounted}");
        let mut rig = Rig::new(2);
        let mut a = Client::connect(&mut rig, NEAR, 100, Protocol::Resp3);
        let mut asker = Client::connect(&mut rig, asker_cell, 101, Protocol::Resp2);
        exchange(&mut rig, &mut a, &[&[b"SUBSCRIBE", b"broken", b"sound"]]);
        if overcounted {
            rig.cells[NEAR].plane.shared.pubsub.borrow_mut().overcount_for_test(b"broken");
        }
        let read = exchange(&mut rig, &mut asker, &[&lists(SubKind::Channel)]);
        let want = if overcounted {
            "-ERR cross-cell execution failed\r\n".to_owned()
        } else {
            listed(SubKind::Channel, &[b"broken", b"sound"])
        };
        assert_eq!(read, want, "live-shortened: {leg}");
    }
}

/// How a list ends before its last page.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Cut {
    /// Its client's connection is reset.
    Reset,
    /// Its client's sends fail.
    SendsFail,
    /// One peer refuses its page while another's is still out.
    PageFails,
}

/// A list cut short while a page is out gives back all it took of the asking cell once that page
/// lands: its units, its holders, its pair's bytes and its task, and the next one lists every name.
#[test]
fn a_list_cut_short_gives_everything_back() {
    const REFUSES: usize = 1;
    const HELD: usize = 2;
    for cut in [Cut::Reset, Cut::SendsFail, Cut::PageFails] {
        let mut rig = Rig::new(3);
        let names: Vec<Vec<u8>> = (0..600).map(|n| format!("n{n:03}").into_bytes()).collect();
        for cell in 0..3 {
            let fd = 100 + cell as RawFd;
            let mut client = Client::connect(&mut rig, cell, fd, Protocol::Resp3);
            subscribed(&mut rig, &mut client, SubKind::Channel, &names);
        }
        let held = |rig: &Rig| {
            let shared = &rig.cells[0].plane.shared;
            let (gate, fabric) = (shared.gate.borrow(), shared.fabric.borrow());
            let tasks = rig.cells[0].reactor.executor().live_tasks();
            let bytes = fabric.request_bytes().0;
            (gate.units_free(), gate.holders(), bytes, tasks, rig.cells[0].plane.connections())
        };
        let ask = lists(SubKind::Channel);
        let before = held(&rig);
        let mut asker = Client::connect(&mut rig, 0, 200, Protocol::Resp2);
        if cut == Cut::PageFails {
            rig.cells[REFUSES].plane.shared.pubsub.borrow_mut().overcount_for_test(b"n300");
        }
        rig.freeze(HELD, true);
        assert_eq!(exchange(&mut rig, &mut asker, &[&ask]), "", "engagement: {cut:?}");
        match cut {
            Cut::Reset => rig.reset(asker.cell, asker.fd),
            Cut::SendsFail => rig.fail_sends(asker.cell, asker.fd),
            Cut::PageFails => {}
        }
        settle(&mut rig);
        assert!(held(&rig).1 > before.1, "engagement: a page is out: {cut:?}");
        rig.freeze(HELD, false);
        rig.rounds(NAMES_ROUNDS);
        rig.eof(asker.cell, asker.fd);
        settle(&mut rig);
        assert_eq!(held(&rig), before, "live-cut-kept: {cut:?}");
    }
}

/// A cell that routes locally is an island: `CHANNELS`, `NUMPAT` and `NUMSUB` answer for its own
/// subscribers alone, whom alone a `PUBLISH` there reaches. Control: the subscriber's cell.
#[test]
fn a_cell_that_routes_locally_answers_for_itself() {
    const NEAR: usize = 0;
    let mut rig = Rig::local_only(2);
    let mut a = Client::connect(&mut rig, NEAR, 100, Protocol::Resp3);
    // The other cell's by its slot, so that a natural route would ask that cell.
    let ch = rig.key_on(1, "ch");
    exchange(&mut rig, &mut a, &[&[b"SUBSCRIBE", &ch], &[b"PSUBSCRIBE", b"none?"]]);
    for (cell, count) in [(NEAR, 1), (1, 0)] {
        let mut asker = Client::connect(&mut rig, cell, 200, Protocol::Resp2);
        let asked: &[&[&[u8]]] = &[
            &lists(SubKind::Channel),
            &lists(SubKind::Pattern),
            &[b"PUBSUB", b"NUMSUB", &ch],
            &[b"PUBLISH", &ch, b"m"],
        ];
        let read = exchange(&mut rig, &mut asker, asked);
        let live = |kind| listed(kind, &[&ch[..]][..count]);
        let (channels, patterns) = (live(SubKind::Channel), live(SubKind::Pattern));
        let want = format!("{channels}{patterns}*2\r\n{}:{count}\r\n:{count}\r\n", bulk(&ch));
        assert_eq!(read, want, "live-island: cell {cell}");
    }
}

/// What a schedule's client sent, in its pipeline's order.
enum Sent {
    Subscribe(SubKind, Vec<Vec<u8>>),
    /// With no name, every name held.
    Unsubscribe(SubKind, Vec<Vec<u8>>),
    Get,
    /// The three questions.
    Ask,
}

/// The next frame of `wire`, its elements where it is an array or a push, and the rest.
fn frame_of(wire: &str) -> (Vec<&str>, &str) {
    let (head, mut rest) = wire.split_once("\r\n").expect("a whole line");
    let elements = match head.as_bytes()[0] {
        b'*' | b'>' => head[1..].parse::<usize>().expect("a count"),
        _ => return (vec![head], rest),
    };
    let mut frame = Vec::with_capacity(elements);
    for _ in 0..elements {
        let (head, after) = rest.split_once("\r\n").expect("a whole line");
        match head.strip_prefix('$') {
            Some(length) => {
                let length: usize = length.parse().expect("a length");
                frame.push(&after[..length]);
                rest = &after[length + 2..];
            }
            None => {
                frame.push(head);
                rest = after;
            }
        }
    }
    (frame, rest)
}

/// Names a schedule draws from, and the bound its connections' subscriptions are held to.
const DRAWN: usize = 7;
const BOUND_NAMES: u64 = 5;

/// Random pipelines of three clients on one to three cells whose iterations a freeze stalls: a
/// subscription, some past the connection's bound and refused whole, its end, all its ends at once,
/// and the three questions between them, with an end of stream at any step. What an asker holds at
/// its question's place is listed, counted and summed for it, whatever its slot; nothing is listed
/// that no client ever held; and at rest the three answers are one set.
#[test]
fn an_asker_is_in_each_answer_at_every_step_of_its_own() {
    use std::collections::BTreeSet;
    let _lowered = pubsub_cost_tests::Lowered::to(SubKind::Channel, BOUND_NAMES, 2, 3);
    let mut state = 0x57C4_u64;
    let mut below = move |limit: usize| {
        state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_889);
        (state >> 33) as usize % limit
    };
    let (mut refused, mut ended_asks, mut own) = (0, 0, 0);
    let name = |n: usize| format!("n{n}").into_bytes();
    let numsub: Vec<Vec<u8>> = (0..DRAWN).map(name).collect();
    let numsub: Vec<&[u8]> =
        [&b"PUBSUB"[..], b"NUMSUB"].into_iter().chain(numsub.iter().map(Vec::as_slice)).collect();
    for round in 0..150 {
        let cells = 1 + below(3);
        let mut rig = Rig::new(cells as u16);
        let mut clients: Vec<(Client, Vec<Sent>, bool)> = (0..3)
            .map(|at| {
                let fd = 100 + at as RawFd;
                (Client::connect(&mut rig, below(cells), fd, Protocol::Resp3), Vec::new(), false)
            })
            .collect();
        let key = rig.key_on(cells as u16 - 1, "k");
        for _ in 0..30 {
            let at = below(clients.len());
            let cell = below(cells);
            match below(8) {
                0 => rig.freeze(cell, true),
                1 => rig.freeze(cell, false),
                2 => rig.rounds(1 + below(3)),
                3 if below(4) == 0 && !clients[at].2 => {
                    let (client, sent, ended) = &mut clients[at];
                    *ended = true;
                    ended_asks += sent.iter().filter(|sent| matches!(sent, Sent::Ask)).count();
                    rig.eof(client.cell, client.fd);
                }
                _ if clients[at].2 => {}
                draw => {
                    let (client, sent, _) = &mut clients[at];
                    let kind = KINDS[below(2)];
                    let mut names: Vec<Vec<u8>> =
                        (0..1 + below(3)).map(|_| name(below(DRAWN))).collect();
                    names.dedup();
                    if draw == 7 {
                        client.send(&rig, &[&[b"GET", &key]]);
                        sent.push(Sent::Get);
                    }
                    let ends = draw >= 6;
                    if ends && below(3) == 0 {
                        names.clear();
                    }
                    let mut argv: Vec<&[u8]> = vec![verb(kind, ends)];
                    argv.extend(names.iter().map(Vec::as_slice));
                    client.send(&rig, &[&argv]);
                    let [channels, patterns] = [lists(SubKind::Channel), lists(SubKind::Pattern)];
                    client.send(&rig, &[&channels, &patterns, &numsub]);
                    sent.push(match ends {
                        true => Sent::Unsubscribe(kind, names),
                        false => Sent::Subscribe(kind, names),
                    });
                    sent.push(Sent::Ask);
                }
            }
        }
        (0..cells).for_each(|cell| rig.freeze(cell, false));
        rig.rounds(NAMES_ROUNDS);
        let mut ever: BTreeSet<Vec<u8>> = BTreeSet::new();
        for (_, sent, _) in &clients {
            for sent in sent {
                if let Sent::Subscribe(SubKind::Channel, names) = sent {
                    ever.extend(names.iter().cloned());
                }
            }
        }
        let mut live = [BTreeSet::new(), BTreeSet::new()];
        for (at, (client, sent, ended)) in clients.iter_mut().enumerate() {
            let leg =
                format!("round {round}, {cells} cells, client {at}, its stream ended: {ended}");
            let wire = client.taken(&rig);
            let mut rest = &wire[..];
            let mut held = [BTreeSet::new(), BTreeSet::new()];
            let mut take = || {
                assert!(!rest.is_empty(), "live-own-missed: an answer: {leg}");
                let (frame, after) = frame_of(rest);
                rest = after;
                frame
            };
            for (place, sent) in sent.iter().enumerate() {
                match sent {
                    Sent::Get => assert_eq!(take(), ["_"], "{leg}"),
                    Sent::Subscribe(kind, names) => {
                        for (at, name) in names.iter().enumerate() {
                            let frame = take();
                            if at == 0 && frame[0].starts_with('-') {
                                refused += 1;
                                break;
                            }
                            assert_eq!(frame[1].as_bytes(), name, "{leg}, {place}");
                            held[usize::from(*kind == SubKind::Pattern)].insert(name.clone());
                        }
                    }
                    Sent::Unsubscribe(kind, names) => {
                        let held = &mut held[usize::from(*kind == SubKind::Pattern)];
                        let frames = if names.is_empty() { held.len().max(1) } else { names.len() };
                        for _ in 0..frames {
                            let frame = take();
                            held.remove(frame[1].as_bytes());
                        }
                    }
                    Sent::Ask => {
                        let (listed, counted, summed) = (take(), take(), take());
                        let step = format!("{leg}, {place}: {listed:?}");
                        assert!(listed.is_sorted_by(|a, b| a < b), "live-listed-twice: {step}");
                        for name in &held[0] {
                            let name = std::str::from_utf8(name).expect("a text name");
                            assert!(listed.contains(&name), "live-own-missed: {name}: {step}");
                            let at = summed.iter().position(|part| *part == name);
                            let sum = summed[at.expect("asked") + 1];
                            assert_ne!(sum, ":0", "live-own-missed: NUMSUB of {name}: {step}");
                            own += 1;
                        }
                        let count: usize = counted[0][1..].parse().expect("a count");
                        assert!(count >= held[1].len(), "live-own-missed: {count}: {step}");
                        let known = listed.iter().all(|name| ever.contains(name.as_bytes()));
                        assert!(known, "live-window-listed: {step}");
                    }
                }
            }
            assert_eq!(rest, "", "{leg}");
            if !*ended {
                live.iter_mut().zip(held).for_each(|(live, held)| live.extend(held));
            }
        }
        let mut asker = Client::connect(&mut rig, below(cells), 200, Protocol::Resp2);
        let read = asked(&mut rig, &mut asker, &lists(SubKind::Channel));
        let names: Vec<&[u8]> = live[0].iter().map(Vec::as_slice).collect();
        assert_eq!(read, listed(SubKind::Channel, &names), "live-follows-numsub: round {round}");
        let read = asked(&mut rig, &mut asker, &lists(SubKind::Pattern));
        assert_eq!(read, format!(":{}\r\n", live[1].len()), "live-follows-numsub: round {round}");
    }
    let engaged = format!("{refused} refused, {ended_asks} asked and ended, {own} own names");
    assert!(refused > 50 && ended_asks > 50 && own > 1_000, "engagement: {engaged}");
}
