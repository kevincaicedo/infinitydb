//! The engine's side of the port (ADR-0229 A2): a
//! drained batch, one engine step, read as the model's steps. The step's
//! kind comes from the call site's `RetainedStep`; a cap's victim and a
//! reap inside an engine step are cut out as steps of their own and compare
//! no counts. Versions are a `VersionKey` and an epoch, the
//! epoch ended by the effect that frees the bytes; streams are minted at
//! `Opened`, never reused. Every effect a step's kind does not carry is red
//! (`retained.counters`) by the one table `carried`, a `match` with no
//! wildcard arm.

use std::collections::{BTreeMap, BTreeSet};

use inf_foundation::CellId;
use inf_server::RetainedStep;
use inf_store::limits::{
    REPLY_HOLD_REFERENCE_BYTES, REPLY_HOLDER_BYTES_MAX, REPLY_RETAINED_CHARGE_BYTES_MIN,
};
use inf_store::{
    ArenaKind, EffectKey, EffectOwner, FreedBody, Lent, MAX_VAL_LEN, RetainedEffect, RetainedRead,
    RetiredCause,
};

use super::oracle::{Atom, Config, Effect, Letter, Oracle, Seen, Sid, Vid};

/// A byte count or a counter as the oracle's integer.
fn int(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn store_atom(store: Lent) -> Atom {
    match store {
        Lent::Db(n) => Atom::Int(i64::try_from(n).unwrap_or(i64::MAX)),
        Lent::Named(id) => Atom::Tuple(vec![Atom::word("ns"), Atom::Int(i64::from(id.0))]),
        Lent::Cell => Atom::word("cell"),
    }
}

/// The port of one cell: the model's oracle, and the adapter's books.
struct CellPort {
    oracle: Oracle,
    /// A key's version in its current epoch.
    versions: BTreeMap<EffectKey, Vid>,
    vid_key: BTreeMap<Vid, EffectKey>,
    instances: BTreeMap<u64, Lent>,
    /// Each open stream's books, by the owner its effects name: booked at
    /// its `Opened`, dropped at the end of the batch that holds its `Ended`,
    /// the last its owner names it, so the books hold what still exists.
    streams: BTreeMap<EffectOwner, StreamBook>,
    own: BTreeMap<Sid, Vid>,
    /// A key's live version, the port's `link`: booked at its `Captured`,
    /// unbooked at that version's `Retired` or its store's drop.
    links: BTreeMap<(Lent, u64), Vid>,
    /// Versions whose epoch ended, kept in the books until no stream
    /// names them; then forgotten, so the books hold what still exists.
    ended: BTreeSet<Vid>,
    /// The pairs a document's shell engaged: its record, retired or
    /// rewritten beside its body, is no retirement or edit of the body's
    /// cause the engagement set reads.
    shells: BTreeMap<String, i64>,
    next: i64,
    reported: usize,
    evicted: u64,
    expired: u64,
}

/// One open stream's books: its port id, and its captured keys by hash,
/// whose held read a `Released` ends.
struct StreamBook {
    sid: Sid,
    keys: Vec<u64>,
}

/// The engine-fed port over every cell of a run.
#[derive(Default)]
pub(crate) struct Port {
    cells: BTreeMap<u16, CellPort>,
    /// The cause a command's retirement of a key carries, by its key hash:
    /// the scenario's ledger, the last command that named the key; `None`
    /// for a read, where a `Step` retirement is red.
    pub(crate) ledger: BTreeMap<u64, Option<Cause>>,
    /// The keys the scenario wrote and has not deleted, by hash: an
    /// `Eviction` names one of them.
    pub(crate) kept: BTreeSet<u64>,
    /// The keys whose held read the port saw `Released`, by hash, until that
    /// read's reply is judged ([`Port::take_released`]): its client may
    /// answer a refusal. The scenario holds one read a key at a time.
    released: BTreeSet<u64>,
    /// Each deadline the scenario set, by key hash, in milliseconds: an
    /// `Expiry` names a key due at or before its drain's `now`.
    pub(crate) deadlines: BTreeMap<u64, u64>,
    /// Whether the scenario's `maxmemory` is set: an `Eviction` is legal
    /// only while it is, and red in every other step.
    pub(crate) eviction_phase: bool,
    /// Each violation with the property it breaks, so a reader keeps each
    /// property's first apart from the rest.
    pub(crate) violations: Vec<(Letter, String)>,
}

/// A retirement's cause in the model's words: the five it judges.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Cause {
    Overwrite,
    Edit,
    Delete,
    Expiry,
    Eviction,
}

impl Cause {
    fn word(self) -> &'static str {
        match self {
            Cause::Overwrite => "overwrite",
            Cause::Edit => "edit",
            Cause::Delete => "delete",
            Cause::Expiry => "expiry",
            Cause::Eviction => "eviction",
        }
    }
}

/// What a port step is, for the step-kind table.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    ReadOpen,
    Write,
    Ask,
    Pull,
    Cancel,
    Maintain,
}

/// Which effects a step's kind carries: no wildcard arm, so
/// a variant a later slice adds does not compile without its row.
fn carried(kind: Kind, effect: &RetainedEffect, ended_here: bool) -> bool {
    match effect {
        RetainedEffect::Opened { .. }
        | RetainedEffect::Refused { .. }
        | RetainedEffect::Captured { .. }
        | RetainedEffect::OwnCharged { .. }
        | RetainedEffect::Revoked { .. } => kind == Kind::ReadOpen,
        RetainedEffect::Asked { .. } => kind == Kind::Ask,
        RetainedEffect::Pulled { .. } => kind == Kind::Pull,
        RetainedEffect::Retired { .. }
        | RetainedEffect::Edited { .. }
        | RetainedEffect::StoreDropped { .. } => kind == Kind::Write,
        RetainedEffect::Returned { .. } => {
            matches!(kind, Kind::Pull | Kind::Cancel | Kind::ReadOpen)
        }
        RetainedEffect::Ended { .. } => matches!(kind, Kind::Pull | Kind::Cancel),
        RetainedEffect::Freed { body: FreedBody::Version(_), .. } => {
            matches!(kind, Kind::Write | Kind::ReadOpen | Kind::Maintain)
        }
        RetainedEffect::Freed { body: FreedBody::Own(_), .. } => match kind {
            Kind::Pull | Kind::Cancel => ended_here,
            Kind::Write | Kind::ReadOpen | Kind::Maintain => true,
            Kind::Ask => false,
        },
    }
}

impl CellPort {
    fn new(read: &RetainedRead) -> CellPort {
        let config = Config {
            max_value: i64::try_from(MAX_VAL_LEN).unwrap_or(i64::MAX),
            retained_cap: int(read.cap_bytes),
            result_cap: i64::MAX / 4,
            holder_cap: int(REPLY_HOLDER_BYTES_MAX),
            ref_bytes: int(REPLY_HOLD_REFERENCE_BYTES),
            releases_per_turn: i64::from(read.releases_per_turn),
            charge_floor: int(REPLY_RETAINED_CHARGE_BYTES_MIN),
            stall: int(inf_server::limits::REPLY_STREAM_STALLED_MS),
            reserve: i64::MAX / 4,
        };
        CellPort {
            oracle: Oracle::new(config),
            versions: BTreeMap::new(),
            vid_key: BTreeMap::new(),
            instances: BTreeMap::new(),
            streams: BTreeMap::new(),
            own: BTreeMap::new(),
            links: BTreeMap::new(),
            ended: BTreeSet::new(),
            shells: BTreeMap::new(),
            next: 0,
            reported: 0,
            // Armed at the node's build, where both counters read zero: a
            // first batch's own deaths are its delta.
            evicted: 0,
            expired: 0,
        }
    }

    fn mint(&mut self) -> i64 {
        self.next += 1;
        self.next
    }

    /// A version's port id: its key's current epoch, or minted at its first
    /// sighting with `bytes`.
    fn version(&mut self, key: EffectKey, bytes: u64) -> Vid {
        self.instances.insert(key.instance, key.store);
        if let Some(&vid) = self.versions.get(&key) {
            return vid;
        }
        let vid = self.mint();
        self.versions.insert(key, vid);
        self.vid_key.insert(vid, key);
        self.oracle.sight(vid, &store_atom(key.store), int(bytes));
        vid
    }

    /// The version a stream's hold names: within the versions its owner
    /// holds, never by the key's epoch alone.
    fn held_by(&mut self, sid: Sid, key: EffectKey) -> Vid {
        let named = self.oracle.named_of(sid);
        named
            .into_iter()
            .find(|v| self.vid_key.get(v) == Some(&key))
            .unwrap_or_else(|| self.version(key, 0))
    }

    fn end_epoch(&mut self, vid: Vid) {
        if let Some(key) = self.vid_key.get(&vid)
            && self.versions.get(key) == Some(&vid)
        {
            self.versions.remove(key);
        }
        self.ended.insert(vid);
    }

    /// At a step's end: each ended version no stream names leaves the
    /// books, the oracle's and the adapter's.
    fn prune(&mut self) {
        let ended = std::mem::take(&mut self.ended);
        for vid in ended {
            if self.oracle.forget(vid) {
                self.vid_key.remove(&vid);
                self.own.retain(|_, own| *own != vid);
            } else {
                self.ended.insert(vid);
            }
        }
    }

    fn sid(&mut self, owner: EffectOwner) -> Option<Sid> {
        self.streams.get(&owner).map(|book| book.sid)
    }

    /// The stream an effect's owner names; an owner with no stream (never
    /// opened, or past the batch that held its `Ended`) is red.
    fn stream_of(&mut self, owner: EffectOwner, bad: &mut Vec<String>) -> Sid {
        self.sid(owner).unwrap_or_else(|| {
            bad.push(format!("an effect names owner {owner:?}, which has no stream"));
            -1
        })
    }

    /// At a batch's end: the books of each stream whose `Ended` it holds
    /// leave; a released one's keys are returned for `released`.
    fn end_streams(&mut self, batch: &[RetainedEffect], released: Option<Sid>) -> Vec<u64> {
        let mut keys = Vec::new();
        for effect in batch {
            let RetainedEffect::Ended { owner, .. } = effect else { continue };
            if let Some(book) = self.streams.remove(owner)
                && Some(book.sid) == released
            {
                keys.extend(book.keys);
            }
        }
        keys
    }

    fn seen(&mut self, read: &RetainedRead) -> Seen {
        let queue = read
            .queue
            .iter()
            .map(|body| match body {
                FreedBody::Version(key) => self.versions.get(key).copied().unwrap_or(-1),
                FreedBody::Own(_) => -1,
            })
            .collect();
        let holder = int(u64::from(read.references) * REPLY_HOLD_REFERENCE_BYTES);
        Seen { counts: [Some(int(read.charge_bytes)), None, Some(holder), None, None], queue }
    }
}

/// One port step being read: its kind, its stream, whether it ended it.
struct Open {
    kind: Kind,
    sid: Option<Sid>,
    ended: bool,
}

/// The step a reap cut into: resumed at the first effect past the reap's
/// sub-step, its kind kept.
struct Cut {
    kind: Kind,
    sid: Option<Sid>,
    command: Vec<Atom>,
}

impl Port {
    /// One engine step's batch and the account read at its drain.
    pub(crate) fn on_retained(
        &mut self,
        cell: CellId,
        step: RetainedStep,
        batch: &[RetainedEffect],
        read: &RetainedRead,
    ) {
        let port = self.cells.entry(cell.0).or_insert_with(|| CellPort::new(read));
        // A scenario may lower the cap or the turn between its phases.
        port.oracle.set_limits(int(read.cap_bytes), i64::from(read.releases_per_turn));
        let now = int(read.stall_ms);
        let mut bad = Vec::new();
        check_causes(port, batch, read, &mut bad);
        let rules = (&self.deadlines, &self.kept, self.eviction_phase);
        check_deadlines(rules, batch, read, &mut bad);
        if step == RetainedStep::Iteration && !batch.is_empty() {
            // A batch no step drained, judged as a writer's and red,
            // as only `m45-reply-retained` arms the log.
            bad.push("retained_steps_unattributed: a batch no step drained".to_owned());
        }
        let pulled = batch.iter().any(|e| matches!(e, RetainedEffect::Pulled { .. }));
        let mut ledger_miss = false;
        let open = walk(port, step, batch, now, &self.ledger, (&mut bad, &mut ledger_miss));
        if ledger_miss {
            bad.push(
                "a command's retirement names a key whose last command wrote nothing".to_owned(),
            );
        }
        if open.is_none() {
            // An empty turn: the model's turn that freed nothing.
            if step != RetainedStep::ReleaseTurn {
                return;
            }
            port.oracle.begin(vec![Atom::word("maintain")]);
        }
        let mut released = None;
        if let Some(Open { kind: Kind::Pull, sid: Some(sid), ended: true }) = open
            && !pulled
            && step == RetainedStep::Pull
        {
            // A serve that lost its source: the model's learner, answered Released.
            let answer = Effect::Answer {
                sid,
                what: "Released".to_owned(),
                cause: Some("released".to_owned()),
            };
            port.oracle.observe(&[answer]);
            released = Some(sid);
        }
        self.released.extend(port.end_streams(batch, released));
        let seen = port.seen(read);
        port.oracle.end(Some(&seen));
        port.prune();
        for text in bad {
            port.oracle_violation(&text);
        }
        for (letter, tick, text) in &port.oracle.violations[port.reported..] {
            let text = format!("cell {} step {tick}: {}: {text}", cell.0, letter.name());
            self.violations.push((*letter, text));
        }
        port.reported = port.oracle.violations.len();
    }
}

impl Port {
    /// The run's end: the cell's account drained, by the read and
    /// the books.
    pub(crate) fn drained(&mut self, cell: CellId, read: &RetainedRead) {
        let Some(port) = self.cells.get_mut(&cell.0) else { return };
        let seen = port.seen(read);
        port.oracle.drained(&seen);
        for (letter, tick, text) in &port.oracle.violations[port.reported..] {
            let name = letter.name();
            let text = format!("cell {} drained at step {tick}: {name}: {text}", cell.0);
            self.violations.push((*letter, text));
        }
        port.reported = port.oracle.violations.len();
    }

    /// Whether `key_hash`'s held read was seen `Released`, its entry taken:
    /// read once, when that read's reply is judged or its client reset.
    pub(crate) fn take_released(&mut self, key_hash: u64) -> bool {
        self.released.remove(&key_hash)
    }

    /// The entries of every cell's per-version books, the adapter's and
    /// the oracle's.
    #[cfg(test)]
    pub(crate) fn books(&self) -> usize {
        self.cells.values().map(|port| port.vid_key.len() + port.oracle.books()).sum()
    }

    /// The streams every cell's books keep, and the released reads not yet
    /// judged.
    #[cfg(test)]
    pub(crate) fn streams_booked(&self) -> usize {
        self.cells.values().map(|port| port.streams.len()).sum::<usize>() + self.released.len()
    }

    /// The engagement counts above zero, summed over the cells.
    pub(crate) fn engaged(&self) -> BTreeMap<String, i64> {
        let mut engaged = BTreeMap::new();
        for port in self.cells.values() {
            for (key, count) in port.oracle.engaged() {
                *engaged.entry(key).or_insert(0) += count;
            }
            for (key, count) in &port.shells {
                *engaged.entry(key.clone()).or_insert(0) -= count;
            }
        }
        engaged.retain(|_, count| *count != 0);
        engaged
    }
}

/// The batch's effects in order, each in its port step: boundaries begun and
/// ended, a reap's cut resumed, the step-kind table read. The last step stays
/// open for the engine step's end.
fn walk(
    port: &mut CellPort,
    step: RetainedStep,
    batch: &[RetainedEffect],
    now: i64,
    ledger: &BTreeMap<u64, Option<Cause>>,
    (bad, ledger_miss): (&mut Vec<String>, &mut bool),
) -> Option<Open> {
    // The keys whose document body this batch retires or rewrites: a record
    // retired or rewritten beside one is that document's shell.
    let bodies: BTreeSet<u64> = batch
        .iter()
        .filter_map(written)
        .filter_map(|(version, key_hash)| (version.arena == ArenaKind::Doc).then_some(key_hash))
        .collect();
    let mut open: Option<Open> = None;
    let mut cut: Option<Cut> = None;
    for (at, effect) in batch.iter().enumerate() {
        let next = boundary(port, step, batch, at, effect, open.as_ref(), now);
        if let Some((kind, command, sid)) = next {
            // A reap inside another step's kind is a writer's sub-step,
            // judged by its cause register; that step resumes after it.
            cut = match open.as_ref() {
                Some(o) if is_reap(effect) && o.kind != Kind::Write => {
                    let command = port.oracle.command().to_vec();
                    Some(Cut { kind: o.kind, sid: o.sid, command })
                }
                Some(_) if is_reap(effect) => cut,
                Some(_) | None => None,
            };
            if open.is_some() {
                port.oracle.end(None);
            }
            if let Some(command) = command {
                port.oracle.begin(command);
            }
            open = Some(Open { kind, sid, ended: false });
        } else if !matches!(effect, RetainedEffect::Freed { body: FreedBody::Version(_), .. })
            && let Some(Cut { kind, sid, command }) = cut.take()
        {
            port.oracle.end(None);
            port.oracle.begin(command);
            open = Some(Open { kind, sid, ended: false });
        }
        let current = open.get_or_insert(Open { kind: Kind::Write, sid: None, ended: false });
        if matches!(effect, RetainedEffect::Ended { .. }) {
            current.ended = true;
        }
        if !carried(current.kind, effect, current.ended) {
            bad.push(format!("a {:?} step's batch carries.{effect:?}", current.kind));
        }
        let effects = translate(port, effect, current, (ledger, &bodies), (bad, ledger_miss));
        port.oracle.observe(&effects);
    }
    open
}

impl CellPort {
    fn oracle_violation(&mut self, text: &str) {
        self.oracle.violations.push((Letter::X, self.oracle.tick(), text.to_owned()));
    }
}

/// An `Expiry` names a key the scenario gave a deadline at or before the
/// drain's `now`; an `Eviction` is red outside the scenario's eviction
/// phase, the steps its `maxmemory` is set.
fn check_deadlines(
    (deadlines, kept, eviction_phase): (&BTreeMap<u64, u64>, &BTreeSet<u64>, bool),
    batch: &[RetainedEffect],
    read: &RetainedRead,
    bad: &mut Vec<String>,
) {
    for effect in batch {
        match effect {
            RetainedEffect::Retired { cause: RetiredCause::Expiry, key_hash, .. } => {
                if deadlines.get(key_hash).is_none_or(|&due| due > read.now_ms) {
                    bad.push(format!(
                        "an Expiry of key {key_hash:#x} not due at {} ms ({:?})",
                        read.now_ms,
                        deadlines.get(key_hash)
                    ));
                }
            }
            RetainedEffect::Retired { cause: RetiredCause::Eviction, key_hash, .. } => {
                if !eviction_phase {
                    bad.push(format!("an Eviction of key {key_hash:#x} outside an eviction phase"));
                }
                if !kept.contains(key_hash) {
                    bad.push(format!("an Eviction of key {key_hash:#x} the scenario did not keep"));
                }
            }
            RetainedEffect::Retired { cause: RetiredCause::Step, .. }
            | RetainedEffect::Freed { .. }
            | RetainedEffect::Edited { .. }
            | RetainedEffect::StoreDropped { .. }
            | RetainedEffect::Opened { .. }
            | RetainedEffect::Refused { .. }
            | RetainedEffect::Captured { .. }
            | RetainedEffect::OwnCharged { .. }
            | RetainedEffect::Returned { .. }
            | RetainedEffect::Revoked { .. }
            | RetainedEffect::Ended { .. }
            | RetainedEffect::Asked { .. }
            | RetainedEffect::Pulled { .. } => {}
        }
    }
}

/// The distinct keys retired for eviction and for expiry equal
/// the cell's counters' deltas.
fn check_causes(
    port: &mut CellPort,
    batch: &[RetainedEffect],
    read: &RetainedRead,
    bad: &mut Vec<String>,
) {
    let mut evicted = BTreeSet::new();
    let mut expired = BTreeSet::new();
    for effect in batch {
        if let RetainedEffect::Retired { cause, key_hash, .. } = effect {
            match cause {
                RetiredCause::Eviction => evicted.insert(*key_hash),
                RetiredCause::Expiry => expired.insert(*key_hash),
                RetiredCause::Step => false,
            };
        }
    }
    let delta = (
        read.evicted_keys.saturating_sub(port.evicted),
        read.expired_keys.saturating_sub(port.expired),
    );
    let retired =
        (u64::try_from(evicted.len()).unwrap_or(0), u64::try_from(expired.len()).unwrap_or(0));
    if delta != retired {
        bad.push(format!(
            "evicted and expired keys moved by {delta:?}, retired {} and {}",
            evicted.len(),
            expired.len()
        ));
    }
    port.evicted = read.evicted_keys;
    port.expired = read.expired_keys;
}

/// Where a new port step begins: its kind, its command (none for a step
/// whose command the engine step's first effect begins), its stream.
fn boundary(
    port: &mut CellPort,
    step: RetainedStep,
    batch: &[RetainedEffect],
    at: usize,
    effect: &RetainedEffect,
    open: Option<&Open>,
    now: i64,
) -> Option<(Kind, Option<Vec<Atom>>, Option<Sid>)> {
    let write = |store: Atom| vec![Atom::word("write"), store];
    match (step, effect) {
        (
            _,
            RetainedEffect::Retired {
                cause: RetiredCause::Expiry | RetiredCause::Eviction,
                version,
                ..
            },
        ) => Some((Kind::Write, Some(write(store_atom(version.store))), None)),
        (RetainedStep::Command, RetainedEffect::Ended { owner, capped: Some(_) }) => {
            let sid = port.sid(*owner);
            Some((Kind::Cancel, sid.map(|s| vec![Atom::word("cancel"), Atom::Int(s)]), sid))
        }
        (RetainedStep::Command, RetainedEffect::Opened { .. } | RetainedEffect::Refused { .. }) => {
            let (command, sid) = read_open(port, batch, at, now);
            Some((Kind::ReadOpen, command, Some(sid)))
        }
        _ if open.is_some() => None,
        (
            RetainedStep::Command
            | RetainedStep::Iteration
            | RetainedStep::ExpirySlice
            | RetainedStep::EvictionSlice,
            _,
        ) => {
            let store = written_store(effect).unwrap_or_else(|| Atom::word("cell"));
            Some((Kind::Write, Some(write(store)), None))
        }
        (RetainedStep::ReleaseTurn, _) => {
            Some((Kind::Maintain, Some(vec![Atom::word("maintain")]), None))
        }
        (RetainedStep::Ask | RetainedStep::Pull | RetainedStep::Last | RetainedStep::Cancel, _) => {
            let sid = owner_of(effect).and_then(|o| port.sid(o));
            let s = Atom::Int(sid.unwrap_or(-1));
            let (kind, command) = match step {
                RetainedStep::Ask => (Kind::Ask, vec![Atom::word("ask"), s, Atom::Int(now)]),
                RetainedStep::Cancel => (Kind::Cancel, vec![Atom::word("cancel"), s]),
                // The model's `pull` is (sid, now, last): its own end is the
                // last chunk's step alone.
                RetainedStep::Last => {
                    (Kind::Pull, vec![Atom::word("pull"), s, Atom::Int(now), Atom::Int(1)])
                }
                RetainedStep::Pull
                | RetainedStep::Command
                | RetainedStep::ExpirySlice
                | RetainedStep::EvictionSlice
                | RetainedStep::ReleaseTurn
                | RetainedStep::Iteration => {
                    (Kind::Pull, vec![Atom::word("pull"), s, Atom::Int(now), Atom::Int(0)])
                }
            };
            Some((kind, Some(command), sid))
        }
    }
}

/// The read's command: its stream minted, its captures sighted and linked
/// under their own keys, its own bytes asked. A refused open's
/// command is begun here, its references set after: none is returned.
fn read_open(
    port: &mut CellPort,
    batch: &[RetainedEffect],
    at: usize,
    now: i64,
) -> (Option<Vec<Atom>>, Sid) {
    let mut store = Atom::word("cell");
    let mut keys = Vec::new();
    let mut own = 0;
    let mut refs = None;
    let sid = port.mint();
    for effect in &batch[at..] {
        match effect {
            RetainedEffect::Opened { owner, store: lent, instance, .. } => {
                store = store_atom(*lent);
                port.instances.insert(*instance, *lent);
                port.streams.insert(*owner, StreamBook { sid, keys: Vec::new() });
            }
            RetainedEffect::Refused { references, own_bytes, .. } => {
                refs = Some(i64::from(*references));
                own = int(*own_bytes);
            }
            RetainedEffect::Captured { version, .. } => {
                keys.push(Atom::Int(port.version(*version, 0)));
            }
            RetainedEffect::OwnCharged { bytes, .. } => own = int(*bytes),
            RetainedEffect::Retired { .. }
            | RetainedEffect::Freed { .. }
            | RetainedEffect::Edited { .. }
            | RetainedEffect::StoreDropped { .. }
            | RetainedEffect::Returned { .. }
            | RetainedEffect::Revoked { .. }
            | RetainedEffect::Ended { .. }
            | RetainedEffect::Asked { .. }
            | RetainedEffect::Pulled { .. } => {}
        }
    }
    let command = vec![
        Atom::word("read_open"),
        Atom::Int(sid),
        Atom::Int(0),
        store,
        Atom::Tuple(keys),
        Atom::Int(own),
        Atom::Int(now),
        Atom::Int(0),
        Atom::Int(0),
    ];
    if let Some(refs) = refs {
        port.oracle.begin(command);
        port.oracle.set_pending_refs(refs);
        return (None, sid);
    }
    (Some(command), sid)
}

/// A death the cause register names: a reap or an eviction.
fn is_reap(effect: &RetainedEffect) -> bool {
    matches!(
        effect,
        RetainedEffect::Retired { cause: RetiredCause::Expiry | RetiredCause::Eviction, .. }
    )
}

/// A store write's version and its key: a `Retired` or an `Edited`.
fn written(effect: &RetainedEffect) -> Option<(EffectKey, u64)> {
    match *effect {
        RetainedEffect::Retired { version, key_hash, .. }
        | RetainedEffect::Edited { version, key_hash, .. } => Some((version, key_hash)),
        RetainedEffect::Freed { .. }
        | RetainedEffect::StoreDropped { .. }
        | RetainedEffect::Opened { .. }
        | RetainedEffect::Refused { .. }
        | RetainedEffect::Captured { .. }
        | RetainedEffect::OwnCharged { .. }
        | RetainedEffect::Returned { .. }
        | RetainedEffect::Revoked { .. }
        | RetainedEffect::Ended { .. }
        | RetainedEffect::Asked { .. }
        | RetainedEffect::Pulled { .. } => None,
    }
}

/// A document's record beside its body's effect in the batch: its shell.
fn is_shell(version: EffectKey, key_hash: u64, bodies: &BTreeSet<u64>) -> bool {
    version.arena == ArenaKind::Record && bodies.contains(&key_hash)
}

fn written_store(effect: &RetainedEffect) -> Option<Atom> {
    match effect {
        RetainedEffect::Retired { version, .. } | RetainedEffect::Edited { version, .. } => {
            Some(store_atom(version.store))
        }
        RetainedEffect::StoreDropped { store, .. } => Some(store_atom(*store)),
        RetainedEffect::Freed { .. }
        | RetainedEffect::Opened { .. }
        | RetainedEffect::Refused { .. }
        | RetainedEffect::Captured { .. }
        | RetainedEffect::OwnCharged { .. }
        | RetainedEffect::Returned { .. }
        | RetainedEffect::Revoked { .. }
        | RetainedEffect::Ended { .. }
        | RetainedEffect::Asked { .. }
        | RetainedEffect::Pulled { .. } => None,
    }
}

fn owner_of(effect: &RetainedEffect) -> Option<EffectOwner> {
    match effect {
        RetainedEffect::Opened { owner, .. }
        | RetainedEffect::Captured { owner, .. }
        | RetainedEffect::OwnCharged { owner, .. }
        | RetainedEffect::Returned { owner, .. }
        | RetainedEffect::Revoked { owner }
        | RetainedEffect::Ended { owner, .. }
        | RetainedEffect::Asked { owner }
        | RetainedEffect::Pulled { owner } => Some(*owner),
        RetainedEffect::Freed { body: FreedBody::Own(owner), .. } => Some(*owner),
        RetainedEffect::Freed { body: FreedBody::Version(_), .. }
        | RetainedEffect::Retired { .. }
        | RetainedEffect::Edited { .. }
        | RetainedEffect::StoreDropped { .. }
        | RetainedEffect::Refused { .. } => None,
    }
}

/// A retirement's cause, as the model's word: the register's, or for a
/// command's own retirement the scenario's ledger, whose last command of
/// the key overwrote, edited or deleted it; else red.
fn cause_word(cause: RetiredCause, ledger: Option<Option<Cause>>, miss: &mut bool) -> &'static str {
    match cause {
        RetiredCause::Expiry => Cause::Expiry.word(),
        RetiredCause::Eviction => Cause::Eviction.word(),
        RetiredCause::Step => match ledger {
            Some(Some(cause @ (Cause::Overwrite | Cause::Edit | Cause::Delete))) => cause.word(),
            Some(Some(Cause::Expiry | Cause::Eviction) | None) | None => {
                *miss = true;
                Cause::Overwrite.word()
            }
        },
    }
}

/// `Retired`: the version sighted with the bytes its free releases, then
/// its `unlink`.
fn retired(
    port: &mut CellPort,
    version: EffectKey,
    bytes: u64,
    held: bool,
    cause: &str,
) -> Vec<Effect> {
    let vid = port.version(version, bytes);
    let store = store_atom(version.store);
    let alloc = Effect::Alloc {
        vid,
        kind: super::oracle::VKind::Value,
        store,
        size: int(bytes),
        owner: None,
    };
    vec![alloc, Effect::Unlink { vid, cause: cause.to_owned(), held }]
}

/// `Freed`: in the store its instance is of; the version's epoch ends.
fn freed(port: &mut CellPort, body: FreedBody, at: u64, bad: &mut Vec<String>) -> Vec<Effect> {
    let store = port.instances.get(&at).map_or(Atom::word("cell"), |lent| store_atom(*lent));
    let vid = match body {
        FreedBody::Version(key) => {
            port.versions.get(&key).copied().unwrap_or_else(|| port.version(key, 0))
        }
        FreedBody::Own(owner) => {
            let sid = port.stream_of(owner, bad);
            port.own.get(&sid).copied().unwrap_or(-1)
        }
    };
    port.end_epoch(vid);
    vec![Effect::Free { vid, store }]
}

/// One engine effect as the model's: none, one or more of its kinds.
fn translate(
    port: &mut CellPort,
    effect: &RetainedEffect,
    open: &Open,
    (ledger, bodies): (&BTreeMap<u64, Option<Cause>>, &BTreeSet<u64>),
    (bad, ledger_miss): (&mut Vec<String>, &mut bool),
) -> Vec<Effect> {
    let sid =
        |port: &mut CellPort, owner: EffectOwner, bad: &mut Vec<String>| port.stream_of(owner, bad);
    match *effect {
        RetainedEffect::Retired { version, bytes, held, cause, key_hash } => {
            let cause = cause_word(cause, ledger.get(&key_hash).copied(), ledger_miss);
            if is_shell(version, key_hash, bodies) {
                port.shell(key_hash, held, cause, bad);
            }
            let effects = retired(port, version, bytes, held, cause);
            let vid = port.versions.get(&version).copied();
            if vid.is_some() && port.links.get(&(version.store, key_hash)).copied() == vid {
                port.links.remove(&(version.store, key_hash));
            }
            effects
        }
        RetainedEffect::Freed { body, at } => freed(port, body, at, bad),
        RetainedEffect::Edited { version, bytes, key_hash } => {
            // An edit goes through the table's `Unheld`: the oracle judges
            // whether the books name it.
            if is_shell(version, key_hash, bodies) {
                port.shell(key_hash, false, Cause::Edit.word(), bad);
            }
            let vid = port.version(version, bytes);
            vec![Effect::Edit { vid, size: int(bytes) }]
        }
        RetainedEffect::StoreDropped { store, instance } => {
            let atom = store_atom(store);
            let vids = port.oracle.present_in(&atom);
            for &vid in &vids {
                port.end_epoch(vid);
            }
            port.versions.retain(|key, _| key.instance != instance);
            port.links.retain(|_, vid| !vids.contains(vid));
            vec![Effect::ArenaDrop { store: atom, vids }]
        }
        RetainedEffect::Opened { owner, .. } => vec![Effect::Admit { sid: sid(port, owner, bad) }],
        RetainedEffect::Refused { .. } => vec![Effect::Refuse { sid: open.sid.unwrap_or(-1) }],
        RetainedEffect::Captured { owner, version, key_hash } => {
            if let Some(book) = port.streams.get_mut(&owner) {
                book.keys.push(key_hash);
            }
            port.book(version, key_hash);
            Vec::new()
        }
        RetainedEffect::OwnCharged { owner, bytes } => {
            let s = sid(port, owner, bad);
            let vid = port.mint();
            port.own.insert(s, vid);
            let store = port.oracle_store_of(s);
            vec![Effect::Alloc {
                vid,
                kind: super::oracle::VKind::Private,
                store,
                size: int(bytes),
                owner: Some(s),
            }]
        }
        RetainedEffect::Returned { owner, version } => {
            let s = sid(port, owner, bad);
            let vid = port.held_by(s, version);
            vec![Effect::Return { sid: s, vid }]
        }
        RetainedEffect::Revoked { owner } => vec![Effect::Doom { sid: sid(port, owner, bad) }],
        RetainedEffect::Ended { owner, .. } => vec![Effect::End { sid: sid(port, owner, bad) }],
        RetainedEffect::Asked { owner } => vec![Effect::Ask { sid: sid(port, owner, bad) }],
        RetainedEffect::Pulled { owner } => {
            let s = sid(port, owner, bad);
            port.oracle.named_of(s).into_iter().map(|vid| Effect::Read { sid: s, vid }).collect()
        }
    }
}

impl CellPort {
    /// A capture's key booked to its version: a key booked to
    /// another version not yet unlinked is a retirement the log missed.
    fn book(&mut self, version: EffectKey, key_hash: u64) {
        let vid = self.version(version, 0);
        let link = (version.store, key_hash);
        if let Some(&booked) = self.links.get(&link)
            && booked != vid
        {
            let text = format!(
                "a capture of key {key_hash:#x} names version {vid}, the key booked to {booked} \
                 not yet unlinked: a retirement the log missed"
            );
            self.oracle_violation(&text);
        }
        self.links.insert(link, vid);
    }

    /// A document's shell, its record retired or rewritten beside its body:
    /// judged as a version, counted out of the pairs; held, it is red, as no
    /// hold names a record whose body is apart.
    fn shell(&mut self, key_hash: u64, held: bool, cause: &str, bad: &mut Vec<String>) {
        if held {
            bad.push(format!("the shell of key {key_hash:#x} retired held: no hold names it"));
        }
        let pair = format!("[{},{cause}]", if held { "held" } else { "unheld" });
        *self.shells.entry(pair).or_insert(0) += 1;
    }

    /// The store a stream's own bytes lie in: its open's.
    fn oracle_store_of(&self, sid: Sid) -> Atom {
        self.oracle.stream_store(sid).unwrap_or_else(|| Atom::word("cell"))
    }
}
