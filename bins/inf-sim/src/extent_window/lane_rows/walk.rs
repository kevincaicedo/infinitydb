//! Clients that send, stop reading and leave at random, each in a tiered
//! namespace of its own, so a connection's commands wait for its own replies
//! at other cells (ADR-0255 D3) and for room in its reply account (ADR-0249
//! D8), in any order and beside others that do the same.
//!
//! Each reply is a serial model's. And the waits have one direction: a command
//! waits for room behind its client's read, and nothing that is at a peer, or
//! waits for a credit, a place or the device, waits for a client. So with the
//! device giving, a client that reads has every reply, and every pair its
//! credits home, while the others read nothing.
//!
//! In a walk whose settings move, `INF.NS SET` lowers and raises a namespace's
//! budget and threshold at random over what its client has out and holds, so a
//! write that waits for the tail is judged again under it (ADR-0255 A2).

use super::settings::{AT_THE_NEW, FITS, HIGHER, LONG, LOWER};
use super::*;
use inf_fabric::limits::REPLY_CHUNK_BYTES_MAX;
use inf_foundation::rng::Entropy;
use inf_server::limits::CONN_OUT_KEEP_BYTES;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// A client's keys: two of an owner, so its commands of two keys are served.
const OWNERS: usize = 3;
const KEYS: usize = 2 * OWNERS;
const NAMES: usize = 6;
const ROUNDS: usize = 40;
/// What the socket of a client that does not read holds: one send.
const READ_WINDOW: usize = 128 << 10;
/// What a namespace with extents answers a command past its string family.
const FAMILY: &[u8] =
    b"-ERR this command is not supported on tiered namespaces in M4 (string family only)\r\n";

type Value = Rc<Vec<u8>>;
type State = BTreeMap<usize, Value>;

/// A reply as the model has it.
#[derive(Debug)]
enum Want {
    Exact(Vec<u8>),
    /// An array of names, in any order.
    Names(BTreeSet<Vec<u8>>),
    /// One of others' effects, or of an order no command fixes.
    Any,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum End {
    Kill,
    HalfClose,
    Reset,
}

struct User {
    n: usize,
    client: usize,
    id: Vec<u8>,
    keys: Vec<Vec<u8>>,
    state: State,
    /// The state behind each effect, with the commands whole by then.
    past: Vec<(usize, State)>,
    sent: usize,
    read: usize,
    wants: VecDeque<Want>,
    rx: Vec<u8>,
    subscribed: BTreeSet<usize>,
    /// Its own messages not yet read.
    own: VecDeque<Vec<u8>>,
    /// The last message read of each other client on each channel.
    others: BTreeMap<(usize, Vec<u8>), usize>,
    published: usize,
    /// The settings its namespace has: `None` in a walk where they stay, else
    /// whether they are the higher ones.
    high: Option<bool>,
    /// The place among its replies of each `SET` of a value that only the higher
    /// settings leave inline, sent under them.
    inline: Vec<usize>,
    /// Some of its replies are longer than a receiver, which is the only way an
    /// account passes its bound.
    long: bool,
    reads: bool,
    /// Its namespace was dropped, so a reply is the model's or an error.
    dropped: bool,
    end: Option<End>,
}

fn bulk_of(value: Option<&Value>) -> Vec<u8> {
    // Every client of a walk speaks RESP3.
    value.map_or(b"_\r\n".to_vec(), |value| bulk(value))
}

fn int(n: usize) -> Vec<u8> {
    format!(":{n}\r\n").into_bytes()
}

/// A name of `user`'s, the last four long: a subscription to them all fills a
/// receiver, or two in a walk of `long` replies.
fn channel(user: usize, n: usize, long: bool) -> Vec<u8> {
    let mut name = format!("c{user}:{n}:").into_bytes();
    name.resize(
        if n < 2 {
            16
        } else if long {
            30_000
        } else {
            15_000
        },
        b'n',
    );
    name
}

/// The bulks of an array or a push, in its order.
fn bulks(frame: &[u8]) -> Vec<Vec<u8>> {
    let line = |at: usize| at + frame[at..].iter().position(|&b| b == b'\n').expect("a line") + 1;
    let mut found = Vec::new();
    let mut at = line(0);
    while at < frame.len() {
        let next = line(at);
        if frame[at] != b'$' {
            at = next;
            continue;
        }
        let len: usize = core::str::from_utf8(&frame[at + 1..next - 2])
            .ok()
            .and_then(|len| len.parse().ok())
            .expect("a length");
        found.push(frame[next..next + len].to_vec());
        at = next + len + 2;
    }
    found
}

impl User {
    fn put(&mut self, key: usize, value: Option<Vec<u8>>) {
        match value {
            Some(value) => self.state.insert(key, Rc::new(value)),
            None => self.state.remove(&key),
        };
        self.past.push((self.sent, self.state.clone()));
    }

    /// A value for the command's `pair`. A later pair's is never long under
    /// either settings: an `MSET` that ends half applied has rows of its own.
    fn value(&self, rng: &mut SplitMix64, pair: usize) -> Vec<u8> {
        let tag = format!("{}:{}:", self.n, self.sent).into_bytes();
        if self.high.is_some() && rng.next_below(3) == 0 {
            let len = [FITS, AT_THE_NEW, LONG][rng.next_below(3 - pair.min(1) as u64) as usize];
            let mut value = tag.repeat(len.div_ceil(tag.len()));
            value.truncate(len);
            return value;
        }
        let len = [17, 17, 900, VALUE_LEN - 1, VALUE_LEN, VALUE_LEN + 1500, 30_000, 150_000];
        let kinds = if self.long { len.len() } else { len.len() - 1 };
        let len = len[rng.next_below(kinds as u64) as usize];
        tag.into_iter().cycle().take(len).collect()
    }

    /// One command at random: what it sends, with the model's reply to it
    /// among its wants. `users` of them publish to one another.
    fn command(&mut self, rng: &mut SplitMix64, users: usize) -> Vec<Vec<u8>> {
        let argv = |parts: &[&[u8]]| parts.iter().map(|part| part.to_vec()).collect::<Vec<_>>();
        let below = |rng: &mut SplitMix64, n: usize| rng.next_below(n as u64) as usize;
        let a = below(rng, KEYS);
        let b = a ^ 1;
        let (value, other) = (self.value(rng, 0), self.value(rng, 1));
        let (ka, kb) = (self.keys[a].clone(), self.keys[b].clone());
        let old = self.state.get(&a).cloned();
        let exact = |reply: &[u8]| Want::Exact(reply.to_vec());
        let (sent, want) = match below(rng, 34) {
            0..=4 => {
                if self.high == Some(true) && value.len() == LONG {
                    self.inline.push(self.sent);
                }
                self.put(a, Some(value.clone()));
                (argv(&[b"SET", &ka, &value]), exact(OK))
            }
            5..=7 => (argv(&[b"GET", &ka]), Want::Exact(bulk_of(old.as_ref()))),
            8 | 9 => {
                let suffix = &value[..value.len().min(40)];
                let whole = [old.map_or(Vec::new(), |old| old.to_vec()), suffix.to_vec()].concat();
                self.put(a, Some(whole.clone()));
                (argv(&[b"APPEND", &ka, suffix]), Want::Exact(int(whole.len())))
            }
            10 => {
                let mut whole = old.map_or(Vec::new(), |old| old.to_vec());
                let at = below(rng, VALUE_LEN + 100);
                whole.resize(whole.len().max(at + 17), 0);
                whole[at..at + 17].copy_from_slice(&value[..17]);
                let len = whole.len();
                self.put(a, Some(whole));
                let at = at.to_string();
                (argv(&[b"SETRANGE", &ka, at.as_bytes(), &value[..17]]), Want::Exact(int(len)))
            }
            11 | 12 => {
                self.put(a, Some(value.clone()));
                self.put(b, Some(other.clone()));
                (argv(&[b"MSET", &ka, &value, &kb, &other]), exact(OK))
            }
            13 => {
                let dead = [a, b].into_iter().filter(|key| self.state.contains_key(key)).count();
                for key in [a, b] {
                    if self.state.contains_key(&key) {
                        self.put(key, None);
                    }
                }
                (argv(&[b"DEL", &ka, &kb]), Want::Exact(int(dead)))
            }
            14 => {
                let len = old.map_or(0, |old| old.len());
                (argv(&[b"STRLEN", &ka]), Want::Exact(int(len)))
            }
            15 | 16 => {
                let both = [bulk_of(old.as_ref()), bulk_of(self.state.get(&b))].concat();
                (argv(&[b"MGET", &ka, &kb]), Want::Exact([b"*2\r\n".to_vec(), both].concat()))
            }
            17 => {
                let want = if old.is_some() { exact(b"_\r\n") } else { exact(OK) };
                if old.is_none() {
                    self.put(a, Some(value.clone()));
                }
                (argv(&[b"SET", &ka, &value, b"NX"]), want)
            }
            18..=21 => (argv(&[b"DBSIZE"]), Want::Exact(int(self.state.len()))),
            22 => (argv(&[b"KEYS", b"*"]), exact(FAMILY)),
            23 => {
                let mut get = argv(&[b"JSON.MGET"]);
                get.extend(self.keys.iter().cloned());
                get.push(b"$".to_vec());
                (get, exact(FAMILY))
            }
            24 => (argv(&[b"SCAN", b"0", b"COUNT", b"100"]), Want::Any),
            25 | 26 => return self.echo([40, 9_000, 60_000][below(rng, 3)]),
            27 => {
                let names =
                    self.subscribed.iter().map(|&n| channel(self.n, n, self.long)).collect();
                let pattern = format!("c{}:*", self.n);
                (argv(&[b"PUBSUB", b"CHANNELS", pattern.as_bytes()]), Want::Names(names))
            }
            28 => {
                let mut ask = argv(&[b"PUBSUB", b"NUMSUB"]);
                let mut want = format!("*{}\r\n", 2 * NAMES).into_bytes();
                for n in 0..NAMES {
                    ask.push(channel(self.n, n, self.long));
                    want.extend(bulk(&channel(self.n, n, self.long)));
                    want.extend(int(usize::from(self.subscribed.contains(&n))));
                }
                (ask, Want::Exact(want))
            }
            29 | 30 => return self.subscription(rng),
            31 | 32 => {
                let n = below(rng, NAMES);
                self.published += 1;
                let text = format!("{}:{}", self.n, self.published).into_bytes();
                let heard = self.subscribed.contains(&n);
                if heard {
                    self.own.push_back(text.clone());
                }
                (argv(&[b"PUBLISH", &channel(self.n, n, self.long), &text]), {
                    Want::Exact(int(usize::from(heard)))
                })
            }
            _ => {
                let to = (self.n + 1 + below(rng, users.max(2) - 1)) % users.max(2);
                self.published += 1;
                let text = format!("{}:{}", self.n, self.published).into_bytes();
                (argv(&[b"PUBLISH", &channel(to, below(rng, NAMES), self.long), &text]), Want::Any)
            }
        };
        self.wants.push_back(want);
        self.sent += 1;
        self.past.push((self.sent, self.state.clone()));
        sent
    }

    fn echo(&mut self, len: usize) -> Vec<Vec<u8>> {
        let text = vec![b'e'; len];
        self.wants.push_back(Want::Exact(bulk(&text)));
        self.sent += 1;
        self.past.push((self.sent, self.state.clone()));
        vec![b"ECHO".to_vec(), text]
    }

    /// A subscription to some of its channels, or its end: a confirmation each.
    fn subscription(&mut self, rng: &mut SplitMix64) -> Vec<Vec<u8>> {
        let on = rng.next_below(3) > 0;
        let verb: &[u8] = if on { b"subscribe" } else { b"unsubscribe" };
        let mut argv = vec![verb.to_vec()];
        let first = rng.next_below(NAMES as u64) as usize;
        for n in (first..NAMES).take(1 + rng.next_below(NAMES as u64) as usize) {
            let name = channel(self.n, n, self.long);
            if on {
                self.subscribed.insert(n);
            } else {
                self.subscribed.remove(&n);
            }
            let count = int(self.subscribed.len());
            let head = b">3\r\n".to_vec();
            self.wants.push_back(Want::Exact([head, bulk(verb), bulk(&name), count].concat()));
            argv.push(name);
            self.sent += 1;
        }
        self.past.push((self.sent, self.state.clone()));
        argv
    }

    /// What it reads is the model's: its replies in order, its own messages in
    /// order, and each other client's in the order they were sent.
    fn reads_all(&mut self, bytes: Vec<u8>, leg: &str) {
        self.rx.extend(bytes);
        let mut at = 0;
        while let Some(len) = reply_len(&self.rx[at..]) {
            let frame = self.rx[at..at + len].to_vec();
            at += len;
            if frame.starts_with(b">3\r\n$7\r\nmessage\r\n") {
                self.message(&frame, leg);
                continue;
            }
            let want = self.wants.pop_front().expect("no reply past the last command's");
            let right = match &want {
                Want::Exact(want) => frame == *want,
                Want::Names(names) => {
                    let found = bulks(&frame);
                    found.len() == names.len()
                        && found.into_iter().collect::<BTreeSet<_>>() == *names
                }
                Want::Any => true,
            } || self.dropped;
            let head = |bytes: &[u8]| bytes[..bytes.len().min(90)].escape_ascii().to_string();
            assert!(
                right,
                "not-the-models {leg}: reply {} of client {} is {} B, {}, not {}",
                self.read,
                self.n,
                frame.len(),
                head(&frame),
                match &want {
                    Want::Exact(want) => format!("{} B, {}", want.len(), head(want)),
                    Want::Names(names) => format!("{} names", names.len()),
                    Want::Any => unreachable!("any reply is right"),
                }
            );
            self.read += 1;
        }
        self.rx.drain(..at);
    }

    fn message(&mut self, frame: &[u8], leg: &str) {
        let mut parts = bulks(frame);
        let (text, on) = (parts.pop().expect("a message"), parts.pop().expect("its channel"));
        let parts = core::str::from_utf8(&text).expect("a client's").split_once(':');
        let (from, seq) = parts.expect("a client's");
        let (from, seq): (usize, usize) = (from.parse().unwrap(), seq.parse().unwrap());
        if from == self.n {
            let next = self.own.pop_front();
            assert_eq!(next, Some(text), "message-lost {leg}: client {}'s own", self.n);
            return;
        }
        let last = self.others.insert((from, on), seq);
        assert!(last < Some(seq), "message-reordered {leg}: {last:?} then {seq} of {from}");
    }
}

/// What a walk met, for its test to say that it was no quiet one.
#[derive(Default, Debug)]
struct Met {
    /// Commands held for room.
    holds: u64,
    /// Lanes opened: a connection's blob write, or a command behind one.
    lanes: u64,
    /// Steps that left a send in a line of its pair.
    lines: u32,
    /// Steps that left a pump asleep for its client's read.
    full: u32,
    /// Clients that read nothing, owed a reply, while the others had theirs.
    unread: u32,
    /// Settings lowered under a client whose next reply is that of an inline
    /// `SET` they make long, with other commands behind it.
    lowered: u32,
}

struct Walk {
    leg: String,
    long: bool,
    rng: SplitMix64,
    rig: Rig,
    /// A client of each cell: `CLIENT KILL` is its cell's. Then the one that
    /// moves the settings, for a `DROP` may still be out on the owner's.
    admins: Vec<usize>,
    users: Vec<User>,
    met: Met,
}

impl Walk {
    /// `count` clients, each in a namespace of its own, on the cells of `on`,
    /// whose settings stay or move.
    fn new(
        moves: bool,
        seed: u64,
        cells: u16,
        mesh: inf_fabric::MeshConfig,
        count: usize,
        on: &[usize],
    ) -> Walk {
        let sim = if cells > 1 { ExtentWindowLeg::Peer } else { ExtentWindowLeg::Burst };
        // A receive takes many commands of a pipeline, at more cells fewer.
        // A buffer is a send's too, which the read window must hold whole.
        let receive_bytes = if cells > 4 { 8 << 10 } else { READ_WINDOW };
        let shape = BootShape { mesh, receive_bytes, ..BootShape::default() };
        let mut rng = SplitMix64::new(seed);
        let long = moves || seed % 2 == 1;
        let fsync = if rng.next_below(2) == 0 { ALWAYS } else { EVERYSEC };
        let mut rig = if moves {
            Rig::with_segments(cells, sim, 16 << 20, shape, fsync)
        } else {
            Rig::of_cells(cells, sim, shape, fsync, b"4kb")
        };
        let settings: &[&[u8]] =
            if moves { &HIGHER } else { &[b"MEM-BUDGET", b"3mb", b"BLOB-THRESHOLD", b"4kb"] };
        let mut admins: Vec<usize> =
            (0..usize::from(cells)).map(|cell| rig.connect(cell)).collect();
        admins.push(rig.connect(OWNER));
        let mut users = Vec::new();
        for n in 0..count {
            let (cell, name) = (on[n % on.len()], format!("walk{n}"));
            let durable: [&[u8]; 7] =
                [b"INF.NS", b"CREATE", name.as_bytes(), b"MODE", b"durable", b"FSYNC", fsync];
            let mut create = [&durable[..], settings].concat();
            if moves {
                // A wait ends by the settings or by room, not by its time.
                create.extend([&b"MAINTAIN-SLICE"[..], b"1mb", b"TAIL-STALL-TIMEOUT", b"60000"]);
            }
            assert_eq!(rig.call(admins[OWNER], &create), OK);
            let client = rig.connect(cell);
            assert_eq!(rig.call(client, &[b"INF.NS", b"USE", name.as_bytes()]), OK);
            rig.call(client, &[b"HELLO", b"3"]);
            let id = rig.call(client, &[b"CLIENT", b"ID"]);
            let id = id[1..id.len() - 2].to_vec();
            rig.node().nets[cell].borrow_mut().set_read_window(rig.clients[client].fd, READ_WINDOW);
            let owners: Vec<usize> =
                (0..OWNERS).map(|_| rng.next_below(u64::from(cells)) as usize).collect();
            let key = |k: usize| owned_by(cells, owners[k / 2], &format!("u{n}"), k);
            users.push(User {
                n,
                client,
                id,
                keys: (0..KEYS).map(key).collect(),
                state: State::new(),
                past: vec![(0, State::new())],
                sent: 0,
                read: 0,
                wants: VecDeque::new(),
                rx: Vec::new(),
                subscribed: BTreeSet::new(),
                own: VecDeque::new(),
                others: BTreeMap::new(),
                published: 0,
                high: moves.then_some(true),
                inline: Vec::new(),
                long,
                reads: true,
                dropped: false,
                end: None,
            });
        }
        let leg = format!("seed {seed:#x}, {cells} cells, {count} clients");
        Walk { leg, long, rng, rig, admins, users, met: Met::default() }
    }

    fn below(&mut self, bound: usize) -> usize {
        self.rng.next_below(bound as u64) as usize
    }

    /// The receivers an account has.
    fn bound(&self) -> usize {
        self.rig.node().nets.len().max(32)
    }

    /// A step, what the clients read of it, and each account inside its bound.
    fn step(&mut self) {
        self.rig.step();
        let Walk { rig, users, leg, .. } = self;
        for user in users.iter_mut().filter(|user| user.reads && user.end != Some(End::Reset)) {
            let Client { cell, fd, .. } = rig.clients[user.client];
            let bytes = rig.node().nets[cell].borrow_mut().client_recv(fd);
            user.reads_all(bytes, leg);
        }
        let bound = self.bound();
        let mut full = false;
        for cell in 0..self.rig.node().nets.len() {
            self.rig.node().plane(cell).conn_replies_for_sim(|conn| {
                let [whole, mixed, _] = conn.columns;
                let chunks = |bytes: usize| bytes.div_ceil(REPLY_CHUNK_BYTES_MAX);
                let held = conn.promised as usize + chunks(whole) + chunks(mixed);
                let within = conn.promised as usize <= bound && (self.long || held <= bound);
                assert!(within, "account-over {}: {held} receivers", self.leg);
                full |= conn.held_for_room;
            });
        }
        self.met.full += u32::from(full);
        self.met.lines += u32::from(self.line_stands());
    }

    fn until(&mut self, what: &str, done: impl Fn(&Walk) -> bool) {
        for _ in 0..STALL_STEPS {
            if done(self) {
                return;
            }
            self.step();
        }
        let owed: Vec<usize> = self.users.iter().map(|user| user.wants.len()).collect();
        panic!("{what} {}: nothing after {STALL_STEPS} steps, owed {owed:?}", self.leg);
    }

    /// Every credit and byte of every pair is at its sender, and nothing waits
    /// in a line.
    fn pairs_home(&self) -> bool {
        let cells = self.rig.node().nets.len();
        let mut pairs = (0..cells).flat_map(|from| (0..cells).map(move |to| (from, to)));
        pairs.all(|(from, to)| {
            let (plane, to_cell) = (self.rig.node().plane(from), CellId(to as u16));
            from == to
                || (plane.pair_credits_for_sim(to_cell) == self.rig.shape.mesh.data_credits
                    && plane.pair_bytes_for_sim(to_cell) == (0, 0))
        })
    }

    /// `INF.NS SET` to some of the namespaces whose settings move, over what
    /// their clients have out or hold.
    fn move_settings(&mut self) {
        for n in 0..self.users.len() {
            let Some(high) = self.users[n].high.filter(|_| !self.users[n].dropped) else {
                continue;
            };
            if self.below(3) > 0 {
                continue;
            }
            let user = &self.users[n];
            let waits = user.inline.contains(&user.read) && user.sent > user.read + 1;
            self.met.lowered += u32::from(high && waits);
            self.set(n, !high);
        }
    }

    /// The namespace of client `n` gets the higher or the lowered settings.
    fn set(&mut self, n: usize, high: bool) {
        let (name, by) = (format!("walk{n}"), *self.admins.last().expect("the settings' own"));
        let named: [&[u8]; 3] = [b"INF.NS", b"SET", name.as_bytes()];
        let set = [&named[..], if high { &HIGHER } else { &LOWER }].concat();
        assert_eq!(self.rig.call(by, &set), OK, "{}", self.leg);
        self.users[n].high = Some(high);
    }

    fn round(&mut self) {
        self.move_settings();
        let moves = self.users.iter().any(|user| user.high.is_some());
        match self.below(6) {
            0..=2 if moves => self.rig.withhold(Some(is_tier_file), None),
            0 | 1 => self.rig.withhold(Some(is_extent), None),
            2 => self.rig.withhold(None, Some(is_extent)),
            3 => self.rig.withhold(Some(is_extent), Some(is_extent)),
            _ => self.rig.withhold(None, None),
        }
        let count = self.users.len();
        let Walk { rng, rig, users, .. } = self;
        for user in users.iter_mut().filter(|user| user.end.is_none()) {
            user.reads = if user.reads { rng.next_below(5) > 0 } else { rng.next_below(9) == 0 };
            let mut pipeline = Vec::new();
            for _ in 0..rng.next_below(9) {
                // One that does not read is answered until its account is full.
                let fills = !user.reads && rng.next_below(2) == 0;
                let command = if fills { user.echo(65_000) } else { user.command(rng, count) };
                let argv: Vec<&[u8]> = command.iter().map(Vec::as_slice).collect();
                pipeline.extend(encode(&argv));
            }
            let Client { cell, fd, .. } = rig.clients[user.client];
            rig.node().nets[cell].borrow_mut().client_send(fd, &pipeline);
        }
        (0..self.below(24)).for_each(|_| self.step());
    }

    /// Whether a send waits in a line of any pair.
    fn line_stands(&self) -> bool {
        let node = self.rig.node();
        let cells = node.nets.len();
        let mut pairs = (0..cells).flat_map(|from| (0..cells).map(move |to| (from, to)));
        pairs.any(|(from, to)| {
            from != to && node.plane(from).pair_bytes_for_sim(CellId(to as u16)).1 > 0
        })
    }

    /// `user` leaves by `end` with whatever it has out.
    fn leave(&mut self, user: usize, end: End) {
        let Client { cell, fd, .. } = self.rig.clients[self.users[user].client];
        match end {
            End::Kill => {
                let id = self.users[user].id.clone();
                let marked = self.rig.call(self.admins[cell], &[b"CLIENT", b"KILL", b"ID", &id]);
                assert_eq!(marked, b":1\r\n", "{}", self.leg);
            }
            End::HalfClose => self.rig.node().nets[cell].borrow_mut().client_close(fd),
            End::Reset => self.rig.node().nets[cell].borrow_mut().client_reset(fd),
        }
        self.users[user].end = Some(end);
    }

    /// The device gives. The clients that read have every reply, and the pairs
    /// their credits, while the others read nothing; then those read.
    fn finish(mut self) -> Met {
        self.rig.withhold(None, None);
        let whole = |user: &User| match user.end {
            None | Some(End::HalfClose) => user.wants.is_empty() && user.own.is_empty(),
            Some(End::Kill | End::Reset) => true,
        };
        self.until("a-wait-for-another-client", |walk| {
            walk.users.iter().all(|user| !user.reads || whole(user))
        });
        self.until("a-pair-waits-for-a-client", Walk::pairs_home);
        let unread = |user: &&User| !user.reads && !whole(user);
        self.met.unread += self.users.iter().filter(unread).count() as u32;
        self.users.iter_mut().for_each(|user| user.reads = true);
        self.until("every reply", |walk| walk.users.iter().all(whole));
        let gone = self.users.iter().filter(|user| user.end.is_some()).count();
        // The rig's own setup client, the admins and those that stayed.
        let left = 1 + self.admins.len() + self.users.len() - gone;
        self.until("the slots given up", |walk| {
            let open = walk.rig.node().nets.iter().enumerate();
            open.map(|(cell, _)| walk.rig.node().plane(cell).connections()).sum::<usize>() == left
        });
        self.until("the pairs at rest", Walk::pairs_home);
        (0..8).for_each(|_| self.step());
        for cell in 0..self.rig.node().nets.len() {
            let plane = self.rig.node().plane(cell);
            assert_eq!(plane.conn_streams_for_sim(), 0, "entry-kept {}", self.leg);
            plane.conn_replies_for_sim(|conn| {
                let [kept, mixed, messages] = conn.columns;
                let account = (conn.promised, mixed, messages, conn.held_for_room);
                assert_eq!(account, (0, 0, 0, false), "receiver-kept {}", self.leg);
                assert!(kept <= CONN_OUT_KEEP_BYTES, "block-kept {}: {kept} B", self.leg);
            });
            let node = &self.rig.node().nodes[cell];
            self.met.holds += node.conn_reply_holds.get();
            self.met.lanes += node.blob_lanes_opened.get();
        }
        self.states();
        let Walk { rig, met, .. } = self;
        rig.finish();
        met
    }

    /// The namespace of `user` is dropped under what its connection has out or
    /// holds.
    fn drop_namespace(&mut self, user: usize) {
        let name = format!("walk{}", self.users[user].n);
        self.rig.send(self.admins[OWNER], &[b"INF.NS", b"DROP", name.as_bytes()]);
        self.users[user].dropped = true;
    }

    /// The node stops with commands out, held and unread, over clients that
    /// read: the stop ends, and the next life holds what was answered.
    fn stop(mut self) {
        self.rig.withhold(None, None);
        // A boot under lowered settings refuses a record they make long until it
        // gives it an extent (ADR-0257 D2), which `lowered_settings.rs` waits for.
        for n in 0..self.users.len() {
            if self.users[n].high == Some(false) {
                self.set(n, true);
            }
        }
        self.users.iter_mut().for_each(|user| user.reads = true);
        let cells = self.rig.node().nets.len();
        let each = |walk: &mut Walk, act: fn(&mut SimPlane)| {
            let node = walk.rig.node.as_mut().expect("a life");
            (0..cells).for_each(|cell| act(node.plane_mut(cell)));
        };
        let all = |walk: &Walk, phase: StopPhase| {
            (0..cells).all(|cell| walk.rig.node().plane(cell).stop_phase() == phase)
        };
        each(&mut self, SimPlane::request_stop);
        self.until("a stop's quiet", |walk| all(walk, StopPhase::Quiet));
        each(&mut self, SimPlane::finish_stop);
        self.until("a stop's drain", |walk| all(walk, StopPhase::Drained));
        self.rig.node = None;
        self.rig.clients.clear();
        self.rig.boot();
        // What a client had sent and the stop did not read was not run.
        self.users.iter_mut().for_each(|user| user.end = Some(End::Kill));
        self.states();
        self.rig.finish();
    }

    /// Each client's keys hold a state of its model, the last one if it stayed.
    fn states(&mut self) {
        let reader = self.rig.connect(OWNER);
        for user in self.users.iter().filter(|user| !user.dropped) {
            let name = format!("walk{}", user.n);
            assert_eq!(self.rig.call(reader, &[b"INF.NS", b"USE", name.as_bytes()]), OK);
            let found: Vec<Vec<u8>> =
                user.keys.iter().map(|key| self.rig.call(reader, &[b"GET", key])).collect();
            let is = |state: &State| {
                let nil = b"$-1\r\n".to_vec();
                let of = |key: usize| state.get(&key).map_or(nil.clone(), |value| bulk(value));
                found.iter().enumerate().all(|(key, value)| *value == of(key))
            };
            let known = match user.end {
                None | Some(End::HalfClose) => is(&user.state),
                Some(End::Kill | End::Reset) => {
                    user.past.iter().any(|(whole, state)| *whole >= user.read && is(state))
                }
            };
            assert!(known, "state-unknown {}: client {}, {:?}", self.leg, user.n, user.end);
        }
    }

    /// The rounds before a stop, or a drop at some round of `drops`.
    fn rounds(&mut self, rounds: usize, drops: bool) {
        let drop_at = (self.below(rounds), self.below(self.users.len()));
        for round in 0..rounds {
            if drops && round == drop_at.0 {
                self.drop_namespace(drop_at.1);
            }
            self.round();
        }
    }

    fn run(mut self) -> Met {
        let leaves: Vec<(usize, usize, End)> = [End::Kill, End::HalfClose, End::Reset]
            .into_iter()
            .filter_map(|end| {
                let (at, user) = (self.below(ROUNDS), self.below(self.users.len()));
                (self.below(2) == 0).then_some((at, user, end))
            })
            .collect();
        for round in 0..ROUNDS {
            for &(at, user, end) in &leaves {
                if at == round && self.users[user].end.is_none() {
                    self.leave(user, end);
                }
            }
            self.round();
        }
        self.finish()
    }
}

/// A walk of six clients over one of the shapes, by its seed.
fn mixed(moves: bool, seed: u64) -> Walk {
    let eight = crate::harness::scenario_mesh(1024, 8);
    let shipped = crate::harness::BINARY_MESH;
    let (cells, mesh) = [(1, shipped), (2, shipped), (2, eight), (4, eight)][seed as usize % 4];
    Walk::new(moves, seed, cells, mesh, 6, &[usize::from(cells) - 1, 0])
}

#[test]
fn a_stop_ends_over_commands_that_wait_for_their_own_and_for_room() {
    for seed in 0x600..0x614 {
        let mut walk = mixed(seed >= 0x60C, seed);
        let rounds = 1 + walk.below(ROUNDS / 2);
        walk.rounds(rounds, false);
        walk.stop();
    }
}

#[test]
fn a_dropped_namespace_answers_what_waits_for_its_own_and_for_room() {
    for seed in 0x700..0x714 {
        let mut walk = mixed(seed >= 0x70C, seed);
        walk.rounds(ROUNDS, true);
        walk.finish();
    }
}

/// The walk over `seeds`, and that it met what it is for.
fn walks(
    moves: bool,
    cells: u16,
    credits: Option<u32>,
    count: usize,
    on: &[usize],
    seeds: core::ops::Range<u64>,
) {
    let mesh = credits.map_or(crate::harness::BINARY_MESH, |credits| {
        crate::harness::scenario_mesh(1024, credits)
    });
    let mut met = Met::default();
    for seed in seeds {
        let one = Walk::new(moves, seed, cells, mesh, count, on).run();
        met.holds += one.holds;
        met.lanes += one.lanes;
        met.lines += one.lines;
        met.full += one.full;
        met.unread += one.unread;
        met.lowered += one.lowered;
    }
    println!("{cells} cells, {credits:?}, {count} clients: {met:?}");
    assert!(met.holds > 0 && met.full > 0 && met.unread > 0, "VACUOUS: {met:?}");
    assert!(cells == 1 || met.lanes > 0, "VACUOUS: {met:?}");
    assert!(moves || credits.is_none() || met.lines > 0, "VACUOUS: {met:?}");
    assert!(!moves || met.lowered > 0, "VACUOUS: {met:?}");
}

#[test]
fn a_walk_of_one_cell_has_the_models_replies() {
    walks(false, 1, None, 3, &[0], 0..6);
}

#[test]
fn a_walk_whose_settings_move_has_the_models_replies() {
    walks(true, 1, None, 3, &[0], 0x800..0x804);
    walks(true, 2, None, 6, &[0, 1], 0x810..0x816);
    walks(true, 4, Some(8), 6, &[1, 1, 0, 2], 0x820..0x824);
}

#[test]
fn a_walk_over_the_shipped_pairs_has_the_models_replies() {
    walks(false, 2, None, 6, &[0, 1], 0x100..0x108);
    walks(false, 4, None, 6, &[0, 1, 2, 3], 0x200..0x204);
}

#[test]
fn a_walk_over_eight_credits_has_the_models_replies() {
    walks(false, 2, Some(8), 12, &[1, 1, 1, 0], 0x300..0x308);
    walks(false, 4, Some(8), 12, &[1, 1, 1, 0, 2, 3], 0x400..0x404);
}

#[test]
fn a_walk_of_more_cells_than_a_window_has_the_models_replies() {
    walks(false, 33, None, 4, &[0, 1, 32], 0x500..0x502);
}
