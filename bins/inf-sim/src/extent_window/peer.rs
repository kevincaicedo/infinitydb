//! The peer legs of `m4-extent-window` (ADR-0255 D1 to D3): what a cell's
//! apply pump holds while the device holds an extent. Two cells over the
//! shipped mesh; every key is cell 0's and every connection cell 1's, so each
//! command crosses the fabric and stands on cell 0's one pump of cell 1.
//!
//! The keys of the tiered `always` namespace hold blobs before the run
//! judges anything, so every write overwrites an extent. Then the device
//! withholds every extent's barrier and every read of one, for ever, and a
//! victim, a connection of the same cell in an `everysec` namespace with no
//! blob, sends one 17-byte `SET` after another. No order ties it to the
//! writers, so each is answered within three turns of its arrival
//! (`peer-victim-held`). The same `SET`s, sent before any
//! blob write is out, are the control: they meet the bound with nothing to
//! wait for (`peer-control-late`).
//!
//! - **peer**: 48 writers, one overwrite each in flight, three windows'
//!   worth; one `GET` and one small `SET` of a key that holds a blob, of
//!   which the first needs the extent's bytes and the second does not; and one
//!   `GET` more than the owner has lane tasks, each of a blob, so every task
//!   holds one extent open and the last read waits for a task.
//! - **peer-credits**: more blob writes than the pair has credits, by a `SET`
//!   of each of 1,100 connections, then by pipelines of `SETRANGE`, whose size
//!   only the owner knows: whatever the owner queues, its origin must still
//!   hold a credit for the victim.
//!
//! The verdict reads the wire and the disk's own state, never the window's
//! counts. Engagement (`peer-unengaged`): when the victim sends, the disk has
//! an extent file open and more writes are owed than one window holds; on the
//! credits leg, more than were sent, so the origin holds some back. At the
//! end the holds lift and every reply is read, so nothing is left behind.

use super::*;
use crate::driver::Clause;
use inf_foundation::CellId;
use inf_store::SlotRouter;

/// The cell that owns every key, and the one every client is on.
const OWNER: u16 = 0;
const ORIGIN: usize = 1;
pub(super) const CELLS: u16 = 2;
/// The victim's namespace: durable `everysec`, so its reply waits for no
/// frame.
const VICTIM_NS: &[u8] = b"vs";
/// The victim's value.
const VICTIM_VALUE: &[u8] = b"17-byte-value-xyz";
/// The victim's writes a judgement, one after another.
const VICTIM_WRITES: usize = 8;
/// A victim's steps from its send to its reply: the one it arrives in, and
/// three turns more, to run at the owner, to come back and to be read by its
/// client. The control reads all four where the origin's turn falls after the
/// owner's.
const VICTIM_STEPS_MAX: u64 = 4;
/// Steps after which an unanswered victim ends its judgement.
const VICTIM_STEPS_GIVE_UP: u64 = 64;
/// Steps in a row that neither send nor free a credit of the pair, after which
/// the writers' burst has arrived, crossed and met the withheld device.
const SETTLE_STEPS: u64 = 16;
/// The writers of the `peer` leg: three windows' worth.
const PEER_WRITERS: usize = 3 * WINDOW_ENTRIES;
/// The connections of the credits leg, one blob `SET` each: a connection's
/// value spans its receives, so its pump sends one and waits for the reply.
const CREDIT_WRITERS: usize = 1_100;
/// Those that pipeline `SETRANGE`, under the lanes an origin may have, and the
/// commands of each, which one receive holds, so its pump sends them all.
const CREDIT_PIPELINES: usize = 80;
const CREDIT_DEPTH: usize = 16;
const _: () = {
    let credits = inf_server::limits::FABRIC_CREDITS_PER_PEER as usize;
    assert!(CREDIT_WRITERS > credits);
    assert!(CREDIT_PIPELINES * CREDIT_DEPTH > credits);
};

/// One client of cell 1 and the replies it is owed.
struct Client {
    fd: std::os::fd::RawFd,
    rx: Vec<u8>,
    owed: usize,
    /// Every reply it has read, in order.
    replies: Vec<Vec<u8>>,
}

impl Client {
    fn connect(node: &mut Node, ns: &[u8]) -> Client {
        let fd = node.nets[ORIGIN].borrow_mut().connect();
        let mut client = Client { fd, rx: Vec::new(), owed: 0, replies: Vec::new() };
        client.send(node, &[b"INF.NS", b"USE", ns]);
        client
    }

    fn send(&mut self, node: &mut Node, argv: &[&[u8]]) {
        node.nets[ORIGIN].borrow_mut().client_send(self.fd, &encode(argv));
        self.owed += 1;
    }

    fn read(&mut self, node: &mut Node) -> bool {
        let bytes = node.nets[ORIGIN].borrow_mut().client_recv(self.fd);
        self.rx.extend_from_slice(&bytes);
        while let Some(n) = reply_len(&self.rx) {
            self.replies.push(self.rx.drain(..n).collect());
            self.owed -= 1;
        }
        !bytes.is_empty()
    }
}

/// The `i`th key of `stem` that [`OWNER`] holds.
fn owned_key(stem: &str, i: usize) -> Vec<u8> {
    let router = SlotRouter::new_contiguous(CELLS);
    let mut names = (0u32..).map(|n| format!("{stem}:{i}:{n}").into_bytes());
    let owned = |name: &Vec<u8>| router.cell_of(SlotRouter::slot_of(name)) == CellId(OWNER);
    names.find(owned).expect("one of a few names is the owner's")
}

/// A blob value of the run's `tag`: at the namespace's `BLOB-THRESHOLD`.
fn blob(tag: u8) -> Vec<u8> {
    vec![tag; VALUE_LEN]
}

/// The leg's clients: the blob writers, each with its key, and the victim.
struct Rig<'r, 'a> {
    run: &'r mut Run<'a>,
    creations: &'r mut Creations,
    report: &'r mut ExtentWindowReport,
    writers: Vec<(Client, Vec<u8>)>,
    victim: Client,
}

impl Rig<'_, '_> {
    fn step(&mut self) -> Result<bool, String> {
        self.report.scheduler_steps += 1;
        self.run.step().map_err(|err| format!("traffic phase: {err}"))?;
        self.creations.sample(self.run.disk, self.report.scheduler_steps);
        let mut moved = self.victim.read(self.run.node);
        for (writer, _) in &mut self.writers {
            moved |= writer.read(self.run.node);
        }
        Ok(moved)
    }

    /// Writes owed to the writers, by the wire.
    fn owed(&self) -> usize {
        self.writers.iter().map(|(writer, _)| writer.owed).sum()
    }

    /// Steps until every reply owed is read.
    fn drain(&mut self, what: &str) -> Result<(), String> {
        let mut idle = 0;
        while self.owed() + self.victim.owed > 0 {
            idle = if self.step()? { 0 } else { idle + 1 };
            if idle >= STALL_STEPS {
                return Err(format!("{what}: {} replies owed and nothing moves", self.owed()));
            }
        }
        Ok(())
    }

    /// The device withholds every extent's barrier and every read of one, or
    /// neither.
    fn withhold(&self, on: bool) {
        let named = on.then_some(is_extent as fn(&Path) -> bool);
        self.run.disk.hold_barriers(named);
        self.run.disk.hold_reads(named);
    }

    /// The victim's writes, one after another, each within the bound. An
    /// unanswered one ends the judgement: those behind it wait for it.
    fn judge_victim(&mut self, token: &'static str, beside: &str) -> Result<(), String> {
        for n in 0..VICTIM_WRITES {
            let (sent, key) = (self.victim.replies.len(), owned_key("v", n));
            self.victim.send(self.run.node, &[b"SET", &key, VICTIM_VALUE]);
            let mut steps = 0;
            while self.victim.replies.len() == sent && steps < VICTIM_STEPS_GIVE_UP {
                self.step()?;
                steps += 1;
            }
            self.report.victim_steps_max = self.report.victim_steps_max.max(steps);
            let answered = self.victim.replies.len() > sent;
            if answered && steps <= VICTIM_STEPS_MAX {
                self.report.victim_writes += 1;
                continue;
            }
            self.report.violations.push(
                Clause::named(token),
                format!(
                    "EXTENT WINDOW ORDER VIOLATION seed {:#x}: {token} — beside {beside}, victim \
                     write {n} of a namespace with no blob had {} after {steps} steps, over the \
                     {VICTIM_STEPS_MAX} it needs",
                    self.run.scenario.seed,
                    if answered { "its reply" } else { "no reply" },
                ),
            );
            return Ok(());
        }
        Ok(())
    }

    /// Commands the origin has sent the owner and not yet settled.
    fn sent(&self) -> usize {
        let free = self.run.node.plane(ORIGIN).pair_credits_for_sim(CellId(OWNER));
        (inf_server::limits::FABRIC_CREDITS_PER_PEER - free) as usize
    }

    /// Steps until the pair's credits stand still.
    fn settle(&mut self) -> Result<(), String> {
        let (mut sent, mut still) = (self.sent(), 0);
        for _ in 0..STALL_STEPS {
            self.step()?;
            let now = self.sent();
            still = if now == sent { still + 1 } else { 0 };
            sent = now;
            if still == SETTLE_STEPS {
                return Ok(());
            }
        }
        Err("the pair's credits never stood still".to_owned())
    }

    /// Withholds the device, sends `burst`, lets it arrive, judges the victim
    /// beside it, then lifts the hold and reads every reply.
    fn beside(&mut self, what: &str, burst: impl Fn(&mut Self)) -> Result<(), String> {
        self.withhold(true);
        burst(self);
        self.settle()?;
        let (open, owed, sent) =
            (self.run.disk.open_files_named(is_extent), self.owed(), self.sent());
        let least = match self.run.scenario.leg {
            ExtentWindowLeg::PeerCredits => sent,
            ExtentWindowLeg::Peer
            | ExtentWindowLeg::Burst
            | ExtentWindowLeg::Cap
            | ExtentWindowLeg::Cold => WINDOW_ENTRIES,
        };
        if open == 0 || owed <= least {
            self.report.violations.push(
                Clause::named("peer-unengaged"),
                format!(
                    "VACUOUS seed {:#x}: peer-unengaged — beside {what}, {open} extent file(s) \
                     open, {owed} command(s) owed and {sent} sent: not over {least}",
                    self.run.scenario.seed
                ),
            );
        }
        self.judge_victim("peer-victim-held", what)?;
        self.withhold(false);
        self.drain(what)
    }

    /// Every reply of the writers since the setup, each `ok`; counted as the
    /// blob writes acknowledged.
    fn check_replies(&mut self, ok: impl Fn(&[u8]) -> bool) {
        for (id, (writer, _)) in self.writers.iter_mut().enumerate() {
            for reply in writer.replies.drain(..) {
                self.report.sets_acked += 1;
                if !ok(&reply) {
                    let head = String::from_utf8_lossy(&reply[..reply.len().min(64)]).into_owned();
                    self.report.violations.push(
                        Clause::named("extent-reply-wrong"),
                        format!(
                            "EXTENT WINDOW REPLY VIOLATION seed {:#x}: extent-reply-wrong — peer \
                             writer {id} read {head:?}",
                            self.run.scenario.seed
                        ),
                    );
                }
            }
        }
    }
}

/// What a leg does with its clients, once every key holds a blob.
type Act = fn(&mut Rig<'_, '_>) -> Result<(), String>;

/// The leg, from its second namespace to its last reply.
pub(super) fn run(run: &mut Run<'_>, creations: &mut Creations, report: &mut ExtentWindowReport) {
    let (writers, act): (usize, Act) = match run.scenario.leg {
        ExtentWindowLeg::PeerCredits => (CREDIT_WRITERS, beside_every_credit),
        ExtentWindowLeg::Peer
        | ExtentWindowLeg::Burst
        | ExtentWindowLeg::Cap
        | ExtentWindowLeg::Cold => (PEER_WRITERS, beside_every_lane),
    };
    run_act(run, creations, report, writers, act);
}

/// `act` on a node whose clients each hold a blob; an `act` that could not go on
/// is red.
fn run_act(
    run: &mut Run<'_>,
    creations: &mut Creations,
    report: &mut ExtentWindowReport,
    writers: usize,
    act: Act,
) {
    let seed = run.scenario.seed;
    if let Err(what) = set_up(run, creations, report, writers).and_then(|mut rig| act(&mut rig)) {
        report.violations.push(
            Clause::named("peer-stopped"),
            format!("EXTENT WINDOW LIVENESS VIOLATION seed {seed:#x}: peer-stopped — {what}"),
        );
    }
}

/// The leg's clients, each key with its blob, and the victim timed alone.
fn set_up<'r, 'a>(
    run: &'r mut Run<'a>,
    creations: &'r mut Creations,
    report: &'r mut ExtentWindowReport,
    writers: usize,
) -> Result<Rig<'r, 'a>, String> {
    create_victim_namespace(run)?;
    let victim = Client::connect(run.node, VICTIM_NS);
    let writers = (0..writers)
        .map(|i| (Client::connect(run.node, NS_NAME), owned_key("b", i)))
        .collect::<Vec<_>>();
    let mut rig = Rig { run, creations, report, writers, victim };
    rig.drain("setup")?;
    // A client whose `INF.NS USE` was refused would write its keys to `db0`.
    let clients = rig.writers.iter_mut().map(|(writer, _)| writer).chain([&mut rig.victim]);
    for client in clients {
        if client.replies.drain(..).ne([b"+OK\r\n"]) {
            return Err("a client is not in its namespace".to_owned());
        }
    }
    // Every key holds a blob before the device withholds anything.
    rig.each(|writer, node, key| writer.send(node, &[b"SET", key, &blob(b'a')]));
    rig.drain("the first blobs")?;
    rig.judge_victim("peer-control-late", "no blob write in flight")?;
    Ok(rig)
}

/// [`ExtentWindowLeg::PeerCredits`]: more blob writes than the pair has credits.
fn beside_every_credit(rig: &mut Rig<'_, '_>) -> Result<(), String> {
    rig.beside("1,100 connections with a blob SET each", |rig| {
        rig.each(|writer, node, key| writer.send(node, &[b"SET", key, &blob(b'c')]));
    })?;
    rig.check_replies(|reply| reply == b"+OK\r\n");
    rig.beside("80 connections with 16 SETRANGEs of a blob each", |rig| {
        for (writer, key) in &mut rig.writers[..CREDIT_PIPELINES] {
            for _ in 0..CREDIT_DEPTH {
                writer.send(rig.run.node, &[b"SETRANGE", key, b"0", b"x"]);
            }
        }
    })?;
    rig.check_replies(|reply| reply == format!(":{VALUE_LEN}\r\n").as_bytes());
    Ok(())
}

/// [`ExtentWindowLeg::Peer`]: blob writes, then reads, on more lanes than there
/// are tasks.
fn beside_every_lane(rig: &mut Rig<'_, '_>) -> Result<(), String> {
    let (read_key, small_key) = (rig.writers[0].1.clone(), rig.writers[1].1.clone());
    rig.beside("48 connections that overwrite a blob each", |rig| {
        rig.each(|writer, node, key| writer.send(node, &[b"SET", key, &blob(b'c')]));
    })?;
    rig.check_replies(|reply| reply == b"+OK\r\n");
    // The first two connections read a blob and displace one with a small
    // value, ahead of the overwrites of the others.
    rig.beside("a GET and a small SET of a blob key, and 46 overwrites", |rig| {
        let node = &mut *rig.run.node;
        rig.writers[0].0.send(node, &[b"GET", &read_key]);
        rig.writers[1].0.send(node, &[b"SET", &small_key, b"small"]);
        for (writer, key) in &mut rig.writers[2..] {
            writer.send(node, &[b"SET", key, &blob(b'd')]);
        }
    })?;
    rig.check_read(0, &blob(b'c'))?;
    rig.check_replies(|reply| reply == b"+OK\r\n");
    let readers = 2..=2 + LANE_TASKS;
    rig.beside("17 GETs of a blob each", |rig| {
        for (writer, key) in &mut rig.writers[readers.clone()] {
            writer.send(rig.run.node, &[b"GET", key]);
        }
    })?;
    readers.into_iter().try_for_each(|id| rig.check_read(id, &blob(b'd')))
}

impl Rig<'_, '_> {
    /// The last reply of writer `id`, taken: a blob's whole `value`.
    fn check_read(&mut self, id: usize, value: &[u8]) -> Result<(), String> {
        let read = self.writers[id].0.replies.pop().unwrap_or_default();
        if read == crate::durable::bulk(value) {
            return Ok(());
        }
        Err(format!("the GET of a blob read {} bytes, not its value", read.len()))
    }

    /// `send` for each writer, on its key.
    fn each(&mut self, send: impl Fn(&mut Client, &mut Node, &[u8])) {
        for (writer, key) in &mut self.writers {
            send(writer, self.run.node, key);
        }
    }
}

/// The victim's namespace, by a client of the owner's cell.
fn create_victim_namespace(run: &mut Run<'_>) -> Result<(), String> {
    let mut setup = MiniClient::connect(run.node, usize::from(OWNER));
    let create: [&[u8]; 7] =
        [b"INF.NS", b"CREATE", VICTIM_NS, b"MODE", b"durable", b"FSYNC", b"everysec"];
    let step_ns = run.scenario.leg.step_ns_max();
    match setup.call(run.node, run.rng, run.clock, run.disk, step_ns, &create) {
        Ok(Some(ok)) if ok == b"+OK\r\n" => Ok(()),
        Ok(other) => Err(format!("DDL CREATE answered {other:?}")),
        Err(err) => Err(format!("DDL phase: {err}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The leg the smoke runs green, here at its seed too: nothing of it reads
    /// red, its victim's writes were timed, both of the lanes' bounds were met
    /// and every blob write was acknowledged.
    #[test]
    fn the_peer_leg_holds_no_victim_at_the_smoke_seed() {
        let scenario = ExtentWindowScenario::m4_extent_window(0xC0FFEE, ExtentWindowLeg::Peer);
        let report = run_extent_window_scenario(&scenario);
        assert!(report.violations.is_empty(), "{:?}", report.violations);
        assert!((1..=VICTIM_STEPS_MAX).contains(&report.victim_steps_max), "{report:?}");
        assert_eq!(report.victim_writes as usize, 4 * VICTIM_WRITES, "alone, and beside 3 bursts");
        let peak = report.open_peak;
        assert_eq!((peak.to_write, peak.to_read), (LANE_TASKS, LANE_TASKS), "open at once");
        assert_eq!(report.sets_acked as usize, 3 * PEER_WRITERS - 1, "all but the GET");
    }

    /// `act` by `writers` clients, on a peer leg's node: what it reads red.
    fn drill(writers: usize, act: Act) -> Vec<String> {
        let scenario = ExtentWindowScenario::m4_extent_window(0xC0FFEE, ExtentWindowLeg::Peer);
        let (harness, observer) = (scenario.harness(), TraceObserver::default());
        let clock = Rc::new(VirtualClock::new(Nanos(1)));
        let disk = build_disk(scenario.seed, harness.stall.as_ref());
        let mut rng = SplitMix64::new(scenario.seed);
        let (mesh, dir) = (scenario.leg.mesh(), PathBuf::from("node"));
        let mut node = boot_meshed(&harness, mesh, dir, &disk, &clock, &observer).expect("a boot");
        for net in &node.nets {
            net.borrow_mut().deliver_whole();
        }
        create_namespace(&mut node, &mut rng, &clock, &disk, scenario.leg).expect("the namespace");
        let mut run =
            Run { scenario: &scenario, node: &mut node, rng: &mut rng, clock: &clock, disk: &disk };
        let mut report = ExtentWindowReport::default();
        run_act(&mut run, &mut Creations::default(), &mut report, writers, act);
        report.violations.iter().map(|violation| format!("{violation:?}")).collect()
    }

    /// The victim writes to the `always` namespace from here on.
    fn victim_to_always(rig: &mut Rig<'_, '_>) -> Result<(), String> {
        rig.victim.send(rig.run.node, &[b"INF.NS", b"USE", NS_NAME]);
        rig.drain("the victim's move to the `always` namespace")
    }

    /// Each clause of the leg's own is red on what it is for, once for each time
    /// it was met, and nothing is red on a leg that does nothing.
    #[test]
    fn each_clause_of_the_leg_goes_red() {
        let rows: [(&str, usize, Act); 8] = [
            ("", 0, |_| Ok(())),
            // Nothing is sent, so nothing is open and no command is owed.
            ("peer-unengaged", 1, |rig| rig.beside("no command", |_| {})),
            // As many commands as the window has entries: none waits behind it.
            ("peer-unengaged", 1, |rig| {
                rig.beside("16 overwrites", |rig| {
                    for (writer, key) in &mut rig.writers[..WINDOW_ENTRIES] {
                        writer.send(rig.run.node, &[b"SET", key, &blob(b'c')]);
                    }
                })
            }),
            ("extent-reply-wrong", WINDOW_ENTRIES + 1, |rig| {
                rig.each(|writer, node, key| writer.send(node, &[b"STRLEN", key]));
                rig.drain("the lengths")?;
                rig.check_replies(|reply| reply == b"+OK\r\n");
                Ok(())
            }),
            ("peer-stopped", 1, |rig| rig.check_read(0, &blob(b'c'))),
            ("peer-stopped", 1, |rig| {
                rig.withhold(true);
                rig.each(|writer, node, key| writer.send(node, &[b"SET", key, &blob(b'c')]));
                rig.drain("writes the device withholds")
            }),
            // The victim's own write waits for a barrier, which no burst explains:
            // one the device ends late, then one it withholds.
            ("had its reply after", 1, |rig| {
                victim_to_always(rig)?;
                rig.judge_victim("peer-control-late", "a barrier of its own")
            }),
            ("had no reply after", 1, |rig| {
                victim_to_always(rig)?;
                rig.run.disk.hold_barriers(Some(|_| true));
                rig.judge_victim("peer-control-late", "a barrier of its own")
            }),
        ];
        for (n, (token, times, act)) in rows.into_iter().enumerate() {
            let red = drill(WINDOW_ENTRIES + 1, act);
            let named = red.iter().filter(|line| line.contains(token)).count();
            assert_eq!((red.len(), named), (times, times), "row {n}, {token}: {red:?}");
        }
    }

    /// Every leg of [`ExtentWindowLeg::PINNED_RED`] is red at the smoke seed
    /// by the victim's own token, and by no other. A leg that reads green
    /// here leaves the table for its row of `scripts/sim-smoke.sh`.
    #[test]
    fn every_pinned_leg_holds_the_victim_at_the_smoke_seed() {
        for leg in ExtentWindowLeg::PINNED_RED.iter().copied() {
            let scenario = ExtentWindowScenario::m4_extent_window(0xC0FFEE, leg);
            let report = run_extent_window_scenario(&scenario);
            let read = format!("{:?}", report.violations);
            assert!(
                read.contains("peer-victim-held"),
                "--window-leg {}: not held, so it leaves PINNED_RED for its smoke row: {read}",
                leg.name()
            );
            for other in ["peer-control-late", "peer-unengaged", "peer-stopped"] {
                assert!(!read.contains(other), "--window-leg {}: {read}", leg.name());
            }
        }
    }
}
