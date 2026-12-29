//! What a connection reads behind its own commands (ADR-0278 D1). An owner runs
//! a statement's legs, an index's and a namespace's change, a node setting and a
//! checkpoint's request as it reads them, ahead of the commands its apply pump
//! holds. So each waits at its origin for its connection's own in a durable
//! namespace, and for nothing else.

use super::*;

const FLAT: &[u8] = b"flat";
const MEMORY: &[u8] = b"mem";
/// Whose writes take the staging buffer, so no statement reads them.
const FILL: &[u8] = b"fill";
const OLD: &[u8] = b"{\"v\":1}";
const NEW: &[u8] = b"{\"v\":2}";
const BY_INDEX: &[u8] = b"SELECT * FROM flat WHERE v = 2";
const COUNT: &[u8] = b"SELECT COUNT(*) FROM flat WHERE v = 2";
const SCAN: &[u8] = b"SELECT * FROM flat.SCAN";

/// A node with a flat durable namespace, one document of it at `owner`, an index
/// that serves it, and a client of the next cell, the owner's own on a node of
/// one.
struct Own {
    rig: Rig,
    cells: u16,
    owner: usize,
    client: usize,
    key: Vec<u8>,
    /// Clients of the owner's cell, whose writes take its staging buffer.
    near: Vec<usize>,
    filled: usize,
}

impl Own {
    fn new(cells: u16, owner: usize) -> Own {
        let mut rig = Rig::new(cells, EVERYSEC, b"4kb", None);
        let setup = rig.connect(owner);
        for ns in [FLAT, FILL] {
            let create: [&[u8]; 7] =
                [b"INF.NS", b"CREATE", ns, b"MODE", b"durable", b"FSYNC", b"everysec"];
            assert_eq!(rig.call(setup, &create), OK);
        }
        let memory: [&[u8]; 5] = [b"INF.NS", b"CREATE", MEMORY, b"MODE", b"memory"];
        let index: [&[u8]; 9] =
            [b"INF.IDX", b"CREATE", b"byv", b"ON", FLAT, b"PATH", b"$.v", b"TYPE", b"i64"];
        assert_eq!(rig.call(setup, &memory), OK);
        assert_eq!(rig.call(setup, &index), OK);
        let near: Vec<usize> = (0..1_000).map(|_| rig.connect(owner)).collect();
        near.iter().for_each(|&user| rig.send(user, &[b"INF.NS", b"USE", FILL]));
        rig.drain();
        near.iter().for_each(|&user| assert_eq!(rig.replies(user), [OK]));
        let client = rig.connect((owner + 1) % usize::from(cells));
        assert_eq!(rig.call(client, &[b"INF.NS", b"USE", FLAT]), OK);
        let key = owned_by(cells, owner, "doc", 0);
        let mut own = Own { rig, cells, owner, client, key, near, filled: 0 };
        let first = own.write(OLD);
        assert_eq!(own.rig.call(client, &argv(&first)), OK);
        for _ in 0..STALL_STEPS {
            if own.rig.call(client, &[b"INF.QL", BY_INDEX]).starts_with(b"*") {
                return own;
            }
            own.rig.settle();
        }
        panic!("the index never served");
    }

    fn write(&self, document: &[u8]) -> Vec<Vec<u8>> {
        [&b"JSON.SET"[..], &self.key, b"$", document].map(<[u8]>::to_vec).to_vec()
    }

    fn point(&self) -> Vec<u8> {
        [&b"SELECT * FROM flat WHERE $key = '"[..], &self.key, b"'"].concat()
    }

    /// The device takes no barrier, and the owner's staging has no room for a
    /// write of one byte.
    fn fill(&mut self) {
        let Own { rig, cells, owner, near, filled, .. } = self;
        rig.withhold(Some(|_: &Path| true), None);
        for len in [3_000, 300, 1] {
            let full = (0..near.len()).any(|_| {
                let writer = near[*filled % near.len()];
                let key = owned_by(*cells, *owner, "fill", *filled % near.len());
                *filled += 1;
                rig.send(writer, &[b"SET", &key, &vec![b'f'; len]]);
                rig.settle();
                rig.clients[writer].owed > 0
            });
            assert!(full, "VACUOUS: the staging was never full for {len} bytes");
        }
    }

    /// The device serves again, and every client has its replies.
    fn release(&mut self) -> Vec<Vec<u8>> {
        self.rig.withhold(None, None);
        self.rig.drain();
        self.near.iter().for_each(|&user| self.rig.clients[user].replies.clear());
        self.rig.replies(self.client)
    }

    /// The commands held at their origins so far.
    fn holds(&self) -> u64 {
        self.rig.node().nodes.iter().map(|node| node.program_holds.get()).sum()
    }

    /// Sends `statement` behind the connection's own write, which waits for room,
    /// and a read of it: the page is the one the same statement answers at rest.
    fn behind_its_write(mut self, statement: &[&[u8]]) {
        let what = String::from_utf8_lossy(statement[1]).into_owned();
        let what = format!("{what}, {} cells", self.cells);
        let before = self.rig.call(self.client, statement);
        self.fill();
        let write = self.write(NEW);
        self.rig.send(self.client, &argv(&write));
        self.rig.send(self.client, &[b"JSON.GET", &self.key]);
        self.rig.send(self.client, statement);
        self.rig.settle();
        assert_eq!(self.rig.clients[self.client].owed, 3, "VACUOUS: the write found room");
        let replies = self.release();
        let rest = self.rig.call(self.client, statement);
        assert_ne!(before, rest, "VACUOUS: the write changed no page of {what}");
        assert_eq!(replies[..2], [OK.to_vec(), bulk(NEW)], "{what}");
        assert!(replies[2] == rest, "program-passed-its-own: {what}: {}", text(&replies[2]));
        assert_eq!(self.holds() > 0, self.cells > 1, "a node of one cell sends no leg");
        self.rig.finish();
    }
}

fn argv(owned: &[Vec<u8>]) -> Vec<&[u8]> {
    owned.iter().map(Vec::as_slice).collect()
}

fn text(reply: &[u8]) -> String {
    reply.escape_ascii().to_string()
}

/// The cursor of a page that has one.
fn cursor(page: &[u8]) -> Vec<u8> {
    let at = page.strip_prefix(b"*2\r\n$").expect("a page");
    let line = at.iter().position(|&b| b == b'\r').expect("a length");
    let len: usize = std::str::from_utf8(&at[..line]).expect("digits").parse().expect("a cursor");
    at[line + 2..][..len].to_vec()
}

/// A statement by `$key` shows the write its connection sent before it, though
/// the write waits for room at the cell they share.
#[test]
fn a_point_statement_shows_its_connections_parked_write() {
    for cells in [1, 2, 3] {
        let own = Own::new(cells, OWNER);
        let point = own.point();
        own.behind_its_write(&[b"INF.QL", &point]);
    }
}

/// The same of a statement every cell answers: by an index, its count, and the
/// first page of a scan.
#[test]
fn a_scattered_statement_shows_its_connections_parked_write() {
    for cells in [1, 2, 3] {
        for statement in [BY_INDEX, COUNT, SCAN] {
            Own::new(cells, OWNER).behind_its_write(&[b"INF.QL", statement]);
        }
    }
}

/// The same of a page a cursor asks for: the document is the last cell's, whose
/// part of the scan no first page reads.
#[test]
fn a_later_page_shows_its_connections_parked_write() {
    for cells in [2, 3] {
        let mut own = Own::new(cells, usize::from(cells) - 1);
        let mut page = own.rig.call(own.client, &[b"INF.QL", SCAN]);
        for _ in 2..cells {
            page = own.rig.call(own.client, &[b"INF.QL", SCAN, &cursor(&page)]);
        }
        let cursor = cursor(&page);
        own.behind_its_write(&[b"INF.QL", SCAN, &cursor]);
    }
}

/// A read of the connection that waits behind another connection's write answers
/// the newer value, so a statement behind the read never shows the older one.
#[test]
fn a_statement_shows_no_older_value_than_the_read_before_it() {
    for cells in [2, 3] {
        for by_index in [false, true] {
            let mut own = Own::new(cells, OWNER);
            let statement = if by_index { BY_INDEX.to_vec() } else { own.point() };
            let other = own.rig.connect(own.rig.clients[own.client].cell);
            assert_eq!(own.rig.call(other, &[b"INF.NS", b"USE", FLAT]), OK);
            own.fill();
            let write = own.write(NEW);
            own.rig.send(other, &argv(&write));
            own.rig.settle();
            own.rig.send(own.client, &[b"JSON.GET", &own.key]);
            own.rig.send(own.client, &[b"INF.QL", &statement]);
            own.rig.settle();
            let owed = [other, own.client].map(|client| own.rig.clients[client].owed);
            assert_eq!(owed, [1, 2], "VACUOUS: the read waits behind no write");
            let replies = own.release();
            assert_eq!(replies[0], bulk(NEW), "VACUOUS: the read ran before the write");
            let rest = own.rig.call(own.client, &[b"INF.QL", &statement]);
            assert!(replies[1] == rest, "older-than-the-read: {}", text(&replies[1]));
            own.rig.finish();
        }
    }
}

/// An index's change, a checkpoint's request and a namespace's change wait for
/// the write before them: it takes effect, and in the namespace it was sent in.
#[test]
fn every_other_program_waits_for_its_connections_parked_write() {
    let programs: [&[&[u8]]; 7] = [
        &[b"INF.IDX", b"LIST"],
        &[b"INF.IDX", b"REBUILD", b"byv", b"ON", FLAT],
        &[b"INF.IDX", b"CREATE", b"byw", b"ON", FLAT, b"PATH", b"$.w", b"TYPE", b"i64"],
        &[b"INF.IDX", b"DROP", b"byw", b"ON", FLAT],
        &[b"INF.CKPT"],
        &[b"BGSAVE"],
        &[b"INF.NS", b"DROP", FLAT],
    ];
    let mut own = Own::new(2, OWNER);
    for program in programs {
        let what = text(&program.concat());
        own.fill();
        let (write, holds) = (own.write(NEW), own.holds());
        own.rig.send(own.client, &argv(&write));
        own.rig.send(own.client, program);
        own.rig.settle();
        assert_eq!(own.rig.clients[own.client].owed, 2, "VACUOUS: the write found room");
        assert!(own.holds() > holds, "program-passed-its-own: {what}");
        let replies = own.release();
        assert_eq!(replies[0], OK, "{what}");
        assert!(!replies[1].starts_with(b"-"), "{what}: {}", text(&replies[1]));
    }
    own.rig.finish();
}

/// A statement waits for the last of them: a read answered before the write, by
/// a third cell, or one of the client's own cell behind it lets no statement by.
#[test]
fn a_statement_waits_for_the_last_of_its_own() {
    for (cell, first) in [(2, true), (1, true), (1, false)] {
        let mut own = Own::new(3, OWNER);
        let (write, point) = (own.write(NEW), own.point());
        let other = owned_by(3, cell, "other", 0);
        let read: [&[u8]; 2] = [b"JSON.GET", &other];
        own.fill();
        if first {
            own.rig.send(own.client, &read);
        }
        own.rig.send(own.client, &argv(&write));
        if !first {
            own.rig.send(own.client, &read);
        }
        own.rig.send(own.client, &[b"INF.QL", &point]);
        own.rig.settle();
        let owed = if first { 2 } else { 3 };
        assert_eq!(own.rig.clients[own.client].owed, owed, "VACUOUS: the write found room");
        let page = own.release().pop().expect("the page");
        let rest = own.rig.call(own.client, &[b"INF.QL", &point]);
        assert!(page == rest, "program-passed-its-own: {}", text(&page));
        own.rig.finish();
    }
}

/// The same of a tiered namespace, whose blob write waits in a lane: other blob
/// writes hold the window's units.
#[test]
fn a_drop_waits_for_its_connections_blob_write() {
    let mut rig = Rig::new(2, EVERYSEC, b"4kb", None);
    let writers = rig.users(ORIGIN, WINDOW_ENTRIES);
    let user = rig.users(ORIGIN, 1)[0];
    rig.withhold(Some(is_extent), None);
    for (n, &writer) in writers.iter().enumerate() {
        rig.send(writer, &[b"SET", &owned("w", n), &blob(b'w')]);
    }
    rig.settle();
    rig.send(user, &[b"SET", &owned("blob", 0), &blob(b'a')]);
    rig.send(user, &[b"INF.NS", b"DROP", NS_NAME]);
    rig.settle();
    assert_eq!(rig.clients[user].owed, 2, "VACUOUS: the write found a unit");
    rig.withhold(None, None);
    rig.drain();
    let replies = rig.replies(user);
    assert_eq!(replies, [OK, OK], "program-passed-its-own: {}", text(&replies.concat()));
    rig.finish();
}

/// A node's memory limit judges no write its connection sent before it.
#[test]
fn a_config_set_waits_for_its_connections_parked_write() {
    let mut own = Own::new(2, OWNER);
    own.fill();
    let write = own.write(NEW);
    own.rig.send(own.client, &argv(&write));
    own.rig.send(own.client, &[b"CONFIG", b"SET", b"maxmemory", b"1"]);
    own.rig.settle();
    assert_eq!(own.rig.clients[own.client].owed, 2, "VACUOUS: the write found room");
    let replies = own.release();
    assert_eq!(replies, [OK, OK], "program-passed-its-own: the limit judged the write before it");
    own.rig.finish();
}

/// A held statement goes on, whatever ends the wait of the write before it: its
/// connection closes, its namespace is dropped, or the node stops.
#[test]
fn a_held_statement_never_waits_for_ever() {
    for end in ["close", "drop", "stop"] {
        let mut own = Own::new(2, OWNER);
        let other = own.rig.connect(OWNER);
        let (write, point) = (own.write(NEW), own.point());
        own.fill();
        own.rig.send(own.client, &argv(&write));
        own.rig.send(own.client, &[b"INF.QL", &point]);
        own.rig.settle();
        assert!(own.holds() > 0, "VACUOUS: the statement is not held");
        match end {
            "close" => {
                own.rig.close(own.client);
                own.rig.settle();
                own.release();
                let read = [&b"INF.QL"[..], &point];
                let shown = own.rig.call(other, &read);
                assert!(shown.windows(NEW.len()).any(|at| at == NEW), "{}", text(&shown));
            }
            "drop" => {
                own.rig.send(other, &[b"INF.NS", b"DROP", FLAT]);
                own.rig.settle();
                assert_eq!(own.release().len(), 2, "held-for-ever");
                assert_eq!(own.rig.replies(other), [OK]);
            }
            _ => {
                // The write is still to come when the stop begins.
                own.rig.withhold(None, None);
                own.rig.stop();
                continue;
            }
        }
        own.rig.finish();
    }
}

/// Statements with nothing of their connection out in a durable namespace are
/// never held: a pipeline of them, and one behind a read of a memory namespace
/// or of a numbered database, whose leg is out beside the read.
#[test]
fn a_statement_waits_for_nothing_that_cannot_park() {
    let mut own = Own::new(2, OWNER);
    let point = own.point();
    let page = own.rig.call(own.client, &[b"INF.QL", &point]);
    (0..16).for_each(|_| own.rig.send(own.client, &[b"INF.QL", &point]));
    own.rig.drain();
    assert_eq!(own.rig.replies(own.client), vec![page; 16]);
    assert_eq!(own.holds(), 0, "held-for-nothing: a statement behind statements");

    // The connection's last command of the durable namespace is answered.
    let get: [&[u8]; 2] = [b"JSON.GET", &own.key];
    let elsewhere: [&[&[u8]]; 2] = [&[b"INF.NS", b"USE", MEMORY], &[b"SELECT", b"0"]];
    for switch in elsewhere {
        assert_eq!(own.rig.call(own.client, &[b"INF.NS", b"USE", FLAT]), OK);
        assert_eq!(own.rig.call(own.client, &get), bulk(OLD));
        assert_eq!(own.rig.call(own.client, switch), OK);
        assert_eq!(own.rig.sent(), 0, "VACUOUS: something is out");
        own.rig.send(own.client, &get);
        own.rig.send(own.client, &[b"INF.QL", &point]);
        own.rig.until("held-for-nothing: the leg beside the read", |rig| rig.sent() == 2);
        own.rig.drain();
        assert_eq!(own.rig.replies(own.client).len(), 2);
    }
    assert_eq!(own.holds(), 0, "held-for-nothing: a statement behind a read that cannot park");
    own.rig.finish();
}
