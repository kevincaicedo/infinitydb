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
/// walk's place ends and one before it, by other connections: the asker's own names, which leave
/// the lists for its own arm, are each listed once, before the walk's place and behind it; what
/// ended behind the place is not listed, and what began there is.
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
            exchange(&mut rig, &mut near, &[&[verb(kind, false), b"n000x", b"n500x"]]);
            rig.freeze(PEER, true);
            assert_eq!(exchange(&mut rig, &mut asker, &[&lists(kind)]), "", "engagement: {leg}");
            let changes: &[&[&[u8]]] =
                &[&[verb(kind, true), b"n000x", b"n500x"], &[verb(kind, false), b"a", b"n400x"]];
            exchange(&mut rig, &mut near, changes);
            // Their deltas wait for the peer, as the list does.
            if ends {
                rig.eof(asker.cell, asker.fd);
                settle(&mut rig);
            }
            assert_eq!(half_closed(&rig, 0), usize::from(ends), "engagement: {leg}");
            rig.freeze(PEER, false);
            rig.rounds(NAMES_ROUNDS);
            let mut all = own.clone();
            // Passed before it ended, and begun before the place: the first is listed, the second
            // not; its subscription is confirmed in the thaw or not, behind the walk or before it.
            all.push(b"n000x".to_vec());
            all.sort();
            let read = asker.taken(&rig);
            let all: Vec<&[u8]> = all.iter().map(Vec::as_slice).collect();
            let mut late = all.clone();
            late.push(b"n400x");
            late.sort();
            let whole = [listed(kind, &all), listed(kind, &late)];
            assert!(whole.contains(&read), "live-own-missed: {leg}: {read:.60}");
        }
    }
}

/// The deviation of a list that is no single instant's: a name that one connection or another held
/// all along is missed as it passes from the cell read last to the one read first, and one that
/// passes the other way is listed once.
#[test]
fn a_list_spans_the_command() {
    const ASKER: usize = 0;
    const HELD: usize = 1;
    const LAST: usize = 3;
    // A pattern's subscription waits for the held cell, so only a channel can pass while it is.
    let ask = lists(SubKind::Channel);
    for (first, found) in [(ASKER, true), (LAST, false)] {
        let mut rig = Rig::new(4);
        let mut asker = Client::connect(&mut rig, ASKER, 100, Protocol::Resp2);
        let mut near = Client::connect(&mut rig, ASKER, 101, Protocol::Resp3);
        let mut far = Client::connect(&mut rig, LAST, 102, Protocol::Resp3);
        let (key, ch) = (rig.key_on(1, "k"), rig.key_on(0, "ch"));
        let (leaves, enters) =
            if first == ASKER { (&mut near, &mut far) } else { (&mut far, &mut near) };
        exchange(&mut rig, leaves, &[&[b"SUBSCRIBE", &ch]]);
        rig.freeze(HELD, true);
        // One unit is left, so the legs go out one at a time, the held cell's first.
        let get: &[&[u8]] = &[b"GET", &key];
        let mut pipeline = vec![get; 31];
        pipeline.push(&ask);
        assert_eq!(exchange(&mut rig, &mut asker, &pipeline), "", "engagement: held");
        let entered = exchange(&mut rig, enters, &[&[b"SUBSCRIBE", &ch]]);
        assert_eq!(entered, enters.confirmed("subscribe", &ch, 1), "engagement");
        let left = exchange(&mut rig, leaves, &[&[b"UNSUBSCRIBE", &ch]]);
        assert_eq!(left, leaves.confirmed("unsubscribe", &ch, 0), "engagement");
        rig.freeze(HELD, false);
        settle(&mut rig);
        let live: &[&[u8]] = if found { &[&ch] } else { &[] };
        let want = asker.nil().repeat(31) + &listed(SubKind::Channel, live);
        assert_eq!(asker.taken(&rig), want, "first on {first}");
        let after = exchange(&mut rig, &mut asker, &[&ask]);
        let stands = listed(SubKind::Channel, &[&ch]);
        assert_eq!(after, stands, "with nothing held, the one that stands");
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

/// A list gives every buffer it took back to the asking cell's pool: its own walk's pages, its
/// peers' last ones and its two bodies. Control: the same cell's `GET`s.
#[test]
fn a_list_gives_its_buffers_back() {
    for kind in KINDS {
        for cells in [1u16, 2] {
            let mut rig = Rig::new(cells);
            for cell in 0..usize::from(cells) {
                let mut client =
                    Client::connect(&mut rig, cell, 100 + cell as RawFd, Protocol::Resp3);
                // Short of a pooled buffer's bound, all of them.
                let names: Vec<Vec<u8>> =
                    (0..300).map(|n| format!("{n:03}").into_bytes()).collect();
                subscribed(&mut rig, &mut client, kind, &names);
            }
            let mut asker = Client::connect(&mut rig, 0, 200, Protocol::Resp2);
            let ask = lists(kind);
            let get: &[&[u8]] = &[b"GET", b"k"];
            let pooled = [ask.as_slice(), get].map(|command| {
                let mut pooled = || {
                    asked(&mut rig, &mut asker, command);
                    rig.cells[0].plane.shared.reply_pool.borrow().len()
                };
                let warm = (0..4).map(|_| pooled()).last();
                (warm, (0..8).map(|_| pooled()).last())
            });
            for (warm, after) in pooled {
                assert_eq!(warm, after, "live-buffer-lost: {kind:?}, {cells} cells");
            }
        }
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
