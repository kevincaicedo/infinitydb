//! Phase 7f: pairs of keys the index cannot tell apart, cold together: some
//! share the whole hash, some its 22-bit filter and home group alone. Every
//! command on one of them reads until the bytes name its key, and what it asks
//! the index after a read is whether that record still stands there, never
//! which slot of the filter comes first.
//!
//! Two halves, over fresh pairs on one cell. **Inside the read:** the key is
//! cold, its neighbour in RAM and in the slot probed first; the command's read
//! is held at the device while filler pushes the neighbour out of RAM, then
//! released. **At rest:** both are cold and nothing moves. Oracle: a map of
//! the phase's own writes answers each command; at the end every key reads
//! back as the map has it, and `DBSIZE` counts each once. A row whose
//! neighbour did not stand first and cold is VACUOUS.
//!
//! Chance now and then gives a pair's filter a third record: that pair is
//! passed over and counted. No filler waits on a cold record: a filler key the
//! index offers a cold slot for is not written, since its `SET` would owe the
//! read the row holds.

use super::late::{Late, Verdict, burst_quiet, end_quiet, fill_batch_of};
use super::*;
use crate::driver::Clause;

/// The pairs' hashtag as [`fill_batch_of`] takes it: the filler shares their cell.
const TAG: &str = "shadow-collide";
/// The phase's first filler batch: phase 7c fills the same cell under the same
/// tag from batch 0, and each key here is new.
const FIRST_BATCH: u64 = 1 << 20;
/// Filler batches one cooling writes at most: 64 × 32 × 2 KiB on one cell,
/// above the namespace's memory budget.
const FILL_BATCHES_MAX: u64 = 64;
/// A blob's value: above the namespace's 4 KiB threshold, one read window.
const BLOB_BYTES: usize = 6 << 10;
const INLINE_BYTES: usize = 1_500;

/// A command on a pair's second key, whose slot is probed after the first's.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Verb {
    Get,
    Mget,
    Del,
    Getdel,
    Getset,
    Append,
}

impl Verb {
    /// What a judged command says of itself.
    fn named(self, blob: bool) -> String {
        format!("{self:?} (blob: {blob})")
    }
}

/// The commands held inside their read, and those at rest; the last field is
/// whether the pair's values are blobs.
const INSIDE: [(Verb, bool); 6] = [
    (Verb::Get, false),
    (Verb::Mget, false),
    (Verb::Del, false),
    (Verb::Getset, false),
    (Verb::Append, true),
    (Verb::Get, true),
];
const AT_REST: [(Verb, bool); 5] = [
    (Verb::Del, false),
    (Verb::Getdel, false),
    (Verb::Getdel, true),
    (Verb::Append, true),
    (Verb::Getset, true),
];

/// Two keys and the row judged on them. The first is written first, and each
/// half names the pair again by the index ([`Phase::arrange`]): its first is
/// the key whose slot is probed first.
struct Pair {
    first: Vec<u8>,
    second: Vec<u8>,
    verb: Verb,
    blob: bool,
}

struct Phase<'p, 'l> {
    cx: &'p mut Late<'l>,
    node: &'p mut Node,
    /// The owning cell, and the client connected to it.
    owner: usize,
    client: MiniClient,
    /// What the phase wrote: the oracle.
    model: BTreeMap<Vec<u8>, Vec<u8>>,
    /// Pairs [`Phase::arrange`] passed over: written, read back, not judged.
    passed: Vec<Pair>,
    /// Filler batches written, each of new keys.
    batches: u64,
    values: u64,
}

macro_rules! bail {
    ($phase:expr, $($arg:tt)*) => {{
        $phase.cx.fail(Clause::here(), format!($($arg)*));
        return Err(());
    }};
}

pub(super) fn phase_7f(cx: &mut Late<'_>, node: &mut Node, audit: &mut MiniClient) -> Verdict {
    let ratio = burst_quiet(cx, node, audit)?;
    let seed = cx.scenario.seed;
    // Each row twice: over a pair of one hash, and over one of one filter.
    let tag = seed ^ 0x7F7F_0000;
    let hasher = crate::harness::node_hasher(cx.harness.seed);
    let mut of_filter =
        inf_store::filter_collision_pairs(&hasher, tag, INSIDE.len() + AT_REST.len()).into_iter();
    let mut of_hash = (0..).map(|i: u64| {
        let (first, second) = inf_store::forced_collision_pair(tag ^ i);
        (first.to_vec(), second.to_vec())
    });
    let mut pairs = |rows: &[(Verb, bool)]| -> Vec<Pair> {
        rows.iter()
            .flat_map(|&(verb, blob)| {
                let kinds = [of_hash.next(), of_filter.next()];
                kinds.map(|pair| {
                    let (first, second) = pair.expect("a pair for each row");
                    Pair { first, second, verb, blob }
                })
            })
            .collect()
    };
    let (mut inside, mut rest) = (pairs(&INSIDE), pairs(&AT_REST));
    let owner = support::owner_cell(cx.scenario.cells, &inside[0].first);
    let client = MiniClient::connect(node, owner);
    let mut phase = Phase {
        cx,
        node,
        owner,
        client,
        model: BTreeMap::new(),
        passed: Vec::new(),
        batches: FIRST_BATCH,
        values: 0,
    };
    phase.expect(&[b"INF.NS", b"USE", NS_NAME], b"+OK\r\n")?;
    let before = phase.dbsize()?;
    for pair in inside.iter().chain(&rest) {
        for key in [&pair.first, &pair.second] {
            let value = phase.value(pair.blob);
            phase.expect(&[b"SET", key, &value], b"+OK\r\n")?;
            phase.model.insert(key.clone(), value);
        }
    }
    phase.cool()?;
    // Each half has its own pairs: both are judged before the phase ends, the
    // second on a client of its own where the first's may be owed a reply.
    let first = phase.inside_the_read(&mut inside);
    if first.is_err() {
        phase.reopen()?;
    }
    let halves = [first, phase.at_rest(&mut rest)];
    halves.into_iter().collect::<Verdict>()?;
    let passed = std::mem::take(&mut phase.passed);
    for pair in inside.iter().chain(&rest).chain(&passed) {
        phase.read_back(pair)?;
    }
    let live = phase.model.len() as u64 + (phase.batches - FIRST_BATCH) * late::FILL_KEYS;
    let counted = phase.dbsize()? - before;
    if counted != live {
        bail!(phase, "NEIGHBOUR VIOLATION: DBSIZE counts {counted} keys of the phase, not {live}");
    }
    phase.cx.report.neighbour_rows += (inside.len() + rest.len()) as u64;
    phase.cx.report.neighbour_pairs_passed += passed.len() as u64;
    end_quiet(cx, node, audit, &ratio)
}

impl Phase<'_, '_> {
    /// Another client of the owner in the namespace, in the first one's place.
    fn reopen(&mut self) -> Verdict {
        self.client = MiniClient::connect(self.node, self.owner);
        self.expect(&[b"INF.NS", b"USE", NS_NAME], b"+OK\r\n")
    }

    /// One batch of filler whose keys the index offers no cold slot.
    fn fill(&mut self) -> Verdict {
        let cells = self.cx.scenario.cells;
        let apart = |node: &Node, key: &[u8]| Ok(cooling::strangers(node, cells, key)?.is_empty());
        fill_batch_of(self.cx, self.node, &mut self.client, TAG, self.batches, apart)?;
        self.batches += 1;
        Ok(())
    }

    fn value(&mut self, blob: bool) -> Vec<u8> {
        self.values += 1;
        let len = if blob { BLOB_BYTES } else { INLINE_BYTES };
        value_bytes(b'n', 996, self.values, len + self.values as usize)
    }

    /// `argv` on the phase's client; no reply in the harness's bound is one
    /// the server never gave.
    fn call(&mut self, argv: &[&[u8]]) -> Verdict<Option<Vec<u8>>> {
        let step = self.cx.scenario.step_ns_max;
        let cx = &mut *self.cx;
        match self.client.call(self.node, cx.rng, cx.clock, cx.disk, step, argv) {
            Ok(reply) => {
                self.cx.report.commands_done += 1;
                Ok(reply)
            }
            Err(err) => bail!(self, "phase-7f call: {err}"),
        }
    }

    fn expect(&mut self, argv: &[&[u8]], want: &[u8]) -> Verdict {
        let reply = self.call(argv)?;
        self.judge(&String::from_utf8_lossy(argv[0]), reply.as_deref(), want)
    }

    fn judge(&mut self, what: &str, reply: Option<&[u8]>, want: &[u8]) -> Verdict {
        if reply == Some(want) {
            return Ok(());
        }
        let got = reply.map_or("no reply".to_owned(), preview);
        bail!(self, "NEIGHBOUR VIOLATION: {what} answered {got}, wanted {}", preview(want));
    }

    fn dbsize(&mut self) -> Verdict<u64> {
        let cx = &mut *self.cx;
        match dbsize_sum(self.node, cx.rng, cx.clock, cx.disk, cx.scenario) {
            Ok(n) => Ok(n),
            Err(err) => bail!(self, "phase-7f DBSIZE: {err}"),
        }
    }

    /// The owning cell's head and tail in the namespace.
    fn marks(&mut self) -> Verdict<(u64, u64)> {
        let step = self.cx.scenario.step_ns_max;
        let cx = &mut *self.cx;
        let text = info_tiering(&mut self.client, self.node, cx.rng, cx.clock, cx.disk, step);
        let marks = text.ok().and_then(|text| {
            let line = text.lines().find(|line| line.starts_with("tiering_ns"))?;
            let field = |name: &str| {
                let at = line.split([':', ',']).find_map(|kv| kv.strip_prefix(name))?;
                at.parse::<u64>().ok()
            };
            Some((field("head=")?, field("tail=")?))
        });
        match marks {
            Some(marks) => Ok(marks),
            None => bail!(self, "phase-7f: INFO tiering names no head and tail"),
        }
    }

    /// Filler until every record written so far has left RAM, each key of the
    /// model among them.
    fn cool(&mut self) -> Verdict {
        let (_, below) = self.marks()?;
        for _ in 0..FILL_BATCHES_MAX {
            self.fill()?;
            if self.marks()?.0 >= below && self.all_cold()? {
                return Ok(());
            }
        }
        bail!(self, "NEIGHBOUR ROW VACUOUS: {FILL_BATCHES_MAX} filler batches left keys in RAM");
    }

    fn all_cold(&mut self) -> Verdict<bool> {
        for key in self.model.keys() {
            match cooling::is_cold(self.node, self.cx.scenario.cells, key) {
                Ok(true) => {}
                Ok(false) => return Ok(false),
                Err(err) => bail!(self, "phase-7f {err}"),
            }
        }
        Ok(true)
    }

    /// Names each pair's keys by the slot the index probes first. A slot
    /// follows the order of the writes only until the table grows: the copy
    /// into the larger table goes by position, and a probe chain that wrapped
    /// past the last group leaves its later key at the lower one. Both keys
    /// are cold and as written, so the earlier write is the lower address. A
    /// pair whose filter a third record shares is passed over; each command
    /// keeps the other of its two pairs, or its row is VACUOUS.
    fn arrange(&mut self, pairs: &mut Vec<Pair>) -> Verdict {
        let rows: Vec<(Verb, bool)> = pairs.iter().map(|pair| (pair.verb, pair.blob)).collect();
        for mut pair in std::mem::take(pairs) {
            let order = match cooling::cold_slots(self.node, self.cx.scenario.cells, &pair.second) {
                Ok(order) => order,
                Err(err) => bail!(self, "phase-7f {err}"),
            };
            match *order.as_slice() {
                [] | [_] => {
                    bail!(self, "NEIGHBOUR ROW VACUOUS: {} cold slots answer a pair", order.len())
                }
                [probed, behind] => {
                    if behind < probed {
                        std::mem::swap(&mut pair.first, &mut pair.second);
                    }
                    pairs.push(pair);
                }
                [_, _, _, ..] => self.passed.push(pair),
            }
        }
        for (verb, blob) in rows {
            if !pairs.iter().any(|pair| (pair.verb, pair.blob) == (verb, blob)) {
                let row = verb.named(blob);
                bail!(self, "NEIGHBOUR ROW VACUOUS: no pair of {row} is alone in its filter");
            }
        }
        Ok(())
    }

    /// Tier reads the owner's device completed: the harness's own count.
    fn reads(&self) -> u64 {
        self.node.driver(self.owner).observed_io().read_completions
    }

    /// The command's words on `key`, and the reply the model owes; the model
    /// moves as the command is sent.
    fn owed(&mut self, verb: Verb, blob: bool, key: &[u8]) -> (Vec<Vec<u8>>, Vec<u8>) {
        let held = self.model.get(key).cloned().expect("the phase wrote each key");
        let word = |word: &[u8]| word.to_vec();
        match verb {
            Verb::Get => (vec![word(b"GET"), word(key)], bulk(&held)),
            Verb::Mget => {
                (vec![word(b"MGET"), word(key)], [b"*1\r\n".to_vec(), bulk(&held)].concat())
            }
            Verb::Del => {
                self.model.remove(key);
                (vec![word(b"DEL"), word(key)], b":1\r\n".to_vec())
            }
            Verb::Getdel => {
                self.model.remove(key);
                (vec![word(b"GETDEL"), word(key)], bulk(&held))
            }
            Verb::Getset => {
                let value = self.value(blob);
                self.model.insert(word(key), value.clone());
                (vec![word(b"GETSET"), word(key), value], bulk(&held))
            }
            Verb::Append => {
                let grown = [held.as_slice(), b"!"].concat();
                let len = format!(":{}\r\n", grown.len()).into_bytes();
                self.model.insert(word(key), grown);
                (vec![word(b"APPEND"), word(key), word(b"!")], len)
            }
        }
    }

    /// Each pair's second key read once while both are cold: a read of its
    /// neighbour first is the proof that the neighbour's slot stands first.
    fn neighbours_stand_first(&mut self, pairs: &[Pair]) -> Verdict {
        for pair in pairs {
            let before = self.reads();
            let want = bulk(&self.model[&pair.second]);
            self.expect(&[b"GET", &pair.second], &want)?;
            let (reads, own) = (self.reads() - before, 1 + u64::from(pair.blob));
            if reads <= own {
                bail!(self, "NEIGHBOUR ROW VACUOUS: {reads} reads found a key behind another");
            }
        }
        Ok(())
    }

    /// The neighbour goes cold while the command's first read is held.
    fn inside_the_read(&mut self, pairs: &mut Vec<Pair>) -> Verdict {
        self.arrange(pairs)?;
        let pairs = &*pairs;
        self.neighbours_stand_first(pairs)?;
        for pair in pairs {
            // A write that is no plain SET reads its key and keeps its slot.
            let (argv, want) = self.owed(Verb::Getset, pair.blob, &pair.first);
            self.expect(&words(&argv), &want)?;
        }
        let (head, below) = self.marks()?;
        let mut racers = Vec::with_capacity(pairs.len());
        for _ in pairs {
            let mut racer = MiniClient::connect(self.node, self.owner);
            std::mem::swap(&mut racer, &mut self.client);
            self.expect(&[b"INF.NS", b"USE", NS_NAME], b"+OK\r\n")?;
            std::mem::swap(&mut racer, &mut self.client);
            racers.push(racer);
        }
        let mut wants = Vec::with_capacity(pairs.len());
        self.cx.disk.hold_reads(Some(is_tier_file));
        for (pair, racer) in pairs.iter().zip(&mut racers) {
            let (argv, want) = self.owed(pair.verb, pair.blob, &pair.second);
            racer.send(self.node, &words(&argv));
            wants.push(want);
        }
        let raced = self.race(&mut racers, below);
        self.cx.disk.hold_reads(None);
        let early = raced?;
        if head >= below || early > 0 {
            bail!(self, "NEIGHBOUR ROW VACUOUS: {early} replies before the neighbours went cold");
        }
        let mut replies: Vec<Option<Vec<u8>>> = vec![None; racers.len()];
        for _ in 0..STALL_STEPS {
            self.step()?;
            for (racer, reply) in racers.iter_mut().zip(&mut replies) {
                if reply.is_none() {
                    *reply = racer.recv(self.node);
                }
            }
            if replies.iter().all(Option::is_some) {
                break;
            }
        }
        let judged: Vec<Verdict> = pairs
            .iter()
            .zip(replies.iter().zip(&wants))
            .map(|(Pair { verb, blob, .. }, (reply, want))| {
                let what = format!("{}, its neighbour cold inside the read", verb.named(*blob));
                self.judge(&what, reply.as_deref(), want)
            })
            .collect();
        judged.into_iter().collect()
    }

    /// Steps until the device holds a read of each racer, then filler until
    /// the neighbours below `below` left RAM. Returns the replies that came
    /// meanwhile: none may.
    fn race(&mut self, racers: &mut [MiniClient], below: u64) -> Verdict<usize> {
        let held = steady_held_reads(STALL_STEPS, || {
            self.step()?;
            Ok(HeldReads::Waiting(self.node.driver(self.owner).held_reads()))
        })?;
        if held == 0 {
            bail!(self, "NEIGHBOUR ROW VACUOUS: no command's read reached the device");
        }
        let mut batches = 0;
        while self.marks()?.0 < below {
            if batches == FILL_BATCHES_MAX {
                bail!(self, "NEIGHBOUR ROW VACUOUS: {batches} batches left the neighbours in RAM");
            }
            batches += 1;
            self.fill()?;
        }
        Ok(racers.iter_mut().filter_map(|racer| racer.recv(self.node)).count())
    }

    fn step(&mut self) -> Verdict {
        let cx = &mut *self.cx;
        cx.report.scheduler_steps += 1;
        match self.node.step(cx.rng, cx.clock, cx.disk, cx.scenario.step_ns_max) {
            Ok(_) => Ok(()),
            Err(err) => bail!(self, "phase-7f step: {err}"),
        }
    }

    /// Both cold and nothing moving: each command on the key behind its
    /// neighbour, then the same on the neighbour.
    fn at_rest(&mut self, pairs: &mut Vec<Pair>) -> Verdict {
        self.arrange(pairs)?;
        for &Pair { ref first, ref second, verb, blob } in &*pairs {
            for (key, place) in [(second, "behind"), (first, "in front")] {
                let before = self.reads();
                let (argv, want) = self.owed(verb, blob, key);
                let reply = self.call(&words(&argv))?;
                let what = format!("{} of the cold key {place}", verb.named(blob));
                self.judge(&what, reply.as_deref(), &want)?;
                let own = 1 + u64::from(blob);
                let reads = self.reads() - before;
                if reads < own + u64::from(place == "behind") {
                    bail!(self, "NEIGHBOUR ROW VACUOUS: {what} took {reads} reads");
                }
            }
        }
        Ok(())
    }

    /// Both keys of the pair, live or deleted, read as the model has them.
    fn read_back(&mut self, pair: &Pair) -> Verdict {
        for key in [&pair.first, &pair.second] {
            let want = self.model.get(key).map_or(b"$-1\r\n".to_vec(), |value| bulk(value));
            self.expect(&[b"GET", key], &want)?;
        }
        Ok(())
    }
}

fn words(argv: &[Vec<u8>]) -> Vec<&[u8]> {
    argv.iter().map(Vec::as_slice).collect()
}
