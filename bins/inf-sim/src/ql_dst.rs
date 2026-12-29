//! `m45-ql-storm`, `m45-ql-ddl` and `m45-ql-ttl`: `INF.QL` on a multi-cell
//! node under writes, index DDL and expiry, judged by a shadow of each cell's
//! applied writes.
//!
//! The apply feed reports, at each cell's apply, the scenario namespace's
//! writes: a whole-document `JSON.SET` whose document names a life-wide
//! version stamp, a `JSON.MERGE` of `t` and the next stamp, a `DEL`, a
//! `PEXPIRE` or a `PEXPIREAT`. A page's bracket on a
//! cell is the gaps from its request's send to its reply's read, and an item
//! passes P1 when its text is the version its stamp names, some segment of
//! that version overlaps the bracket on the key's cell and is live at the
//! earliest clock a read there can have, and the version meets the statement
//! by the harness's own evaluator. The serve point itself is held where it is
//! built, at the leg's one judge (ADR-0237 D8.3); the bracket is what a
//! client observes, and ADR-0105 D2 keeps per-leg modelling out of the oracle.
//!
//! The clauses: `ql-serve` (W1, P1 on every item), `ql-untouched` (W2, a
//! document nothing touched is emitted once by a drained statement),
//! `ql-count` (W3), `ql-point` (W4), `ql-line` (W5, a line in its request's
//! allowed set), `ql-cursor-moved` (W6), `ql-control` (W7, a quiesced phase
//! answers the model's set), `ql-order` (W8, `p` never decreases). A stall is
//! `ql-stall`, a broken setup `ql-premise`, and an engagement under its least
//! count `VACUOUS <clause>:`.

/// An engagement count and its token, the count's own identifier:
/// `count!(t.items)` is `("items", t.items)`, `count!(local)` is
/// `("local", local)`. A shortfall's line names the token before a colon, so
/// a canary row reads one count's line, never a clause any count can print.
macro_rules! count {
    ($owner:ident . $field:ident) => {
        (stringify!($field), $owner.$field)
    };
    ($local:ident) => {
        (stringify!($local), $local)
    };
}

mod ambient;
mod ddl;
mod judge;
pub(crate) mod lines;
mod shadow;
mod statement;
mod storm;
mod ttl;

pub use ambient::{AmbientFold, AmbientReport, run_ambient_single};
pub use ddl::QlDdlScenario;
pub use storm::StormScenario;
pub use ttl::QlTtlScenario;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::rc::Rc;

use inf_foundation::rng::{Entropy, SplitMix64};
use inf_foundation::time::{Clock, Nanos, VirtualClock};
use inf_log::fs::sim::SimDisk;
use inf_store::NsId;

use crate::backfill::{BackfillScenario, base};
use crate::driver::{Clause, Violations};
use crate::durable::{DurableScenario, MiniClient, Node, TraceObserver, boot, build_disk};
use shadow::{Mark, Shadow, Write};
use statement::Fields;

/// Pages one statement may take before the run calls it a stall.
const PAGES_MAX: u32 = 1_024;
/// Scheduler steps one life may take: a hang bound, never a verdict.
const LIFE_STEPS_MAX: u64 = 2_000_000;
/// Steps one wait may take, the readiness wait included: a hang bound.
const WAIT_STEPS_MAX: u64 = crate::durable::STALL_STEPS;
/// A large document's pad: its stored form past one leg's bytes by 4 KiB, so
/// its first page is the document alone, fetched.
const LARGE_PAD: u32 = (inf_server::limits::QL_LEG_BYTES_MAX + 4_096) as u32;
/// Served text past this is a large document's.
const LARGE_TEXT_MIN: usize = inf_server::limits::QL_LEG_BYTES_MAX;
const DIR: &str = "node";

/// What a life reached: the engagement counts and the oracle's resolution.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tally {
    pub pages: u64,
    pub items: u64,
    pub lines: u64,
    /// Items whose bracket admitted one segment, two, or more.
    pub exact: u64,
    pub two: u64,
    pub more: u64,
    /// Items with an event on their key inside their bracket.
    pub contested: u64,
    pub fetched_stubs: u64,
    pub straddles: u64,
    /// The flip writers' merges answered `+OK`, and those whose event was
    /// not among their owner's events of the step they were sent before.
    pub merges: u64,
    pub merges_late: u64,
    /// Statements of two pages or more ended by a null cursor.
    pub multi_page_drained: u64,
    pub scans_drained: u64,
    pub cursor_deletes: u64,
    pub cursor_moves: u64,
    /// `m45-ql-ddl`: rounds whose old cursor met the moved index serving,
    /// mid rounds whose DDL overlapped page 2's bracket, re-issued statements
    /// that drained.
    pub rounds_moved: u64,
    pub mid_overlapped: u64,
    pub reissued_drained: u64,
    /// `m45-ql-ttl`: waves whose crossing legs' cell reaped what they met,
    /// probes read inside the deadline's millisecond, pages across it.
    pub crossings_reaped: u64,
    pub probes_inside: u64,
    pub pages_across: u64,
    pub writes_refused: u64,
    /// Steps each phase of the life took, in its order: the run-time
    /// estimator's parts.
    pub phase_steps: [u64; 5],
}

impl Tally {
    fn resolution(&mut self, admissible: u32, contested: bool) {
        match admissible {
            1 => self.exact += 1,
            2 => self.two += 1,
            _ => self.more += 1,
        }
        self.contested += u64::from(contested);
    }
}

/// One life's report.
#[derive(Debug, Default)]
pub struct QlReport {
    pub seed: u64,
    pub cells: u16,
    pub violations: Violations,
    /// Engagement counts past their bounds, by clause: a single life's
    /// violations, a sweep's printed shortfalls. A clause is one key however
    /// many of its counts fell short, so a sweep counts the seed once.
    pub shortfalls: BTreeMap<&'static str, Vec<Shortfall>>,
    pub tally: Tally,
    pub scheduler_steps: u64,
    pub trace_hash: u64,
    pub state_hash: u64,
}

impl QlReport {
    #[must_use]
    pub fn ok(&self) -> bool {
        self.violations.is_empty()
    }
}

/// One engagement count past its bound: the count's token and the line that
/// names it, `VACUOUS <clause>: <token>: <reached>, under|over <bound>`.
#[derive(Debug)]
pub struct Shortfall {
    pub count: &'static str,
    pub line: String,
}

/// A life's engagement row: its clause, its count's token and value, and the
/// count's bound.
pub(crate) type Engagement = (&'static str, (&'static str, u64), Bound);

/// The rows of `engagement` whose count is past its bound, by clause.
fn shortfalls(engagement: &[Engagement]) -> BTreeMap<&'static str, Vec<Shortfall>> {
    let mut shortfalls: BTreeMap<&'static str, Vec<Shortfall>> = BTreeMap::new();
    for &(clause, (count, reached), bound) in engagement {
        let line = match bound {
            Bound::Least(least) => (reached < least)
                .then(|| format!("VACUOUS {clause}: {count}: {reached}, under {least}")),
            Bound::Ceiling(ceiling) => (reached > ceiling)
                .then(|| format!("VACUOUS {clause}: {count}: {reached}, over {ceiling}")),
        };
        if let Some(line) = line {
            shortfalls.entry(clause).or_default().push(Shortfall { count, line });
        }
    }
    shortfalls
}

/// A page as the wire carries it: its cursor, then its rows' pairs or its
/// count body.
#[derive(Debug, Default)]
pub(crate) struct Page {
    pub(crate) cursor: Option<Vec<u8>>,
    pub(crate) items: Vec<(Vec<u8>, Vec<u8>)>,
    pub(crate) count: Option<(u64, u64)>,
}

impl Page {
    /// `*2`, the cursor's bulk or the null, then `*2n` bulk pairs or `*2` of
    /// two integers; `None` for any other reply.
    pub(crate) fn parse(frame: &[u8]) -> Option<Page> {
        let mut at = frame.strip_prefix(b"*2\r\n")?;
        let cursor = if let Some(rest) = at.strip_prefix(b"$-1\r\n") {
            at = rest;
            None
        } else {
            Some(bulk(&mut at)?)
        };
        let n: usize = header(&mut at, b'*')?;
        let mut page = Page { cursor, ..Page::default() };
        if at.first() == Some(&b':') {
            let count = header(&mut at, b':')?;
            let scanned = header(&mut at, b':')?;
            page.count = (n == 2).then_some((count, scanned));
            return (at.is_empty() && page.count.is_some()).then_some(page);
        }
        for _ in 0..n / 2 {
            let key = bulk(&mut at)?;
            let document = bulk(&mut at)?;
            page.items.push((key, document));
        }
        (at.is_empty() && n.is_multiple_of(2)).then_some(page)
    }
}

/// One `<sigil><number>\r\n` at the head of `at`.
fn header<T: std::str::FromStr>(at: &mut &[u8], sigil: u8) -> Option<T> {
    let rest = at.strip_prefix(&[sigil])?;
    let end = rest.windows(2).position(|w| w == b"\r\n")?;
    let value = std::str::from_utf8(&rest[..end]).ok()?.parse().ok()?;
    *at = &rest[end + 2..];
    Some(value)
}

fn bulk(at: &mut &[u8]) -> Option<Vec<u8>> {
    let length: usize = header(at, b'$')?;
    let bytes = at.get(..length)?.to_vec();
    *at = at.get(length..)?.strip_prefix(b"\r\n")?;
    Some(bytes)
}

/// The class of a key, which decides who writes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeyClass {
    /// Overwritten, created and deleted by the writers.
    Regular,
    /// Given a deadline by the writers, never rewritten while live.
    Ttl,
    /// A document past one leg's bytes: the flip writer's.
    Large,
    /// A wave's block document: its deadline the wave's, never written by a
    /// writer.
    Block,
}

/// What the harness knows of a key from the replies it read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeyState {
    Absent,
    Live,
    /// Its deadline's millisecond.
    Expiring(u64),
    /// A command on it is in flight.
    Busy,
}

/// One key the life writes.
#[derive(Clone, Debug)]
pub(crate) struct Key {
    pub(crate) pk: Vec<u8>,
    pub(crate) class: KeyClass,
    pub(crate) state: KeyState,
    pub(crate) fields: Fields,
}

/// A life's engagement count's bound: a least count it must reach, or a
/// ceiling it must not pass. Either crossed reads `VACUOUS <clause>:`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Bound {
    Least(u64),
    Ceiling(u64),
}

/// A merge a flip writer sent: its stamp, the step it was sent before, and
/// the step whose feed held its event.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Flip {
    stamp: u64,
    sent_step: u64,
    applied_step: Option<u64>,
}

/// A flip writer: one connection to a cell, whose large documents it merges
/// pipelined, awaiting no reply; its merges unanswered, in order.
#[derive(Debug)]
pub(crate) struct FlipWriter {
    pub(crate) conn: usize,
    pub(crate) owed: Vec<Flip>,
}

/// A background writer: its connection, its kind and the command in flight.
#[derive(Debug)]
pub(crate) struct Writer {
    pub(crate) conn: usize,
    pub(crate) kind: WriterKind,
    pub(crate) remaining: u64,
    pub(crate) think: u32,
    pub(crate) think_max: u32,
    pub(crate) inflight: Option<(usize, KeyState)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WriterKind {
    /// Overwrite 55 %, create 15 %, `DEL` 15 %, `PEXPIRE` 15 % of TTL keys.
    Storm,
    /// Overwrite 60 %, create 20 %, `DEL` 20 % of regular keys: no deadline.
    Churn,
}

/// One life: the node, its clients, the shadow and the oracle's tallies.
pub(crate) struct Life {
    pub(crate) seed: u64,
    pub(crate) cells: u16,
    pub(crate) node: Node,
    pub(crate) rng: SplitMix64,
    pub(crate) clock: Rc<VirtualClock>,
    /// The node's shape, which a boot after a cut takes again.
    scenario: DurableScenario,
    disk: SimDisk,
    observer: TraceObserver,
    pub(crate) step_ns_max: u64,
    pub(crate) conns: Vec<MiniClient>,
    pub(crate) shadow: Shadow,
    pub(crate) keys: Vec<Key>,
    pub(crate) writers: Vec<Writer>,
    next_stamp: u64,
    pub(crate) steps: u64,
    pub(crate) violations: Violations,
    pub(crate) tally: Tally,
    /// Set once the life's hang bound is crossed: every wait ends.
    pub(crate) stalled: bool,
    /// The fetch race's flip writers, one a cell, sending each step.
    pub(crate) flips: Vec<FlipWriter>,
    /// The large document each open fetch-race statement ranges over, by its
    /// reader's connection: the flip writers' targets.
    pub(crate) flip_targets: BTreeMap<usize, usize>,
    /// Values of `p` no small document takes: the large documents' and a
    /// spare, so a fetch-race range holds its large document first.
    pub(crate) reserved_p: Vec<i64>,
    /// The scenario namespace's live incarnation, whose shadow a write's
    /// reply reads.
    pub(crate) shadow_ns: Option<NsId>,
    /// The apply trace folded step by step: the determinism artifact.
    trace_hash: u64,
}

impl Life {
    /// A node of `cells` cells, booted and recovered, its apply feed armed.
    pub(crate) fn boot(seed: u64, cells: u16, step_ns_max: u64) -> Result<Life, String> {
        let backfill = BackfillScenario { seed, cells, docs: 0, step_ns_max };
        // A frame holds a large document whole: segments of 4 MiB, the
        // harness's most per buffer (ADR-0221 D3).
        let scenario = DurableScenario { segment_bytes: 4 << 20, ..base(&backfill) };
        let clock = Rc::new(VirtualClock::new(Nanos(1)));
        let disk = build_disk(seed, scenario.stall.as_ref());
        let observer = TraceObserver::default();
        let node = boot(&scenario, PathBuf::from(DIR), &disk, &clock, &observer)
            .map_err(|err| format!("boot failed: {err}"))?;
        observer.arm_feed();
        let mut life = Life {
            seed,
            cells,
            node,
            rng: SplitMix64::new(seed ^ 0x0051_D570),
            clock,
            scenario,
            disk,
            observer,
            step_ns_max,
            conns: Vec::new(),
            shadow: Shadow::new(usize::from(cells)),
            keys: Vec::new(),
            writers: Vec::new(),
            next_stamp: 1,
            steps: 0,
            violations: Violations::new(),
            tally: Tally::default(),
            stalled: false,
            shadow_ns: None,
            flips: Vec::new(),
            flip_targets: BTreeMap::new(),
            reserved_p: Vec::new(),
            trace_hash: seed,
        };
        life.wait("boot", WAIT_STEPS_MAX, |life| life.node.ready());
        if life.stalled { Err("boot: the node never recovered".into()) } else { Ok(life) }
    }

    /// One scheduler step: the writers send, the node steps, the feed reaches
    /// the shadow, the writers read their replies. False once the life's hang
    /// bound is crossed.
    ///
    /// A flip writer's merge is sent before the step and timed by the feed:
    /// its event lands in the step it was sent before, or it is late.
    pub(crate) fn step(&mut self) -> bool {
        self.step_watched(None)
    }

    /// [`step`](Self::step) under `watch`, which reads what the step left. An
    /// error is the step's violation, unless a strike the watch armed stopped
    /// the catalog's writer: the writer runs no more, and the cells may.
    pub(crate) fn step_watched(&mut self, watch: Option<&mut ambient::Watch>) -> bool {
        if self.stalled {
            return false;
        }
        if self.steps >= LIFE_STEPS_MAX {
            self.stalled = true;
            self.violations
                .push_named("ql-stall", format!("the life passed {LIFE_STEPS_MAX} steps"));
            return false;
        }
        self.writers_send();
        self.flips_send();
        self.steps += 1;
        let (rng, clock, disk) = (&mut self.rng, &self.clock, &self.disk);
        let stepped = self.node.step(rng, clock, disk, self.step_ns_max);
        let stopped = watch.is_some_and(|watch| {
            watch.after_step((self.steps, stepped.is_err()), &self.node, &mut self.violations)
        });
        if let Err(err) = stepped {
            if !stopped {
                self.stalled = true;
                self.violations.push(Clause::here(), format!("step failed: {err}"));
                return false;
            }
            self.node.hold_inbox = true;
        }
        for applied in self.observer.take_applied() {
            if let Some(Write::Version(stamp)) = self.shadow.apply(&applied) {
                self.flip_applied(stamp);
            }
        }
        self.trace_hash = self.observer.fold_trace(self.trace_hash);
        self.writers_read();
        self.flips_read();
        true
    }

    /// Steps until `done`, at most `bound` steps: past it, `ql-stall`.
    pub(crate) fn wait(&mut self, what: &str, bound: u64, done: impl Fn(&Life) -> bool) -> bool {
        self.until(what, bound, |life| done(life).then_some(())).is_some()
    }

    /// Polls, then steps, until `poll` yields, at most `bound` steps. Past the
    /// bound `ql-stall` is pushed and the life stalls, so `None` always
    /// carries its stall: no caller reads a hang as a value (ADR-0200 D7, a
    /// bound that ends a hang).
    pub(crate) fn until<T>(
        &mut self,
        what: impl std::fmt::Display,
        bound: u64,
        mut poll: impl FnMut(&mut Life) -> Option<T>,
    ) -> Option<T> {
        for _ in 0..bound {
            if let Some(value) = poll(self) {
                return Some(value);
            }
            if !self.step() {
                return None;
            }
        }
        if !self.stalled {
            self.violations.push_named("ql-stall", format!("{what}: past {bound} steps"));
            self.stalled = true;
        }
        None
    }

    pub(crate) fn mark(&self) -> Mark {
        self.shadow.mark(self.clock.now())
    }

    /// The clock's millisecond.
    pub(crate) fn now_ms(&self) -> u64 {
        self.clock.now().0 / 1_000_000
    }

    pub(crate) fn connect(&mut self, cell: usize) -> usize {
        self.conns.push(MiniClient::connect(&mut self.node, cell));
        self.conns.len() - 1
    }

    /// A connection to `cell` using namespace `ns`: a writer's.
    pub(crate) fn connect_ns(&mut self, cell: usize, ns: &str) -> usize {
        let conn = self.connect(cell);
        self.expect(conn, &[b"INF.NS", b"USE", ns.as_bytes()], b"+OK\r\n");
        conn
    }

    /// Sends `argv` on `conn` without awaiting it; the bracket's start.
    pub(crate) fn send(&mut self, conn: usize, argv: &[Vec<u8>]) -> Mark {
        let argv: Vec<&[u8]> = argv.iter().map(Vec::as_slice).collect();
        self.conns[conn].send(&mut self.node, &argv);
        self.mark()
    }

    pub(crate) fn recv(&mut self, conn: usize) -> Option<Vec<u8>> {
        self.conns[conn].recv(&mut self.node)
    }

    /// One command and its reply, stepping the node until it arrives; `None`
    /// past a wait's bound, its `ql-stall` pushed.
    pub(crate) fn call(&mut self, conn: usize, argv: &[&[u8]]) -> Option<Vec<u8>> {
        self.conns[conn].send(&mut self.node, argv);
        self.await_reply(conn)
    }

    /// A call whose reply must be `want`, else `ql-premise`; false past a
    /// wait's bound too, its `ql-stall` pushed.
    pub(crate) fn expect(&mut self, conn: usize, argv: &[&[u8]], want: &[u8]) -> bool {
        let Some(reply) = self.call(conn, argv) else { return false };
        if reply != want {
            let (got, cmd) = (String::from_utf8_lossy(&reply), String::from_utf8_lossy(argv[0]));
            self.violations.push_named("ql-premise", format!("{cmd} answered {got:?}"));
            return false;
        }
        true
    }

    /// The live incarnation of namespace `name`, as cell 0's catalog names it.
    pub(crate) fn ns_id(&self, name: &str) -> Option<NsId> {
        self.node.plane(0).keyspace().ns_get(name.as_bytes()).map(|spec| spec.id)
    }

    /// A version of `pk` with `fields`: the command that writes it whole, its
    /// stamp registered. The whole write seeds the pad: `fields.seed` becomes
    /// its stamp.
    pub(crate) fn version(&mut self, pk: &[u8], fields: &mut Fields) -> Vec<Vec<u8>> {
        let stamp = self.next_stamp;
        self.next_stamp += 1;
        fields.seed = stamp;
        self.shadow.register(stamp, pk, *fields);
        let document = statement::document(stamp, fields);
        let argv = vec![b"JSON.SET".to_vec(), pk.to_vec(), b"$".to_vec(), document];
        self.shadow.expect(&argv, Write::Version(stamp));
        argv
    }

    /// A version of `pk` written by a `JSON.MERGE` of `fields`' `t` and the
    /// next stamp at `$`: its stamp and the command. `fields` are the base's,
    /// `t` as the merge writes it; the rest, the pad's seed among them, are
    /// kept, so the shadow generates the merged text from them (P1.1).
    pub(crate) fn merge(&mut self, pk: &[u8], fields: Fields) -> (u64, Vec<Vec<u8>>) {
        let stamp = self.next_stamp;
        self.next_stamp += 1;
        self.shadow.register(stamp, pk, fields);
        let patch = statement::merge_patch(stamp, &fields);
        let argv = vec![b"JSON.MERGE".to_vec(), pk.to_vec(), b"$".to_vec(), patch];
        self.shadow.expect(&argv, Write::Version(stamp));
        (stamp, argv)
    }

    /// A `DEL` of `pk`, its write expected.
    pub(crate) fn delete(&mut self, pk: &[u8]) -> Vec<Vec<u8>> {
        let argv = vec![b"DEL".to_vec(), pk.to_vec()];
        self.shadow.expect(&argv, Write::Delete);
        argv
    }

    /// A `PEXPIRE` of `pk` by `ms`, or a `PEXPIREAT` at `ms` when `at`, its
    /// write expected.
    pub(crate) fn expire(&mut self, pk: &[u8], ms: u64, at: bool) -> Vec<Vec<u8>> {
        let (verb, write) = if at {
            (b"PEXPIREAT".to_vec(), Write::ExpireAt(ms))
        } else {
            (b"PEXPIRE".to_vec(), Write::ExpireIn(ms))
        };
        let argv = vec![verb, pk.to_vec(), ms.to_string().into_bytes()];
        self.shadow.expect(&argv, write);
        argv
    }

    pub(crate) fn draw(&mut self, below: u64) -> u64 {
        self.rng.next_u64() % below.max(1)
    }

    /// Fields drawn for a small document: `p` in `[0, 1000)` outside the
    /// reserved values, `t` one of four, a pad of 16 to 200 bytes. The seed is
    /// its whole write's.
    pub(crate) fn small_fields(&mut self) -> Fields {
        let n = self.draw(1_000 - self.reserved_p.len() as u64) as i64;
        let p = unreserved(&self.reserved_p, n);
        let t = b"abcd"[self.draw(4) as usize];
        Fields { p, t, pad: 16 + self.draw(185) as u32, seed: 0 }
    }

    /// Writes every key of the life whole, through one connection a cell,
    /// pipelined a few deep: the corpus.
    pub(crate) fn corpus(&mut self, ns: &str) -> bool {
        let conns: Vec<usize> = (0..usize::from(self.cells)).map(|c| self.connect(c)).collect();
        for &conn in &conns {
            if !self.expect(conn, &[b"INF.NS", b"USE", ns.as_bytes()], b"+OK\r\n") {
                return false;
            }
        }
        let indexes: Vec<usize> = (0..self.keys.len()).collect();
        for chunk in indexes.chunks(conns.len() * 8) {
            let mut owed = Vec::new();
            for (n, &index) in chunk.iter().enumerate() {
                let conn = conns[n % conns.len()];
                let (pk, mut fields) = (self.keys[index].pk.clone(), self.keys[index].fields);
                let argv = self.version(&pk, &mut fields);
                self.keys[index].fields = fields;
                self.send(conn, &argv);
                owed.push((conn, index));
            }
            for (conn, index) in owed {
                let Some(reply) = self.await_reply(conn) else { return false };
                if reply != b"+OK\r\n" {
                    let text =
                        format!("corpus write answered {:?}", String::from_utf8_lossy(&reply));
                    self.violations.push_named("ql-premise", text);
                    return false;
                }
                self.keys[index].state = KeyState::Live;
            }
        }
        true
    }

    /// Steps until `conn`'s next reply arrives, at most a wait's bound; `None`
    /// past it, its `ql-stall` pushed.
    pub(crate) fn await_reply(&mut self, conn: usize) -> Option<Vec<u8>> {
        self.until(format_args!("a reply on connection {conn}"), WAIT_STEPS_MAX, |life| {
            life.recv(conn)
        })
    }
}

impl Life {
    /// Each idle writer whose think time is spent sends its next command.
    fn writers_send(&mut self) {
        for w in 0..self.writers.len() {
            let writer = &mut self.writers[w];
            if writer.inflight.is_some() || writer.remaining == 0 {
                continue;
            }
            if writer.think > 0 {
                writer.think -= 1;
                continue;
            }
            let (kind, conn) = (writer.kind, writer.conn);
            let Some((index, argv)) = self.writer_command(kind) else { continue };
            let before = self.keys[index].state;
            self.keys[index].state = KeyState::Busy;
            let writer = &mut self.writers[w];
            writer.remaining -= 1;
            writer.inflight = Some((index, before));
            let argv: Vec<&[u8]> = argv.iter().map(Vec::as_slice).collect();
            self.conns[conn].send(&mut self.node, &argv);
        }
    }

    /// A writer of `kind`'s next command and the key it writes.
    fn writer_command(&mut self, kind: WriterKind) -> Option<(usize, Vec<Vec<u8>>)> {
        let now_ms = self.now_ms();
        let draw = self.draw(100);
        let (class, want, verb): Choice = match (kind, draw) {
            (WriterKind::Storm, 85..) => (KeyClass::Ttl, |s, _| s == KeyState::Live, Verb::Expire),
            (WriterKind::Storm, 70..) => {
                (KeyClass::Regular, |s, _| s == KeyState::Live, Verb::Delete)
            }
            (WriterKind::Storm, 55..) => (KeyClass::Regular, ready_to_create, Verb::Create),
            (WriterKind::Storm, _) => {
                (KeyClass::Regular, |s, _| s == KeyState::Live, Verb::Overwrite)
            }
            (WriterKind::Churn, 80..) => {
                (KeyClass::Regular, |s, _| s == KeyState::Live, Verb::Delete)
            }
            (WriterKind::Churn, 60..) => (KeyClass::Regular, ready_to_create, Verb::Create),
            (WriterKind::Churn, _) => {
                (KeyClass::Regular, |s, _| s == KeyState::Live, Verb::Overwrite)
            }
        };
        // A create also re-creates a TTL key whose deadline has passed.
        let classes: &[KeyClass] =
            if verb == Verb::Create { &[class, KeyClass::Ttl] } else { &[class] };
        let index = self.pick(classes, |state| want(state, now_ms))?;
        let pk = self.keys[index].pk.clone();
        let argv = match verb {
            Verb::Delete => self.delete(&pk),
            Verb::Expire => {
                let ms = 10 + self.draw(391);
                self.expire(&pk, ms, false)
            }
            Verb::Create | Verb::Overwrite => {
                let mut fields = self.small_fields();
                let argv = self.version(&pk, &mut fields);
                self.keys[index].fields = fields;
                argv
            }
        };
        Some((index, argv))
    }

    /// A key of one of `classes` whose state `eligible` accepts, drawn: a
    /// random start, then the next eligible.
    pub(crate) fn pick(
        &mut self,
        classes: &[KeyClass],
        eligible: impl Fn(KeyState) -> bool,
    ) -> Option<usize> {
        let n = self.keys.len();
        let start = self.draw(n as u64) as usize;
        (0..n)
            .map(|i| (start + i) % n)
            .find(|&i| classes.contains(&self.keys[i].class) && eligible(self.keys[i].state))
    }

    /// Each writer's reply, read: its key's state as the reply says.
    fn writers_read(&mut self) {
        for w in 0..self.writers.len() {
            let Some((index, before)) = self.writers[w].inflight else { continue };
            let Some(reply) = self.recv(self.writers[w].conn) else { continue };
            let writer = &mut self.writers[w];
            writer.inflight = None;
            writer.think = if writer.think_max == 0 {
                0
            } else {
                self.rng.next_u64() as u32 % (writer.think_max + 1)
            };
            self.keys[index].state = self.state_after(index, before, &reply);
        }
    }

    /// Each flip writer's coins, before a step: a fair coin for each large
    /// document of its cell that an open fetch-race statement ranges over;
    /// on heads one merge, its `t` turned (`a` and `z`) under the next stamp,
    /// pipelined. A key's cell is the one its events name.
    fn flips_send(&mut self) {
        let Some(ns) = self.shadow_ns else { return };
        if self.flips.is_empty() {
            return;
        }
        let targets: BTreeSet<usize> = self.flip_targets.values().copied().collect();
        let sent_step = self.steps + 1;
        for f in 0..self.flips.len() {
            let conn = self.flips[f].conn;
            let cell = self.conns[conn].cell();
            for &index in &targets {
                let owner = self.shadow.history(ns, &self.keys[index].pk).map(|h| h.cell);
                if owner != Some(cell) || self.draw(2) == 0 {
                    continue;
                }
                let mut fields = self.keys[index].fields;
                fields.t = if fields.t == b'a' { b'z' } else { b'a' };
                self.keys[index].fields = fields;
                let pk = self.keys[index].pk.clone();
                let (stamp, argv) = self.merge(&pk, fields);
                let argv: Vec<&[u8]> = argv.iter().map(Vec::as_slice).collect();
                self.conns[conn].send(&mut self.node, &argv);
                self.flips[f].owed.push(Flip { stamp, sent_step, applied_step: None });
            }
        }
    }

    /// The step whose feed held a flip's event, if `stamp` is a flip's.
    fn flip_applied(&mut self, stamp: u64) {
        let steps = self.steps;
        let mut owed = self.flips.iter_mut().flat_map(|f| f.owed.iter_mut());
        if let Some(flip) = owed.find(|flip| flip.stamp == stamp) {
            flip.applied_step = Some(steps);
        }
    }

    /// Each flip writer's replies, in order: a merge answered `+OK` whose
    /// event was not in the feed of the step it was sent before is late.
    fn flips_read(&mut self) {
        for f in 0..self.flips.len() {
            while let Some(reply) = self.recv(self.flips[f].conn) {
                assert!(!self.flips[f].owed.is_empty(), "harness: a flip reply with none owed");
                let flip = self.flips[f].owed.remove(0);
                if reply != b"+OK\r\n" {
                    continue;
                }
                self.tally.merges += 1;
                if flip.applied_step != Some(flip.sent_step) {
                    self.tally.merges_late += 1;
                }
            }
        }
    }

    /// A key's state after a writer's reply: the shadow names its deadline.
    pub(crate) fn state_after(&mut self, index: usize, before: KeyState, reply: &[u8]) -> KeyState {
        match reply {
            b"+OK\r\n" => KeyState::Live,
            b":1\r\n" | b":0\r\n" => {
                let pk = &self.keys[index].pk;
                let ns = self.shadow_ns;
                let history = ns.and_then(|ns| self.shadow.history(ns, pk));
                match history.and_then(|h| h.segments.last()) {
                    Some(s) if s.version.is_none() => KeyState::Absent,
                    Some(s) => s.deadline_ms.map_or(KeyState::Live, KeyState::Expiring),
                    None => KeyState::Absent,
                }
            }
            _ => {
                self.tally.writes_refused += 1;
                before
            }
        }
    }

    /// Declares `ns` and its index `by_p` over `$.p` (`i64`), writes the corpus
    /// before the index, and waits until a statement pages: the life's setup.
    pub(crate) fn setup(&mut self, ns: &'static str) -> Option<NsId> {
        self.setup_at(ns, "everysec")
    }

    /// [`setup`](Self::setup) with the namespace's `FSYNC` at `fsync`.
    pub(crate) fn setup_at(&mut self, ns: &'static str, fsync: &str) -> Option<NsId> {
        let admin = self.connect(0);
        let create: [&[u8]; 7] =
            [b"INF.NS", b"CREATE", ns.as_bytes(), b"MODE", b"durable", b"FSYNC", fsync.as_bytes()];
        if !self.expect(admin, &create, b"+OK\r\n") || !self.corpus(ns) {
            return None;
        }
        let id = self.ns_id(ns)?;
        self.shadow_ns = Some(id);
        if !self.premise(admin, ns) {
            return None;
        }
        let index: [&[u8]; 9] = [
            b"INF.IDX",
            b"CREATE",
            b"by_p",
            b"ON",
            ns.as_bytes(),
            b"PATH",
            b"$.p",
            b"TYPE",
            b"i64",
        ];
        if !self.expect(admin, &index, b"+OK\r\n") {
            return None;
        }
        self.serving(admin, ns, &[lines::Class::Rebuilding]).then_some(id)
    }

    /// `JSON.GET` of a key the corpus wrote answers the harness's own bytes,
    /// else nothing is judged.
    fn premise(&mut self, conn: usize, ns: &str) -> bool {
        let Some(key) = self.keys.first().cloned() else { return false };
        let used = self.expect(conn, &[b"INF.NS", b"USE", ns.as_bytes()], b"+OK\r\n");
        let Some(reply) = self.call(conn, &[b"JSON.GET", &key.pk]) else { return false };
        let history = self.shadow_ns.and_then(|ns| self.shadow.history(ns, &key.pk));
        let stamp = history.and_then(|h| h.segments.last()).and_then(|s| s.version);
        let want = stamp.map(|stamp| {
            let text = statement::document(stamp, &key.fields);
            let mut frame = format!("${}\r\n", text.len()).into_bytes();
            frame.extend_from_slice(&text);
            frame.extend_from_slice(b"\r\n");
            frame
        });
        if !used || want.as_deref() != Some(reply.as_slice()) {
            let got = String::from_utf8_lossy(&reply[..reply.len().min(120)]).into_owned();
            self.violations
                .push_named("ql-premise", format!("JSON.GET of the corpus answered {got:?}"));
            return false;
        }
        true
    }

    /// A fresh statement over `ns` on `conn`, sent until it answers a page,
    /// each line in `classes`' set: whether the index serves.
    pub(crate) fn serving(
        &mut self,
        conn: usize,
        ns: &'static str,
        classes: &[lines::Class],
    ) -> bool {
        let text = format!("SELECT COUNT(*) FROM {ns}.by_p WHERE p >= 0 AND p < 1");
        let start = self.steps;
        while self.steps - start < WAIT_STEPS_MAX {
            let Some(reply) = self.call(conn, &[b"INF.QL", text.as_bytes()]) else {
                return false;
            };
            if Page::parse(&reply).is_some() {
                return true;
            }
            let line = lines::line_of(&reply, ns, "by_p");
            if !line.is_some_and(|line| lines::allowed(classes, false, line)) {
                let got = String::from_utf8_lossy(&reply[..reply.len().min(160)]).into_owned();
                self.violations.push_named("ql-line", format!("the readiness wait: {got:?}"));
                return false;
            }
        }
        self.violations.push_named("ql-stall", "the readiness wait".to_owned());
        self.stalled = true;
        false
    }

    /// The report: the engagement shortfalls of `engagement`'s rows (each
    /// `(clause, count!(…), bound)`), read only from a life with no
    /// violation. A shortfall's line names its count's own token before a
    /// colon, so a canary row requires that one count's line, even where a
    /// green life prints the clause's name (`ql-ddl` in `m45-ql-ddl`).
    pub(crate) fn finish(mut self, engagement: &[Engagement]) -> QlReport {
        self.tally.writes_refused += self.shadow.refused;
        for anomaly in std::mem::take(&mut self.shadow.anomalies) {
            self.violations.push_named("ql-premise", anomaly);
        }
        let shortfalls =
            if self.violations.is_empty() { shortfalls(engagement) } else { BTreeMap::new() };
        let trace_hash = self.observer.fold_trace(self.trace_hash);
        let (observer, steps) = (self.observer.clone(), self.steps);
        let Life { seed, cells, mut violations, tally, node, .. } = self;
        drop(node);
        // Every node's own verdict, its cells' census and its nets', is the
        // life's too.
        let sealed = observer.seal();
        violations.extend(sealed.census.violations);
        QlReport {
            seed,
            cells,
            violations,
            shortfalls,
            tally,
            scheduler_steps: steps,
            trace_hash,
            state_hash: sealed.state_hash,
        }
    }
}

/// A writer's draw: the class of key it writes, which of their states it
/// may write, and its verb.
type Choice = (KeyClass, fn(KeyState, u64) -> bool, Verb);

/// What a writer does to the key it draws.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verb {
    Overwrite,
    Create,
    Delete,
    Expire,
}

/// The `n`-th value (from 0) that `reserved`, sorted, does not hold: a draw
/// over the first `1000 - reserved.len()` values maps onto `[0, 1000)` less
/// the reserved, each as likely.
fn unreserved(reserved: &[i64], n: i64) -> i64 {
    debug_assert!(reserved.is_sorted());
    reserved.iter().fold(n, |p, &value| if p >= value { p + 1 } else { p })
}

fn ready_to_create(state: KeyState, now_ms: u64) -> bool {
    match state {
        KeyState::Absent => true,
        KeyState::Expiring(deadline) => deadline < now_ms,
        KeyState::Live | KeyState::Busy => false,
    }
}

/// A single life's report: its shortfalls are its violations, each keyed by
/// its count's token, so every count's line is printed.
#[must_use]
pub fn single(mut report: QlReport) -> QlReport {
    for shortfall in std::mem::take(&mut report.shortfalls).into_values().flatten() {
        report.violations.push(Clause::named(shortfall.count), shortfall.line);
    }
    report
}

/// The scenarios' names, as the registry and the CLI name them.
pub const SCENARIO_NAMES: [&str; 4] = ["m45-ql-storm", "m45-ql-ddl", "m45-ql-ttl", "m45-ambient"];

/// The sweep's cell counts, drawn by seed: 2, 4 or 8.
const SWEEP_CELLS: [u16; 3] = [2, 4, 8];

/// One life of the scenario `name` at `cells` cells (its smoke shape's
/// otherwise); `None` for another name.
#[must_use]
pub fn run_named(name: &str, seed: u64, cells: Option<u16>) -> Option<QlReport> {
    Some(match name {
        "m45-ql-storm" => {
            let shape = StormScenario::m45_ql_storm(seed);
            storm::run(&StormScenario { cells: cells.unwrap_or(shape.cells), ..shape })
        }
        "m45-ql-ddl" => {
            let shape = QlDdlScenario::m45_ql_ddl(seed);
            ddl::run(&QlDdlScenario { cells: cells.unwrap_or(shape.cells), ..shape })
        }
        "m45-ql-ttl" => {
            let shape = QlTtlScenario::m45_ql_ttl(seed);
            ttl::run(&QlTtlScenario { cells: cells.unwrap_or(shape.cells), ..shape })
        }
        _ => return None,
    })
}

/// The CLI's arm for the `INF.QL` scenarios: a single life, its shortfalls its
/// violations, or a sweep whose lives draw their cells by seed and whose
/// shard judges engagement by its count (`QlFold`). `None` for another name.
#[must_use]
pub fn run_cli(
    name: &str,
    seed: u64,
    verify: crate::driver::Verify,
    sweep: Option<&crate::driver::Sweep>,
    cells: Option<u16>,
) -> Option<crate::driver::Exit> {
    if name == "m45-ambient" {
        return Some(ambient::run_cli(seed, verify, sweep, cells));
    }
    let name: &'static str = SCENARIO_NAMES.iter().find(|n| **n == name)?;
    if let Some(sweep) = sweep {
        let run_one = |seed: u64| {
            let cells = SWEEP_CELLS[(seed % 3) as usize];
            run_named(name, seed, Some(cells)).expect("a ql scenario")
        };
        let fold = QlFold::default();
        return Some(crate::driver::run_sweep(name, sweep, fold, run_one));
    }
    let run_one = |seed: u64| single(run_named(name, seed, cells).expect("a ql scenario"));
    Some(crate::driver::run_single(seed, verify, run_one, |report| {
        let t = &report.tally;
        println!(
            "inf-sim: scenario {name} seed {seed:#x}: {} cells, {} pages, {} items (resolution \
             {} exact, {} two, {} more; {} contested), {} lines, {} fetched stubs, {} straddles, \
             {} merges ({} late), {} drained across pages, {} .SCAN drained, cursor writes {} \
             DEL {} moved, rounds {} moved {} mid {} re-issued, crossings {} reaped, {} probes \
             inside, {} pages across, {} writes refused, {} steps (phases {:?}), hash {:#018x}",
            report.cells,
            t.pages,
            t.items,
            t.exact,
            t.two,
            t.more,
            t.contested,
            t.lines,
            t.fetched_stubs,
            t.straddles,
            t.merges,
            t.merges_late,
            t.multi_page_drained,
            t.scans_drained,
            t.cursor_deletes,
            t.cursor_moves,
            t.rounds_moved,
            t.mid_overlapped,
            t.reissued_drained,
            t.crossings_reaped,
            t.probes_inside,
            t.pages_across,
            t.writes_refused,
            report.scheduler_steps,
            t.phase_steps,
            report.trace_hash
        );
        Ok(())
    }))
}

/// A sweep shard of one scenario: each seed's shortfalls printed, the
/// shard's count judged (a shard where more than one seed fell short of one
/// clause is red, ADR-0119 D3's scope), and the most steps a life took at
/// each cell count, the run-time references read against the smoke lives.
#[derive(Default)]
pub struct QlFold {
    seeds: u64,
    /// Per clause, the seeds that fell short of it: a seed once a clause,
    /// however many of the clause's counts it missed.
    short: BTreeMap<&'static str, u64>,
    steps_max: [u64; 3],
    items: u64,
}

impl crate::driver::Fold for QlFold {
    type Report = QlReport;

    fn absorb(&mut self, report: &QlReport) {
        self.seeds += 1;
        self.items += report.tally.items;
        for (&clause, shortfalls) in &report.shortfalls {
            for shortfall in shortfalls {
                eprintln!("inf-sim: seed {:#x} short: {}", report.seed, shortfall.line);
            }
            *self.short.entry(clause).or_default() += 1;
        }
        if let Some(slot) = SWEEP_CELLS.iter().position(|&c| c == report.cells) {
            self.steps_max[slot] = self.steps_max[slot].max(report.scheduler_steps);
        }
    }

    fn coverage(&self) -> String {
        let [two, four, eight] = self.steps_max;
        format!(
            "{} seeds, {} items judged, short seeds by clause {:?}, most steps a life at 2/4/8 \
             cells {two}/{four}/{eight}",
            self.seeds, self.items, self.short
        )
    }

    fn manifest_tail(&self) -> String {
        let [two, four, eight] = self.steps_max;
        let short: u64 = self.short.values().sum();
        format!(
            "items={} short_seeds={short} steps_max_c2={two} steps_max_c4={four} \
             steps_max_c8={eight}",
            self.items
        )
    }

    fn shard_end_clauses(&self) -> Vec<String> {
        let over = self.short.iter().filter(|(_, seeds)| **seeds > 1);
        over.map(|(clause, seeds)| {
            format!("VACUOUS {clause}: {seeds} seeds of {} short", self.seeds)
        })
        .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::{Bound, QlFold, QlReport, shortfalls, unreserved};
    use crate::driver::Fold;

    /// A seed short of two counts of one clause (`ql-pages`: cursor moves and
    /// cursor writes, a correlated pair) is one seed short of the clause: one
    /// such seed leaves the shard green, a second makes it red. A count's line
    /// names its token before the colon.
    #[test]
    fn a_seed_short_of_two_counts_of_one_clause_counts_once() {
        let engagement = [
            ("ql-pages", ("cursor_moves", 3), Bound::Least(4)),
            ("ql-pages", ("cursor_writes", 15), Bound::Least(16)),
            ("ql-pages", ("merges_late", 0), Bound::Ceiling(0)),
        ];
        let short = shortfalls(&engagement);
        assert_eq!(short.len(), 1);
        let lines: Vec<&str> = short["ql-pages"].iter().map(|s| s.line.as_str()).collect();
        assert_eq!(
            lines,
            [
                "VACUOUS ql-pages: cursor_moves: 3, under 4",
                "VACUOUS ql-pages: cursor_writes: 15, under 16"
            ]
        );
        let mut fold = QlFold::default();
        fold.absorb(&QlReport {
            seed: 1,
            shortfalls: shortfalls(&engagement),
            ..QlReport::default()
        });
        assert!(fold.shard_end_clauses().is_empty(), "one seed short is not the shard's red");
        fold.absorb(&QlReport {
            seed: 2,
            shortfalls: shortfalls(&engagement),
            ..QlReport::default()
        });
        assert_eq!(fold.shard_end_clauses(), ["VACUOUS ql-pages: 2 seeds of 2 short"]);
    }

    /// Every draw maps to one value of `[0, 1000)` that is not reserved, and
    /// every such value is some draw's: the ends and each reserved value's
    /// neighbours included.
    #[test]
    fn a_draw_over_the_unreserved_values_takes_each_once() {
        let reserved: Vec<i64> = (1..=9).map(|i| i * 100).collect();
        let taken: Vec<i64> = (0..1_000 - 9).map(|n| unreserved(&reserved, n)).collect();
        let free: Vec<i64> = (0..1_000).filter(|p| !reserved.contains(p)).collect();
        assert_eq!(taken, free);
        assert_eq!((taken[99], taken[100]), (99, 101));
        assert_eq!(taken.last(), Some(&999));
        assert_eq!(unreserved(&[], 500), 500);
    }
}
