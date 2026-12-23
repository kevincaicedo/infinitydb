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
//!   worth; and one `GET` and one small `SET` of a key that holds a blob, of
//!   which the first needs the extent's bytes and the second does not.
//! - **peer-credits**: 32 connections with 32 writes in flight each, as many
//!   as the pair has credits, by `SET` and then by `SETRANGE`: whatever the
//!   owner queues, its origin must still hold a credit for the victim.
//!
//! The verdict reads the wire and the disk's own state, never the window's
//! counts. Engagement (`peer-unengaged`): when the victim sends, the disk has
//! an extent file open and more writes are owed than one window holds. At the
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
/// Steps between the writers' burst and the first victim: the burst has
/// arrived, crossed and met the withheld device.
const SETTLE_STEPS: u64 = 16;
/// The writers of the `peer` leg: three windows' worth.
const PEER_WRITERS: usize = 3 * WINDOW_ENTRIES;
/// The connections of the credits leg, and the writes each has in flight:
/// the origin's window of remote operations.
const CREDIT_WRITERS: usize = 32;
const CREDIT_DEPTH: usize = 32;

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

    /// Withholds the device, sends `burst`, lets it arrive, judges the victim
    /// beside it, then lifts the hold and reads every reply.
    fn beside(&mut self, what: &str, burst: impl Fn(&mut Self)) -> Result<(), String> {
        self.withhold(true);
        burst(self);
        for _ in 0..SETTLE_STEPS {
            self.step()?;
        }
        let (open, owed) = (self.run.disk.open_files_named(is_extent), self.owed());
        if open == 0 || owed <= WINDOW_ENTRIES {
            self.report.violations.push(
                Clause::named("peer-unengaged"),
                format!(
                    "VACUOUS seed {:#x}: peer-unengaged — beside {what}, {open} extent file(s) \
                     open and {owed} write(s) owed: the withheld device holds no window",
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

/// The leg, from its second namespace to its last reply.
pub(super) fn run(run: &mut Run<'_>, creations: &mut Creations, report: &mut ExtentWindowReport) {
    let (leg, seed) = (run.scenario.leg, run.scenario.seed);
    let writers = match leg {
        ExtentWindowLeg::PeerCredits => CREDIT_WRITERS,
        ExtentWindowLeg::Peer
        | ExtentWindowLeg::Burst
        | ExtentWindowLeg::Cap
        | ExtentWindowLeg::Cold => PEER_WRITERS,
    };
    if let Err(what) = legs(run, creations, report, writers) {
        report.violations.push(
            Clause::named("peer-stopped"),
            format!("EXTENT WINDOW LIVENESS VIOLATION seed {seed:#x}: peer-stopped — {what}"),
        );
    }
}

fn legs(
    run: &mut Run<'_>,
    creations: &mut Creations,
    report: &mut ExtentWindowReport,
    writers: usize,
) -> Result<(), String> {
    let credits = run.scenario.leg == ExtentWindowLeg::PeerCredits;
    create_victim_namespace(run)?;
    let victim = Client::connect(run.node, VICTIM_NS);
    let writers = (0..writers)
        .map(|i| (Client::connect(run.node, NS_NAME), owned_key("b", i)))
        .collect::<Vec<_>>();
    let mut rig = Rig { run, creations, report, writers, victim };
    rig.drain("setup")?;
    rig.writers.iter_mut().for_each(|(writer, _)| writer.replies.clear());
    // Every key holds a blob before the device withholds anything.
    rig.each(|writer, node, key| writer.send(node, &[b"SET", key, &blob(b'a')]));
    rig.drain("the first blobs")?;
    rig.judge_victim("peer-control-late", "no blob write in flight")?;
    if credits {
        rig.beside("32 connections with 32 blob SETs in flight each", |rig| {
            rig.each(|writer, node, key| {
                for _ in 0..CREDIT_DEPTH {
                    writer.send(node, &[b"SET", key, &blob(b'c')]);
                }
            });
        })?;
        rig.check_replies(|reply| reply == b"+OK\r\n");
        rig.beside("32 connections with 32 SETRANGEs of a blob in flight each", |rig| {
            rig.each(|writer, node, key| {
                for _ in 0..CREDIT_DEPTH {
                    writer.send(node, &[b"SETRANGE", key, b"0", b"x"]);
                }
            });
        })?;
        rig.check_replies(|reply| reply == format!(":{VALUE_LEN}\r\n").as_bytes());
        return Ok(());
    }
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
    let read = rig.writers[0].0.replies.pop().unwrap_or_default();
    let blob_reply = format!("${VALUE_LEN}\r\n").into_bytes();
    let whole =
        read.starts_with(&blob_reply) && read[blob_reply.len()..read.len() - 2] == blob(b'c')[..];
    if !whole {
        return Err(format!("the GET of a blob read {} bytes, not its value", read.len()));
    }
    rig.check_replies(|reply| reply == b"+OK\r\n");
    Ok(())
}

impl Rig<'_, '_> {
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
