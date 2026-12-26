//! A power cut at any step of a checkpoint's walk over tiered tables, under
//! clients that write, delete, append to and read what the walk names or
//! leaves out (ADR-0260 D1, D2, D8). The walk leaves out what was written
//! after its begin, so a boot must find each such record in the log: every
//! write that was durable at the cut is there, and nothing older than it.

use super::*;
use inf_foundation::rng::Entropy;
use std::collections::BTreeMap;

const SPACES: [&[u8]; 2] = [b"cut0", b"cut1"];
const CLIENTS: usize = 6;
const KEYS_EACH: u64 = 220;
/// An `everysec` write is durable this long after its answer.
const EVERYSEC_NS: u64 = 2_000_000_000;
/// The least length stored in an extent, `BLOB-THRESHOLD`'s `4kb`.
const BLOB: usize = 4096;

/// What one key held, in the order its one client wrote it: each state, `None`
/// for no key, and when it was answered.
#[derive(Default)]
struct History(Vec<(Option<Vec<u8>>, Option<u64>)>);

impl History {
    fn last(&self) -> Option<&Vec<u8>> {
        self.0.last().and_then(|(state, _)| state.as_ref())
    }

    /// Whether a boot may read `found`: no state older than the last one that
    /// was durable at the cut.
    fn admits(&self, found: Option<&[u8]>, durable_by: u64) -> bool {
        let durable = |answered: Option<u64>| answered.is_some_and(|at| at <= durable_by);
        let floor = self.0.iter().rposition(|(_, at)| durable(*at));
        let from = floor.unwrap_or(0);
        (floor.is_none() && found.is_none())
            || self.0[from..].iter().any(|(state, _)| state.as_deref() == found)
    }
}

/// What a client waits for.
enum Asked {
    Read(Vec<u8>),
    /// The keys it wrote, each of whose last state this answers.
    Wrote(Vec<Vec<u8>>),
}

#[derive(Default, Debug)]
struct Met {
    cuts_under_a_walk: u64,
    cuts_behind_a_landing: u64,
    steps_under_a_walk: u64,
    refused: u64,
    moved: u64,
    settled_under_a_walk: u64,
}

struct Lives {
    rig: Rig,
    seeds: SplitMix64,
    always: bool,
    options: Vec<Vec<u8>>,
    spaces: usize,
    keys: BTreeMap<Vec<u8>, History>,
    asked: Vec<Option<Asked>>,
    met: Met,
}

fn value(seeds: &mut SplitMix64) -> Vec<u8> {
    let len = match seeds.next_u64() % 16 {
        0 => 4096 + (seeds.next_u64() % 9000) as usize,
        1..=5 => 24 + (seeds.next_u64() % 200) as usize,
        _ => 700 + (seeds.next_u64() % 1500) as usize,
    };
    vec![b'a' + (seeds.next_u64() % 26) as u8; len]
}

impl Lives {
    fn of(seed: u64) -> Lives {
        let mut seeds = SplitMix64::new(seed ^ 0x03A1_CCA7);
        let leg = ExtentWindowLeg::Burst;
        let shape = BootShape { mesh: leg.mesh(), ..BootShape::default() };
        let mut harness = ExtentWindowScenario::m4_extent_window(SEED, leg).harness();
        harness.segment_bytes = 8 << 20;
        harness.ckpt_stream_bytes_per_sec = Some((64 << 10) << (seeds.next_u64() % 6));
        let always = seeds.next_u64().is_multiple_of(2);
        let (ratio, fraction) = (seeds.next_u64() % 3, seeds.next_u64() % 2);
        let options = [
            &b"COMPACTION-DEAD-RATIO"[..],
            [&b"50"[..], b"55", b"70"][ratio as usize],
            b"MUTABLE-FRACTION",
            [&b"100"[..], b"250"][fraction as usize],
            b"BLOB-THRESHOLD",
            b"4kb",
        ];
        let spaces = 1 + (seeds.next_u64() % 2) as usize;
        let mut lives = Lives {
            rig: Rig::over(harness, shape, EVERYSEC, b"4kb"),
            always,
            options: options.iter().map(|option| option.to_vec()).collect(),
            spaces,
            keys: BTreeMap::new(),
            asked: Vec::new(),
            met: Met::default(),
            seeds,
        };
        let user = lives.rig.connect(OWNER);
        for space in &SPACES[..spaces] {
            let fsync = if always { ALWAYS } else { EVERYSEC };
            let mut create: Vec<&[u8]> = vec![b"INF.NS", b"CREATE", space, b"MODE", b"durable"];
            create.extend([&b"FSYNC"[..], fsync, b"MEM-BUDGET", b"3mb"]);
            create.extend(lives.options.iter().map(Vec::as_slice));
            assert_eq!(lives.rig.call(user, &create), OK);
        }
        lives
    }

    /// The clients of a life, each of one namespace.
    fn connect(&mut self) {
        self.asked.clear();
        self.rig.clients.clear();
        let shadow = self.seeds.next_u64().is_multiple_of(2);
        for client in 0..CLIENTS {
            let user = self.rig.connect(OWNER);
            assert_eq!(user, client);
            let space = SPACES[client % self.spaces];
            assert_eq!(self.rig.call(user, &[b"INF.NS", b"USE", space]), OK);
            self.asked.push(None);
        }
        let on: &[u8] = if shadow { b"yes" } else { b"no" };
        assert_eq!(self.rig.call(0, &[b"CONFIG", b"SET", b"tiered-shadow-overwrite", on]), OK);
        assert_eq!(self.rig.call(0, &[b"CONFIG", b"SET", b"tiered-promote-on-read", b"yes"]), OK);
    }

    fn key(&mut self, client: usize) -> Vec<u8> {
        let n = match self.seeds.next_u64() % 4 {
            // A few hot keys, so that a cold one is read twice and moves.
            0 => self.seeds.next_u64() % 12,
            _ => self.seeds.next_u64() % KEYS_EACH,
        };
        format!("c{client}:{n:04}").into_bytes()
    }

    fn write(&mut self, key: &[u8], state: Option<Vec<u8>>) {
        self.keys.entry(key.to_vec()).or_default().0.push((state, None));
    }

    /// The next command of an idle client.
    fn ask(&mut self, client: usize) {
        let key = self.key(client);
        let last = self.keys.get(&key).and_then(|history| history.last().cloned());
        let kind = self.seeds.next_u64() % 16;
        let new = value(&mut self.seeds);
        let asked = match kind {
            0..=6 => {
                self.rig.send(client, &[b"SET", &key, &new]);
                self.write(&key, Some(new));
                Asked::Wrote(vec![key])
            }
            7 | 8 => {
                self.rig.send(client, &[b"DEL", &key]);
                self.write(&key, None);
                Asked::Wrote(vec![key])
            }
            9 => {
                let tail = &new[..24];
                self.rig.send(client, &[b"APPEND", &key, tail]);
                self.write(&key, Some([&last.unwrap_or_default()[..], tail].concat()));
                Asked::Wrote(vec![key])
            }
            10 => {
                let other = self.key(client);
                if other == key {
                    return;
                }
                let second = value(&mut self.seeds);
                self.rig.send(client, &[b"MSET", &key, &new, &other, &second]);
                self.write(&key, Some(new));
                self.write(&other, Some(second));
                Asked::Wrote(vec![key, other])
            }
            11 => {
                self.rig.send(client, &[b"GETDEL", &key]);
                self.write(&key, None);
                Asked::Wrote(vec![key])
            }
            _ => {
                self.rig.send(client, &[b"GET", &key]);
                Asked::Read(key)
            }
        };
        self.asked[client] = Some(asked);
    }

    /// Takes the replies that came.
    fn answers(&mut self) {
        let now = self.rig.clock.now().0;
        for client in 0..CLIENTS {
            if self.rig.clients[client].owed > 0 {
                continue;
            }
            let Some(asked) = self.asked[client].take() else { continue };
            let reply = self.rig.replies(client).pop().expect("a reply");
            let refused = reply.starts_with(b"-");
            match asked {
                Asked::Read(key) => {
                    let state = self.keys.get(&key).and_then(History::last);
                    let want = state.map_or(b"$-1\r\n".to_vec(), |state| bulk(state));
                    let name = String::from_utf8_lossy(&key).into_owned();
                    assert!(refused || reply == want, "{name} reads {} bytes live", reply.len());
                }
                Asked::Wrote(keys) => {
                    if refused {
                        assert!(reply.starts_with(b"-STALLED"), "{}", show(&reply));
                        self.met.refused += 1;
                    }
                    for key in keys {
                        let states = &mut self.keys.get_mut(&key).expect("written").0;
                        if refused {
                            // One of an `MSET` may have been placed: either
                            // state stands, as a write that was cut.
                            let before =
                                states.len().checked_sub(2).and_then(|at| states[at].0.clone());
                            states.push((before, None));
                        } else {
                            states.last_mut().expect("written").1 = Some(now);
                        }
                    }
                }
            }
            if refused {
                // What a refused write left is read before it is written again.
                self.settle_refused(client);
            }
        }
    }

    /// Reads each key of `client` whose last write was refused.
    fn settle_refused(&mut self, client: usize) {
        let prefix = format!("c{client}:").into_bytes();
        let open: Vec<Vec<u8>> = self
            .keys
            .iter()
            .filter(|(key, history)| {
                key.starts_with(&prefix) && history.0.last().is_some_and(|(_, at)| at.is_none())
            })
            .map(|(key, _)| key.clone())
            .collect();
        for key in open {
            let reply = self.rig.call(client, &[b"GET", &key]);
            let history = self.keys.get_mut(&key).expect("written");
            let state = history
                .0
                .iter()
                .rev()
                .take(3)
                .map(|(state, _)| state.clone())
                .find(|state| reply == state.as_ref().map_or(b"$-1\r\n".to_vec(), |s| bulk(s)));
            history.0.push((state.expect("one of the refused write's states"), None));
        }
    }

    fn traffic(&mut self, steps: u64) {
        for _ in 0..steps {
            for client in 0..CLIENTS {
                if self.asked[client].is_none() {
                    self.ask(client);
                }
            }
            self.rig.step();
            self.answers();
        }
    }

    fn walking(&self) -> bool {
        let ks = self.rig.node().plane(OWNER).keyspace();
        ks.tiered_namespaces().any(|(_, table)| table.space().walk_watermark().is_some())
    }

    fn landed(&self) -> u64 {
        self.rig.owner(|node| node.ckpts_completed.get())
    }

    fn moves(&self) -> u64 {
        let ks = self.rig.node().plane(OWNER).keyspace();
        let of = |table: &inf_store::TieredTable| {
            table.promotion_counters().promotions + table.space().counters().compact_slices
        };
        ks.tiered_namespaces().map(|(_, table)| of(table)).sum()
    }

    fn settled_under_a_walk(&self) -> u64 {
        let ks = self.rig.node().plane(OWNER).keyspace();
        ks.tiered_namespaces().map(|(_, table)| table.shadow_counters().deferred_walk).sum()
    }

    /// A life: writes, a checkpoint asked for under them, and a power cut some
    /// steps after its walk began or after it landed.
    fn live(&mut self, seed: u64, life: u64) {
        self.connect();
        let before = 200 + self.seeds.next_u64() % 1500;
        self.traffic(before);
        let landed = self.landed();
        let sender = self.rig.connect(OWNER);
        self.rig.send(sender, &[b"INF.CKPT"]);
        let mut under = 0u64;
        // Bound: a walk of some MiB at the slowest pace.
        let cut_at = self.seeds.next_u64() % 3;
        let after = self.seeds.next_u64() % 400;
        for _ in 0..60_000 {
            self.traffic(1);
            under += u64::from(self.walking());
            let done = match cut_at {
                0 => under > after,
                1 => self.landed() > landed,
                _ => self.landed() > landed && !self.walking() && under > 0,
            };
            if done || (self.landed() > landed && !self.walking()) {
                break;
            }
        }
        if cut_at == 2 {
            self.traffic(after);
            self.census(seed, life, "live");
        }
        self.met.steps_under_a_walk += under;
        self.met.moved += self.moves();
        self.met.settled_under_a_walk += self.settled_under_a_walk();
        self.met.cuts_under_a_walk += u64::from(self.walking());
        self.met.cuts_behind_a_landing += u64::from(self.landed() > landed);
        let now = self.rig.clock.now().0;
        let durable_by = if self.always { now } else { now.saturating_sub(EVERYSEC_NS) };
        self.rig.clients.clear();
        self.rig.node = None;
        self.rig.disk.power_cut(seed ^ (life << 40) ^ 0xC07);
        self.rig.boot();
        self.audit(seed, life, durable_by);
    }

    /// Each key as the boot reads it, which is what it holds from here on.
    fn audit(&mut self, seed: u64, life: u64, durable_by: u64) {
        self.connect();
        let now = self.rig.clock.now().0;
        let keys: Vec<Vec<u8>> = self.keys.keys().cloned().collect();
        for key in keys {
            let client = usize::from(key[1] - b'0');
            let reply = self.rig.call(client, &[b"GET", &key]);
            let found = match &reply[..] {
                b"$-1\r\n" => None,
                body => {
                    let at = body.iter().position(|&b| b == b'\n').expect("a header") + 1;
                    Some(body[at..body.len() - 2].to_vec())
                }
            };
            let history = self.keys.get_mut(&key).expect("a key");
            assert!(
                history.admits(found.as_deref(), durable_by),
                "seed {seed:#x} life {life}: {} reads {:?} bytes behind the cut; it held {:?} \
                 (durable by {durable_by}, always {})",
                String::from_utf8_lossy(&key),
                found.as_ref().map(Vec::len),
                history
                    .0
                    .iter()
                    .rev()
                    .take(4)
                    .map(|(s, at)| (s.as_ref().map(Vec::len), at))
                    .collect::<Vec<_>>(),
                self.always,
            );
            history.0 = vec![(found, Some(now.saturating_sub(EVERYSEC_NS)))];
        }
        self.census(seed, life, "boot");
    }

    /// Once no write is out and no ticket open, a table holds each key once and
    /// counts each blob that a key holds, and no other.
    fn census(&mut self, seed: u64, life: u64, when: &str) {
        let open = |lives: &Lives| {
            let ks = lives.rig.node().plane(OWNER).keyspace();
            let tickets: usize = ks.tiered_namespaces().map(|(_, t)| t.shadow_pending()).sum();
            tickets > 0 || lives.rig.clients.iter().any(|client| client.owed > 0)
        };
        for _ in 0..STALL_STEPS {
            if !open(self) {
                break;
            }
            self.rig.step();
            self.answers();
        }
        assert!(!open(self), "seed {seed:#x} life {life} {when}: a ticket or a write stays out");
        let mut held = vec![(0, 0); self.spaces];
        for (key, history) in &self.keys {
            let Some(state) = history.last() else { continue };
            let (keys, blobs) = &mut held[usize::from(key[1] - b'0') % self.spaces];
            (*keys, *blobs) = (*keys + 1, *blobs + usize::from(state.len() >= BLOB));
        }
        let mut counted: Vec<(usize, usize)> = {
            let ks = self.rig.node().plane(OWNER).keyspace();
            let of =
                |table: &inf_store::TieredTable| (table.len(), table.extent_references().count());
            ks.tiered_namespaces().map(|(_, table)| of(table)).collect()
        };
        // The rig's own namespace holds nothing.
        for tables in [&mut held, &mut counted] {
            tables.retain(|table| *table != (0, 0));
            tables.sort_unstable();
        }
        assert_eq!(counted, held, "seed {seed:#x} life {life} {when}: keys and blobs");
    }
}

fn show(reply: &[u8]) -> String {
    String::from_utf8_lossy(&reply[..reply.len().min(80)]).into_owned()
}

fn run(seed: u64) -> Met {
    let mut lives = Lives::of(seed);
    for life in 0..3 {
        lives.live(seed, life);
    }
    lives.met
}

/// Whatever step of a walk a power cut falls on, and behind its landing, a
/// boot reads each key as its last durable write left it, or as a later one.
#[test]
fn a_cut_at_any_step_of_a_walk_loses_no_durable_write() {
    const SEEDS: std::ops::Range<u64> = 0x1A00..0x1A0C;
    let mut met = Met::default();
    for seed in SEEDS {
        let one = run(seed);
        met.cuts_under_a_walk += one.cuts_under_a_walk;
        met.cuts_behind_a_landing += one.cuts_behind_a_landing;
        met.steps_under_a_walk += one.steps_under_a_walk;
        met.refused += one.refused;
        met.moved += one.moved;
        met.settled_under_a_walk += one.settled_under_a_walk;
    }
    eprintln!("{met:?}");
    assert!(met.cuts_under_a_walk > 0 && met.cuts_behind_a_landing > 0, "VACUOUS: {met:?}");
    assert!(met.moved > 0, "VACUOUS: no record moved: {met:?}");
    assert!(met.settled_under_a_walk > 0, "VACUOUS: no ticket settled under a walk: {met:?}");
}
