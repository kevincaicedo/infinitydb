//! One connection's order over the owner's pump and lanes, against a model
//! (ADR-0255 D1, D6). Each client sends commands of every kind, in pipelines,
//! at keys of its own that hold small values and blobs, warm and cold, while
//! the device withholds and gives, the threshold and the fsync class move, a
//! client leaves and the power is cut. The model runs the same commands one
//! after another: a reply read is the model's, and what a client left behind,
//! or a cut left of an `always` namespace, is one state of the model, no older
//! than the last reply its client read.

use super::*;
use inf_foundation::rng::Entropy;
use std::collections::BTreeMap;

/// A client's keys.
const KEYS: usize = 4;
const ROUNDS: usize = 24;
/// Clients at the owner itself, beside those at the origin.
const NEAR: usize = 2;

type State = BTreeMap<usize, Vec<u8>>;

struct User {
    client: usize,
    keys: Vec<Vec<u8>>,
    state: State,
    /// The state behind each effect, with the commands whole by then.
    past: Vec<(usize, State)>,
    wants: Vec<Vec<u8>>,
    read: usize,
    gone: bool,
}

impl User {
    fn new(client: usize, n: usize) -> User {
        let keys = (0..KEYS).map(|key| owned(&format!("u{n}"), key)).collect();
        let past = vec![(0, State::new())];
        User { client, keys, state: State::new(), past, wants: Vec::new(), read: 0, gone: false }
    }

    /// The model's effect on `key`, inside the command that is under way.
    fn put(&mut self, key: usize, value: Option<Vec<u8>>) {
        match value {
            Some(value) => self.state.insert(key, value),
            None => self.state.remove(&key),
        };
        self.past.push((self.wants.len(), self.state.clone()));
    }

    /// A value of its own, small or a blob.
    fn value(&self, rng: &mut SplitMix64) -> Vec<u8> {
        let tag = format!("{}:{}:", self.keys[0].escape_ascii(), self.wants.len()).into_bytes();
        let len = [17, 900, VALUE_LEN - 1, VALUE_LEN, VALUE_LEN + 1500];
        let len = len[rng.next_below(len.len() as u64) as usize];
        tag.into_iter().cycle().take(len).collect()
    }

    fn held(&self, key: usize) -> Option<&Vec<u8>> {
        self.state.get(&key)
    }

    /// One command at random, or a `SET`: what it sends, and the model's reply to
    /// it.
    fn command(&mut self, rng: &mut SplitMix64, set: bool) -> Vec<Vec<u8>> {
        let [a, b] = [(); 2].map(|()| rng.next_below(KEYS as u64) as usize);
        let (value, other) = (self.value(rng), self.value(rng));
        let (ka, kb) = (self.keys[a].clone(), self.keys[b].clone());
        let old = self.held(a).cloned();
        let bulk_of = |value: Option<&Vec<u8>>| value.map_or(b"$-1\r\n".to_vec(), |v| bulk(v));
        let int = |n: usize| format!(":{n}\r\n").into_bytes();
        let argv = |parts: &[&[u8]]| parts.iter().map(|part| part.to_vec()).collect::<Vec<_>>();
        let (sent, want) = match if set { 0 } else { rng.next_below(15) } {
            0..=2 => {
                self.put(a, Some(value.clone()));
                (argv(&[b"SET", &ka, &value]), OK.to_vec())
            }
            3 | 4 => (argv(&[b"GET", &ka]), bulk_of(old.as_ref())),
            5 | 6 => {
                let suffix = &value[..value.len().min(40)];
                let whole = [old.unwrap_or_default(), suffix.to_vec()].concat();
                self.put(a, Some(whole.clone()));
                (argv(&[b"APPEND", &ka, suffix]), int(whole.len()))
            }
            7 => {
                let mut whole = old.unwrap_or_default();
                let at = rng.next_below(VALUE_LEN as u64 + 100) as usize;
                whole.resize(whole.len().max(at + 17), 0);
                whole[at..at + 17].copy_from_slice(&value[..17]);
                let len = whole.len();
                self.put(a, Some(whole));
                (argv(&[b"SETRANGE", &ka, at.to_string().as_bytes(), &value[..17]]), int(len))
            }
            8 | 9 => {
                self.put(a, Some(value.clone()));
                self.put(b, Some(other.clone()));
                (argv(&[b"MSET", &ka, &value, &kb, &other]), OK.to_vec())
            }
            10 => {
                let mut dead = 0;
                for key in [a, b] {
                    if self.held(key).is_some() {
                        dead += 1;
                        self.put(key, None);
                    }
                }
                (argv(&[b"DEL", &ka, &kb]), int(dead))
            }
            11 => (argv(&[b"STRLEN", &ka]), int(old.map_or(0, |old| old.len()))),
            12 => {
                let want = [b"*2\r\n".to_vec(), bulk_of(old.as_ref()), bulk_of(self.held(b))];
                (argv(&[b"MGET", &ka, &kb]), want.concat())
            }
            13 => {
                let want = bulk_of(old.as_ref());
                self.put(a, Some(value.clone()));
                (argv(&[b"SET", &ka, &value, b"GET"]), want)
            }
            _ => {
                let want = if old.is_some() { b"$-1\r\n".to_vec() } else { OK.to_vec() };
                if old.is_none() {
                    self.put(a, Some(value.clone()));
                }
                (argv(&[b"SET", &ka, &value, b"NX"]), want)
            }
        };
        self.wants.push(want);
        self.past.push((self.wants.len(), self.state.clone()));
        sent
    }

    /// Its replies so far are the model's, in the model's order.
    fn check(&mut self, rig: &mut Rig, seed: u64) {
        for reply in rig.replies(self.client) {
            let want = &self.wants[self.read];
            let head = |bytes: &[u8]| {
                let head = bytes[..bytes.len().min(80)].escape_ascii().to_string();
                format!("{} bytes, {head}", bytes.len())
            };
            assert!(
                reply == *want,
                "order-broken seed {seed:#x}: reply {} of {:?} is {}, the model's {}",
                self.read,
                self.keys[0].escape_ascii().to_string(),
                head(&reply),
                head(want)
            );
            self.read += 1;
        }
    }

    /// What `reader` reads of its keys is one state of the model, no older
    /// than its last reply.
    fn check_state(&self, rig: &mut Rig, reader: usize, seed: u64, when: &str) {
        let mut found = State::new();
        for (n, key) in self.keys.iter().enumerate() {
            let reply = rig.call(reader, &[b"GET", key]);
            if reply != b"$-1\r\n" {
                let from = reply.iter().position(|&byte| byte == b'\n').expect("a bulk") + 1;
                found.insert(n, reply[from..reply.len() - 2].to_vec());
            }
        }
        let known = self.past.iter().any(|(whole, state)| *whole >= self.read && *state == found);
        assert!(
            known,
            "state-unknown seed {seed:#x}: {when}, the keys of {:?} hold no state of the model at \
             or past its reply {} of {}",
            self.keys[0].escape_ascii().to_string(),
            self.read,
            self.wants.len()
        );
    }
}

/// What a run met, for its test to state that it was no quiet one.
#[derive(Default)]
struct Met {
    lanes: u64,
    /// Lanes that a plain `SET` opened to read its cold record (ADR-0278 D9),
    /// and those of them opened in a round that withheld the tier reads alone.
    read_lanes: [u64; 2],
    turns: u64,
    extents_read: u64,
    /// Replies owed when the power was cut.
    owed_at_cut: usize,
    /// Rounds that left a blob write, and a read, in its line of the pair.
    lines: [u32; 2],
    /// Rounds that left the half taken or more, where a follower is held.
    halves: u32,
}

struct Run {
    seed: u64,
    rng: SplitMix64,
    rig: Rig,
    admin: usize,
    users: Vec<User>,
    /// Every key was made cold and no round has run since.
    cooled: bool,
    read_lanes_held: u64,
    lines: [u32; 2],
    halves: u32,
}

impl Run {
    fn new(seed: u64, far: usize) -> Run {
        Run::over(Rig::new(2, ALWAYS, b"4kb", None), seed, far)
    }

    fn over(mut rig: Rig, seed: u64, far: usize) -> Run {
        let clients = [rig.users(ORIGIN, far), rig.users(OWNER, NEAR)].concat();
        let admin = rig.users(OWNER, 1)[0];
        let users = clients.into_iter().enumerate().map(|(n, client)| User::new(client, n));
        let (rng, users) = (SplitMix64::new(seed), users.collect());
        let (cooled, read_lanes_held) = (false, 0);
        Run { seed, rng, rig, admin, users, cooled, read_lanes_held, lines: [0; 2], halves: 0 }
    }

    fn below(&mut self, bound: usize) -> usize {
        self.rng.next_below(bound as u64) as usize
    }

    /// Every key that is there leaves RAM.
    fn cool(&mut self) {
        let (rig, admin) = (&mut self.rig, self.admin);
        rig.withhold(None, None);
        rig.drain();
        rig.settle();
        let _ = rig.replies(admin);
        let keys: Vec<Vec<u8>> = self.users.iter().flat_map(|user| user.keys.clone()).collect();
        keys.iter().for_each(|key| rig.send(admin, &[b"EXISTS", key]));
        rig.drain();
        let there = rig.replies(admin).into_iter().map(|reply| reply == b":1\r\n");
        let there = keys.into_iter().zip(there).filter_map(|(key, there)| there.then_some(key));
        rig.make_cold(admin, &there.collect::<Vec<_>>());
        self.cooled = true;
    }

    /// One round: what the device withholds, a few commands of each client, a
    /// setting of the namespace that moves, and some steps. A key is cold until
    /// it is written, and any other command's read of one holds its pump. So
    /// every second round behind the keys' cooling withholds the tier reads
    /// alone, and each client begins it with a `SET`, which leaves for a lane.
    fn round(&mut self, settings: bool) {
        const TIER_READS: u64 = 3;
        let first = std::mem::take(&mut self.cooled) && self.rng.next_below(2) == 0;
        let weather = if first { TIER_READS } else { self.rng.next_below(7) };
        let read_lanes = self.read_lanes();
        let rig = &mut self.rig;
        match weather {
            0 => rig.withhold(Some(is_extent), None),
            1 => rig.withhold(None, Some(is_extent)),
            2 => rig.withhold(Some(is_extent), Some(|name| is_extent(name) || is_tier_file(name))),
            TIER_READS => rig.withhold(None, Some(is_tier_file)),
            _ => rig.withhold(None, None),
        }
        for user in self.users.iter_mut().filter(|user| !user.gone) {
            for n in 0..self.rng.next_below(7) {
                let command = user.command(&mut self.rng, first && n == 0);
                let argv: Vec<&[u8]> = command.iter().map(Vec::as_slice).collect();
                rig.send(user.client, &argv);
            }
        }
        if settings {
            let moves: [[&[u8]; 2]; 4] = [
                [b"BLOB-THRESHOLD", b"4kb"],
                [b"BLOB-THRESHOLD", b"5kb"],
                [b"FSYNC", b"everysec"],
                [b"FSYNC", b"always"],
            ];
            let [name, value] = moves[self.rng.next_below(moves.len() as u64) as usize];
            rig.send(self.admin, &[b"INF.NS", b"SET", NS_NAME, name, value]);
        }
        (0..self.rng.next_below(20)).for_each(|_| self.rig.step());
        if weather == TIER_READS {
            self.read_lanes_held += self.read_lanes() - read_lanes;
        }
        let (blobs, reads) = self.rig.lines();
        self.lines = [self.lines[0] + u32::from(blobs > 0), self.lines[1] + u32::from(reads > 0)];
        self.halves += u32::from(self.rig.sent() >= self.rig.shape.mesh.data_credits / 2);
        self.check();
    }

    fn check(&mut self) {
        self.users.iter_mut().for_each(|user| user.check(&mut self.rig, self.seed));
    }

    /// A client's socket is reset with commands of it at the owner.
    fn leave(&mut self, far: usize) {
        let user = self.below(far);
        let user = &mut self.users[user];
        let Client { cell, fd, .. } = self.rig.clients[user.client];
        self.rig.node().nets[cell].borrow_mut().client_reset(fd);
        self.rig.clients[user.client].owed = 0;
        user.gone = true;
    }

    /// The states the keys hold, read by a new client of the origin, and the
    /// node's stop.
    fn end(mut self, when: &str) {
        let reader = self.rig.users(ORIGIN, 1)[0];
        for user in &self.users {
            user.check_state(&mut self.rig, reader, self.seed, when);
        }
        self.rig.finish();
    }

    fn read_lanes(&self) -> u64 {
        self.rig.owner(|node| node.read_lanes_opened.get())
    }

    fn met(&self) -> Met {
        Met {
            lanes: self.rig.owner(|node| node.blob_lanes_opened.get()),
            read_lanes: [self.read_lanes(), self.read_lanes_held],
            turns: self.rig.owner(|node| node.blob_lane_turns.get()),
            extents_read: self.rig.owner(|node| node.blob_extents_read.get()),
            owed_at_cut: self.rig.clients.iter().map(|client| client.owed).sum(),
            lines: self.lines,
            halves: self.halves,
        }
    }

    /// The rounds of a run whose clients leave and whose settings move, to its
    /// last reply; then each client's keys hold the model's last state, and
    /// those of the one that left a state it passed.
    fn finish(mut self, far: usize) -> Met {
        let (cool_at, leave_at) = (self.below(ROUNDS), self.below(ROUNDS));
        for round in 0..ROUNDS {
            if round == cool_at {
                self.cool();
            }
            let settings = self.below(4) == 0;
            self.round(settings);
            if round == leave_at {
                self.leave(far);
            }
        }
        self.rig.withhold(None, None);
        self.rig.drain();
        (0..200).for_each(|_| self.rig.step());
        self.check();
        assert!(self.users.iter().all(|user| user.gone || user.read == user.wants.len()));
        assert_eq!((self.rig.sent(), self.rig.lines()), (0, (0, 0)), "seed {:#x}", self.seed);
        let met = self.met();
        self.end("at the end");
        met
    }
}

/// The lanes opened for a cold record's read over a test's runs, in all and with
/// the tier reads alone withheld, are no few: a set of seeds that opens none
/// says nothing of a write that leaves its pump for its read.
fn met_read_lanes(runs: &[[u64; 2]]) {
    let [all, held] = [0, 1].map(|count| runs.iter().map(|run| run[count]).sum::<u64>());
    assert!(all >= 12 && held >= 6, "VACUOUS: {all} lanes opened to read, {held} with reads held");
}

/// Every reply is the model's while the keys go cold, the settings move and a
/// client leaves.
#[test]
fn a_connections_replies_are_the_models_over_its_lanes() {
    let mut opened = Vec::new();
    // Few clients, then more than the cell has lane tasks.
    for (seed, far) in (0..16).map(|seed| (0x5EED + seed, 6)).chain([(0x1A7E, 24), (0x1A7F, 24)]) {
        let Met { lanes, read_lanes, turns, extents_read, .. } = Run::new(seed, far).finish(far);
        opened.push(read_lanes);
        assert!(lanes > 0 && extents_read > 0, "VACUOUS seed {seed:#x}: no lane or no read");
        assert!(far <= LANE_TASKS || turns > 0, "VACUOUS seed {seed:#x}: no lane gave a turn");
    }
    met_read_lanes(&opened);
}

/// The same over a pair of eight credits, where a client's commands meet what
/// the origin holds back (ADR-0255 D3): the lines of the pair, and the half,
/// past which a command stays with its connection until the next reply.
#[test]
fn a_connections_replies_are_the_models_past_the_half_of_its_pair() {
    let (mut waited, mut at_half, mut opened) = ([0; 2], 0, Vec::new());
    for seed in (0..12).map(|seed| 0xCEED + seed) {
        let leg = ExtentWindowLeg::Peer;
        let mesh = crate::harness::scenario_mesh(1024, 8);
        let shape = BootShape { mesh, ..BootShape::default() };
        let run = Run::over(Rig::shaped(leg, shape, ALWAYS, b"4kb"), seed, 6);
        let Met { lanes, read_lanes, lines, halves, .. } = run.finish(6);
        opened.push(read_lanes);
        assert!(lanes > 0, "VACUOUS seed {seed:#x}: no lane");
        at_half += halves;
        waited = [waited[0] + lines[0], waited[1] + lines[1]];
    }
    assert!(at_half > 12, "VACUOUS: {at_half} rounds at the half or past it");
    assert!(waited.iter().all(|&rounds| rounds > 0), "VACUOUS: {waited:?} rounds with a waiter");
    met_read_lanes(&opened);
}

/// A power cut in any round: the keys of each client hold a state of the model
/// no older than the last reply it read, so no `always` write was answered
/// before every record of it was durable, in a lane or beside one.
#[test]
fn a_cut_leaves_no_state_older_than_a_reply() {
    let (mut owed, mut opened) = (0, Vec::new());
    for seed in 0..24 {
        let mut run = Run::new(0xC07_0000 + seed, 6);
        let (cool_at, cut_at) = (run.below(ROUNDS), run.below(ROUNDS));
        for round in 0..=cut_at {
            if round == cool_at {
                run.cool();
            }
            run.round(false);
        }
        let met = run.met();
        owed += usize::from(met.owed_at_cut > 0 && met.lanes > 0);
        opened.push(met.read_lanes);
        run.rig.withhold(None, None);
        run.rig.clients.clear();
        run.rig.node = None;
        run.rig.disk.power_cut(run.seed);
        run.rig.boot();
        run.end("after the cut");
    }
    assert!(owed > 12, "VACUOUS: {owed} of 24 cuts met a client that was owed a reply");
    met_read_lanes(&opened);
}
