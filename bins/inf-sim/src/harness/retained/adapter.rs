//! The engine's side of the port (DRR REPLY-BYTES-oracle §1.3, §1.4): a
//! drained batch, one engine step, read as the model's steps. The step's
//! kind comes from the call site's `RetainedStep`; a cap's victim and a
//! reap inside an engine step are cut out as steps of their own and compare
//! no counts (§1.3 (2), (3)). Versions are a `VersionKey` and an epoch, the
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
    EffectKey, EffectOwner, FreedBody, Lent, MAX_VAL_LEN, RetainedEffect, RetainedRead,
    RetiredCause,
};

use super::oracle::{Atom, Config, Effect, Oracle, Seen, Sid, Vid};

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
    owners: BTreeMap<EffectOwner, Sid>,
    own: BTreeMap<Sid, Vid>,
    next: i64,
    reported: usize,
    evicted: u64,
    expired: u64,
}

/// The engine-fed port over every cell of a run.
#[derive(Default)]
pub(crate) struct Port {
    cells: BTreeMap<u16, CellPort>,
    /// The cause a command's retirement of a key carries, by its key hash:
    /// the scenario's ledger (§1.7), `overwrite`, `delete` or `edit`.
    pub(crate) ledger: BTreeMap<u64, &'static str>,
    pub(crate) violations: Vec<String>,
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

/// Which effects a step's kind carries (§1.3's table): no wildcard arm, so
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
            owners: BTreeMap::new(),
            own: BTreeMap::new(),
            next: 0,
            reported: 0,
            evicted: read.evicted_keys,
            expired: read.expired_keys,
        }
    }

    fn mint(&mut self) -> i64 {
        self.next += 1;
        self.next
    }

    /// A version's port id: its key's current epoch, or minted at its first
    /// sighting with `bytes` (§1.4).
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
    /// holds, never by the key's epoch alone (RV-RBO-12).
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
    }

    fn sid(&mut self, owner: EffectOwner) -> Option<Sid> {
        self.owners.get(&owner).copied()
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
        let now = int(read.stall_ms);
        let mut bad = Vec::new();
        check_causes(port, batch, read, &mut bad);
        if step == RetainedStep::Iteration && !batch.is_empty() {
            // FB16: a batch no step drained, judged as a writer's and red,
            // as only `m45-reply-retained` arms the log (OQ-5).
            bad.push("retained_steps_unattributed: a batch no step drained".to_owned());
        }
        let pulled = batch.iter().any(|e| matches!(e, RetainedEffect::Pulled { .. }));
        let mut open: Option<Open> = None;
        let mut ledger_miss = false;
        for (at, effect) in batch.iter().enumerate() {
            let next = boundary(port, step, batch, at, effect, open.as_ref(), now);
            if let Some((kind, command, sid)) = next {
                if open.is_some() {
                    port.oracle.end(None);
                }
                if let Some(command) = command {
                    port.oracle.begin(command);
                }
                open = Some(Open { kind, sid, ended: false });
            }
            let current = open.get_or_insert(Open { kind: Kind::Write, sid: None, ended: false });
            if matches!(effect, RetainedEffect::Ended { .. }) {
                current.ended = true;
            }
            if !carried(current.kind, effect, current.ended) {
                bad.push(format!("a {:?} step's batch carries {effect:?}", current.kind));
            }
            let effects = translate(port, effect, current, &self.ledger, &mut ledger_miss);
            port.oracle.observe(&effects);
        }
        if ledger_miss {
            bad.push(
                "a command's retirement names a key no command of the scenario named".to_owned(),
            );
        }
        if open.is_none() {
            // An empty turn: the model's turn that freed nothing (RV-RBO-10).
            if step != RetainedStep::ReleaseTurn {
                return;
            }
            port.oracle.begin(vec![Atom::word("maintain")]);
        }
        if let Some(Open { kind: Kind::Pull, sid: Some(sid), ended: true }) = open
            && !pulled
            && step == RetainedStep::Pull
        {
            // A serve that lost its source: the model's learner, answered Released.
            let released = Effect::Answer {
                sid,
                what: "Released".to_owned(),
                cause: Some("released".to_owned()),
            };
            port.oracle.observe(&[released]);
        }
        let seen = port.seen(read);
        port.oracle.end(Some(&seen));
        for text in bad {
            port.oracle_violation(&text);
        }
        for (letter, tick, text) in &port.oracle.violations[port.reported..] {
            self.violations.push(format!("cell {} step {tick}: {}: {text}", cell.0, letter.name()));
        }
        port.reported = port.oracle.violations.len();
    }
}

impl CellPort {
    fn oracle_violation(&mut self, text: &str) {
        self.oracle.violations.push((
            super::oracle::Letter::X,
            self.oracle.tick(),
            text.to_owned(),
        ));
    }
}

/// RV-RBO2-04: the distinct keys retired for eviction and for expiry equal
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
                RetainedStep::Last => (
                    Kind::Pull,
                    vec![Atom::word("pull"), s, Atom::Int(now), Atom::Int(0), Atom::Int(1)],
                ),
                RetainedStep::Pull
                | RetainedStep::Command
                | RetainedStep::ExpirySlice
                | RetainedStep::EvictionSlice
                | RetainedStep::ReleaseTurn
                | RetainedStep::Iteration => (
                    Kind::Pull,
                    vec![Atom::word("pull"), s, Atom::Int(now), Atom::Int(0), Atom::Int(0)],
                ),
            };
            Some((kind, Some(command), sid))
        }
    }
}

/// The read's command: its stream minted, its captures sighted and linked
/// under their own keys, its own bytes asked (§1.4). A refused open's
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
                port.owners.insert(*owner, sid);
            }
            RetainedEffect::Refused { references, own_bytes, .. } => {
                refs = Some(i64::from(*references));
                own = int(*own_bytes);
            }
            RetainedEffect::Captured { version, .. } => {
                keys.push(Atom::Int(port.version(*version, 0)))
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
/// command's own retirement the scenario's ledger (a miss is red).
fn cause_word(cause: RetiredCause, ledger: Option<&'static str>, miss: &mut bool) -> &'static str {
    match cause {
        RetiredCause::Expiry => "expiry",
        RetiredCause::Eviction => "eviction",
        RetiredCause::Step => ledger.unwrap_or_else(|| {
            *miss = true;
            "overwrite"
        }),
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
fn freed(port: &mut CellPort, body: FreedBody, at: u64) -> Vec<Effect> {
    let store = port.instances.get(&at).map_or(Atom::word("cell"), |lent| store_atom(*lent));
    let vid = match body {
        FreedBody::Version(key) => {
            port.versions.get(&key).copied().unwrap_or_else(|| port.version(key, 0))
        }
        FreedBody::Own(owner) => {
            let sid = port.sid(owner).unwrap_or(-1);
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
    ledger: &BTreeMap<u64, &'static str>,
    ledger_miss: &mut bool,
) -> Vec<Effect> {
    let sid = |port: &mut CellPort, owner: EffectOwner| port.sid(owner).unwrap_or(-1);
    match *effect {
        RetainedEffect::Retired { version, bytes, held, cause, key_hash } => {
            let cause = cause_word(cause, ledger.get(&key_hash).copied(), ledger_miss);
            retired(port, version, bytes, held, cause)
        }
        RetainedEffect::Freed { body, at } => freed(port, body, at),
        RetainedEffect::Edited { version, bytes } => {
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
            vec![Effect::ArenaDrop { store: atom, vids }]
        }
        RetainedEffect::Opened { owner, .. } => vec![Effect::Admit { sid: sid(port, owner) }],
        RetainedEffect::Refused { .. } => vec![Effect::Refuse { sid: open.sid.unwrap_or(-1) }],
        RetainedEffect::Captured { .. } => Vec::new(),
        RetainedEffect::OwnCharged { owner, bytes } => {
            let s = sid(port, owner);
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
            let s = sid(port, owner);
            let vid = port.held_by(s, version);
            vec![Effect::Return { sid: s, vid }]
        }
        RetainedEffect::Revoked { owner } => vec![Effect::Doom { sid: sid(port, owner) }],
        RetainedEffect::Ended { owner, .. } => vec![Effect::End { sid: sid(port, owner) }],
        RetainedEffect::Asked { owner } => vec![Effect::Ask { sid: sid(port, owner) }],
        RetainedEffect::Pulled { owner } => {
            let s = sid(port, owner);
            port.oracle.named_of(s).into_iter().map(|vid| Effect::Read { sid: s, vid }).collect()
        }
    }
}

impl CellPort {
    /// The store a stream's own bytes lie in: its open's.
    fn oracle_store_of(&self, sid: Sid) -> Atom {
        self.oracle.stream_store(sid).unwrap_or_else(|| Atom::word("cell"))
    }
}
