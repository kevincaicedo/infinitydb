//! How a storm ends, and the boot after it: every refused boot has its
//! strike, every key is its last answered write's or its one unanswered
//! write's, and every answered verb stands.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::rc::Rc;

use inf_foundation::rng::SplitMix64;
use inf_foundation::time::{Clock, VirtualClock};
use inf_log::fs::sim::SimDisk;

use super::super::shadow::Segment;
use super::super::statement::document;
use super::super::{DIR, KeyState, Life, QlReport, WAIT_STEPS_MAX};
use super::pipeliner::Pipeliner;
use super::points::{Command, Strikes};
use super::verbs::{Held, NAMES, Verb, held_on, stands};
use super::{NS, Rig, quiet};
use crate::census::NEVER_MARKED;
use crate::durable::{DurableScenario, Node, TraceObserver, boot};

/// Boots refused in a row before the points are disarmed for the next.
const BOOTS_REFUSED_MAX: u32 = 8;
/// Keys one connection reads at once after a boot.
const READS_DEEP: usize = 8;

/// How a storm ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum End {
    Budget,
    /// The power, at a drawn step.
    Cut,
    /// A stopping strike of the catalog's writer.
    Stop,
}

/// What a boot is made of.
struct Boot<'a> {
    scenario: &'a DurableScenario,
    disk: &'a SimDisk,
    clock: &'a Rc<VirtualClock>,
    observer: &'a TraceObserver,
    rng: &'a mut SplitMix64,
    steps: &'a mut u64,
}

impl Boot<'_> {
    /// One boot to its readiness, or the error that refused it.
    fn recover(&mut self, strikes: &mut Strikes) -> std::io::Result<Node> {
        let in_flight = BTreeSet::from([Command::Boot]);
        *self.steps += 1;
        let booted = boot(self.scenario, PathBuf::from(DIR), self.disk, self.clock, self.observer);
        strikes.after_step(*self.steps, &in_flight, booted.is_err());
        let mut node = booted?;
        for _ in 0..WAIT_STEPS_MAX {
            if node.ready() {
                return Ok(node);
            }
            *self.steps += 1;
            let step_ns_max = self.scenario.step_ns_max;
            let stepped = node.step(self.rng, self.clock, self.disk, step_ns_max);
            strikes.after_step(*self.steps, &in_flight, stepped.is_err());
            stepped?;
        }
        Err(std::io::Error::other("the recovery never ended"))
    }
}

/// The node gone, by the power or by a coin's process alone, and booted again
/// with the points still armed; then every point disarmed and a boot's
/// checks. The life's report where no boot came up.
pub(super) fn reboot(mut life: Life, rig: &mut Rig, end: End) -> Result<Life, Box<QlReport>> {
    if end == End::Cut || life.draw(2) == 0 {
        let salt = life.draw(u64::MAX);
        life.observer.power_cut(&life.disk, life.clock.now(), salt);
    }
    drop(life.node);
    life.violations.extend(life.observer.seal().census.violations);
    life.conns.clear();
    rig.watch.node_gone();
    let strikes = &mut rig.watch.strikes;
    let mut booted = None;
    for refused in 0..=BOOTS_REFUSED_MAX {
        if refused == BOOTS_REFUSED_MAX {
            strikes.disarm();
        }
        let since = life.steps;
        let mut parts = Boot {
            scenario: &life.scenario,
            disk: &life.disk,
            clock: &life.clock,
            observer: &life.observer,
            rng: &mut life.rng,
            steps: &mut life.steps,
        };
        match parts.recover(strikes) {
            Ok(node) => {
                booted = Some((node, since));
                break;
            }
            Err(why) if strikes.refused_boot((life.cells, since), &why) => {
                // The refusal ended a cell's first iteration: a whole life owes
                // a marked census, this node does not, and owes the rest.
                let mut sealed = life.observer.seal().census.violations;
                sealed.drop_clause(NEVER_MARKED);
                life.violations.extend(sealed);
                rig.counts.boots_refused += 1;
                life.trace_hash ^=
                    inf_foundation::hash64(why.to_string().as_bytes(), refused.into());
            }
            Err(why) => {
                let text = format!("a boot was refused with no strike in it: {why}");
                life.violations.push_named("amb-line", text);
                break;
            }
        }
    }
    strikes.disarm();
    let Some((node, since)) = booted else {
        let sealed = life.observer.seal();
        let mut violations = life.violations;
        violations.extend(sealed.census.violations);
        return Err(Box::new(QlReport {
            seed: life.seed,
            cells: life.cells,
            violations,
            scheduler_steps: life.steps,
            trace_hash: life.trace_hash,
            state_hash: sealed.state_hash,
            ..QlReport::default()
        }));
    };
    life.node = node;
    rig.watch.booted((since, life.steps), &life.node, &mut life.violations);
    life.observer.take_applied();
    checks(&mut life, rig);
    Ok(life)
}

/// A boot's checks, before any repair.
fn checks(life: &mut Life, rig: &mut Rig) {
    if life.ns_id(NS) != Some(rig.ns) {
        life.violations.push_named("amb-kept", "the boot lacks the namespace".to_owned());
        return;
    }
    if !kept(life, rig) || !quiet::ticket_free(life, rig) {
        return;
    }
    landing(life, rig);
    quiet::catalog(life, rig, "a boot");
    quiet::trees(life, rig, "a boot");
}

/// `amb-kept`: every key read on the wire is its last answered state, or its
/// one unanswered write's; the shadow restarts from it. False when the life
/// cannot go on.
fn kept(life: &mut Life, rig: &mut Rig) -> bool {
    let unanswered: BTreeMap<usize, Segment> =
        rig.writers.iter().filter_map(|w| w.sent.as_ref()).map(|s| (s.index, s.segment)).collect();
    let conns: Vec<usize> =
        (0..usize::from(life.cells)).map(|cell| life.connect_ns(cell, NS)).collect();
    let mut stands = Vec::new();
    let mut forgets = cfg!(inf_canary_ambient_forgets_ack);
    let keys: Vec<usize> = (0..life.keys.len()).collect();
    for chunk in keys.chunks(conns.len() * READS_DEEP) {
        let sent_ms = life.now_ms();
        for (n, &index) in chunk.iter().enumerate() {
            let pk = life.keys[index].pk.clone();
            let conn = conns[n % conns.len()];
            life.send(conn, &[b"JSON.GET".to_vec(), pk.clone()]);
            life.send(conn, &[b"PEXPIRETIME".to_vec(), pk]);
        }
        for (n, &index) in chunk.iter().enumerate() {
            let conn = conns[n % conns.len()];
            let Some(text) = life.await_reply(conn) else { return false };
            let Some(deadline) = life.await_reply(conn) else { return false };
            let pk = life.keys[index].pk.clone();
            let mut may = vec![life.shadow.last(rig.ns, &pk)];
            may.extend(unanswered.get(&index));
            // The plant: one answered write is taken as never sent.
            if forgets
                && let Some([.., before, _]) =
                    life.shadow.history(rig.ns, &pk).map(|h| h.segments.as_slice())
            {
                (may, forgets) = (vec![*before], false);
            }
            let span = (sent_ms, life.now_ms());
            let known = &*life;
            let found = may.iter().find(|segment| reads(known, segment, (&text, &deadline), span));
            let Some(segment) = found.copied() else {
                let got = String::from_utf8_lossy(&text[..text.len().min(80)]).into_owned();
                let deadline = String::from_utf8_lossy(&deadline).into_owned();
                let text = format!("{pk:?} reads {got:?}, deadline {deadline:?}; owed {may:?}");
                life.violations.push_named("amb-kept", text);
                return false;
            };
            stands.push((index, pk, segment));
        }
    }
    restart(life, rig, stands);
    true
}

/// Whether the two replies, read in the milliseconds `[lo, hi]`, are the
/// state `segment`: its text and its deadline, or absent, and inside the
/// deadline's own millisecond either.
fn reads(
    life: &Life,
    segment: &Segment,
    (text, deadline): (&[u8], &[u8]),
    (lo, hi): (u64, u64),
) -> bool {
    let absent = (text == b"$-1\r\n", deadline == b":-2\r\n");
    let Some(stamp) = segment.version else { return absent == (true, true) };
    let Some(fields) = life.shadow.fields_of(stamp) else { return false };
    let body = document(stamp, &fields);
    let mut want = format!("${}\r\n", body.len()).into_bytes();
    want.extend_from_slice(&body);
    want.extend_from_slice(b"\r\n");
    let at = segment.deadline_ms.map_or(":-1\r\n".to_owned(), |at| format!(":{at}\r\n"));
    let live = (text == want, deadline == at.as_bytes());
    match segment.deadline_ms {
        Some(at) if at < lo => absent == (true, true),
        Some(at) if at < hi => (live.0 || absent.0) && (live.1 || absent.1),
        Some(_) | None => live == (true, true),
    }
}

/// The shadow and the keys as the boot reads them; no client of the storm
/// goes on.
fn restart(life: &mut Life, rig: &mut Rig, stands: Vec<(usize, Vec<u8>, Segment)>) {
    for (index, _, segment) in &stands {
        let key = &mut life.keys[*index];
        key.state = match (segment.version, segment.deadline_ms) {
            (None, _) => KeyState::Absent,
            (Some(_), None) => KeyState::Live,
            (Some(_), Some(at)) => KeyState::Expiring(at),
        };
        if let Some(fields) = segment.version.and_then(|stamp| life.shadow.fields_of(stamp)) {
            key.fields = fields;
        }
    }
    let kept = stands.into_iter().map(|(_, pk, segment)| (pk, segment)).collect();
    life.shadow.restart(rig.ns, life.clock.now(), kept);
    rig.writers.clear();
    rig.readers.clear();
    rig.pipeliner = Pipeliner::default();
}

/// `amb-landing`: each index is on every cell what the answered verbs left,
/// or, of the one unanswered verb's, what it had before or what it asked;
/// the model restarts from it.
fn landing(life: &mut Life, rig: &mut Rig) {
    let flight = rig.verbs.flight.take();
    for name in NAMES {
        let held = rig.verbs.held.get(name).copied();
        let now = held_on(&rig.watch, 0, name);
        let stands = stands(held, now, rig.watch.rebuilds_itself(name));
        let asked = flight.is_some_and(|flight| {
            flight.name == name
                && match (flight.verb, held, now) {
                    (Verb::Create, None, Some(now)) => now.id.0 > rig.verbs.last_id,
                    (Verb::Drop, Some(_), None) => true,
                    (Verb::Rebuild, Some(held), Some(now)) => {
                        now.id == held.id && now.generation > held.generation
                    }
                    _ => false,
                }
        });
        if !stands && !asked {
            let text = format!("{name} boots as {now:?}, answered {held:?}, unanswered {flight:?}");
            life.violations.push_named("amb-landing", text);
        }
        rig.verbs.adopt(name, now);
    }
}

impl super::verbs::Verbs {
    /// The model restarts from what every cell holds.
    pub(super) fn adopt(&mut self, name: &'static str, now: Option<Held>) {
        match now {
            Some(now) => {
                self.held.insert(name, now);
                self.last_id = self.last_id.max(now.id.0);
            }
            None => {
                self.held.remove(name);
            }
        }
    }
}
