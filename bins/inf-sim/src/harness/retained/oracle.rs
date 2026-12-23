//! The port of the retained account model's `Oracle` (ADR-0229 A2):
//! ground truth kept apart from the store. It
//! reads the command a step was given and the effects the cell reported, keeps
//! its own books, and of the cell reads five counts and the queue's ids to
//! compare them. Its letters and names are the model's; every violation is
//! kept, as the model's oracle keeps them. A method here is the
//! model method of the same name, so a reader holds the two side by side.

use std::collections::{BTreeMap, BTreeSet};

/// A version id, the model's or one the adapter mints.
pub(crate) type Vid = i64;
/// A stream id, never reused in a run.
pub(crate) type Sid = i64;

/// A token of a command or a store: the model's values, as its trace spells them.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Atom {
    None,
    Int(i64),
    Word(String),
    Tuple(Vec<Atom>),
}

impl Atom {
    fn is(&self, value: i64) -> bool {
        *self == Atom::Int(value)
    }

    fn truthy(&self) -> bool {
        match self {
            Atom::None => false,
            Atom::Int(value) => *value != 0,
            Atom::Word(text) => !text.is_empty(),
            Atom::Tuple(items) => !items.is_empty(),
        }
    }

    fn int(&self) -> i64 {
        match self {
            Atom::Int(value) => *value,
            Atom::None | Atom::Word(_) | Atom::Tuple(_) => 0,
        }
    }

    pub(crate) fn word(text: &str) -> Atom {
        Atom::Word(text.to_owned())
    }
}

/// The oracle's letters, each a property (family.py's `RETAINED` names them).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Letter {
    // Alphabetical, so a sorted verdict reads as the model's.
    B,
    F,
    H,
    L,
    M,
    O,
    P,
    R,
    T,
    V,
    W,
    X,
}

impl Letter {
    #[cfg(test)]
    pub(crate) fn of(c: char) -> Option<Letter> {
        Some(match c {
            'B' => Letter::B,
            'R' => Letter::R,
            'F' => Letter::F,
            'O' => Letter::O,
            'X' => Letter::X,
            'T' => Letter::T,
            'V' => Letter::V,
            'M' => Letter::M,
            'W' => Letter::W,
            'H' => Letter::H,
            'P' => Letter::P,
            'L' => Letter::L,
            _ => return None,
        })
    }

    /// The property's name, as a record cites it.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Letter::B => "retained.bound",
            Letter::R => "retained.no_stale_read",
            Letter::F => "retained.freeable",
            Letter::O => "retained.own_result",
            Letter::V => "retained.order",
            Letter::M => "retained.maintain_turn",
            Letter::W => "retained.step_frees",
            Letter::H => "retained.writer_returns_none",
            Letter::X => "retained.counters",
            Letter::T => "retained.typed_free",
            Letter::L => "retained.reference_cap_stalled_only",
            Letter::P => "retained.reader_step_spares_live",
        }
    }
}

/// A version's kind of bytes.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "S3's cold buffer, read from the model's traces alone until S3 pushes it"
    )
)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VKind {
    /// A stored value's version.
    Value,
    /// A read's own bytes.
    Private,
    /// A write's own result.
    Result,
    /// A cold value's buffer (S3's `refill`): no rule of this port reads it
    /// but that it is not a value.
    Cold,
}

impl VKind {
    #[cfg(test)]
    pub(crate) fn of(word: &str) -> Option<VKind> {
        match word {
            "value" => Some(VKind::Value),
            "private" => Some(VKind::Private),
            "result" => Some(VKind::Result),
            "cold" => Some(VKind::Cold),
            _ => None,
        }
    }
}

/// A stream's kind, from its command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SKind {
    Read,
    Own,
    Snap,
}

/// One effect the cell reported, its kind and the fields the oracle reads.
/// S3's and S4's kinds come from the model's traces alone until their
/// slices push them.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "S3's and S4's kinds, built by the trace reader alone until their slices"
    )
)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Effect {
    Alloc { vid: Vid, kind: VKind, store: Atom, size: i64, owner: Option<Sid> },
    Link { vid: Vid, store: Atom, key: Atom },
    Unlink { vid: Vid, cause: String, held: bool },
    Edit { vid: Vid, size: i64 },
    Free { vid: Vid, store: Atom },
    ArenaDrop { store: Atom, vids: Vec<Vid> },
    Ask { sid: Sid },
    Admit { sid: Sid },
    ChargeResult { sid: Sid },
    Refuse { sid: Sid },
    Read { sid: Sid, vid: Vid },
    Refill { sid: Sid, vid: Vid },
    Grow { sid: Sid, vid: Vid, size: i64 },
    DropCopy { sid: Sid, vid: Vid },
    Scan { sid: Sid, store: Atom },
    VisitEnd { sid: Sid },
    Answer { sid: Sid, what: String, cause: Option<String> },
    Doom { sid: Sid },
    Return { sid: Sid, vid: Vid },
    End { sid: Sid },
}

/// The configuration the oracle reads, in the model's units.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Config {
    pub(crate) max_value: i64,
    pub(crate) retained_cap: i64,
    pub(crate) result_cap: i64,
    pub(crate) holder_cap: i64,
    pub(crate) ref_bytes: i64,
    pub(crate) releases_per_turn: i64,
    pub(crate) charge_floor: i64,
    pub(crate) stall: i64,
    pub(crate) reserve: i64,
}

impl Default for Config {
    /// The model's `Config`, the "ratio" configuration.
    fn default() -> Config {
        Config {
            max_value: 16,
            retained_cap: 128,
            result_cap: 64,
            holder_cap: 12,
            ref_bytes: 1,
            releases_per_turn: 4,
            charge_floor: 1,
            stall: 2,
            reserve: 2,
        }
    }
}

/// What the oracle reads of the cell at a step's end: the five counts
/// (retained, kept, holder, result, reserve), `None` where the cell keeps no
/// such counter, and the Queued ids, oldest first.
#[derive(Clone, Debug)]
pub(crate) struct Seen {
    pub(crate) counts: [Option<i64>; 5],
    pub(crate) queue: Vec<Vid>,
}

struct Stream {
    conn: Atom,
    store: Atom,
    named: BTreeMap<Vid, i64>,
    last_pull: i64,
    seq: i64,
    first: bool,
    doomed: bool,
    copying: bool,
    asked: bool,
    membership: Option<i64>,
}

struct Pending {
    sid: Sid,
    conn: Atom,
    store: Atom,
    named: Vec<Vid>,
    now: i64,
    membership: bool,
    copying: bool,
}

/// A violation: its letter, its step, the oracle's text.
pub(crate) type Violation = (Letter, i64, String);

/// The model's `Oracle`, ported.
pub(crate) struct Oracle {
    config: Config,
    bytes: BTreeMap<Vid, i64>,
    kind: BTreeMap<Vid, VKind>,
    owner: BTreeMap<Vid, Option<Sid>>,
    store_of: BTreeMap<Vid, Atom>,
    present: BTreeSet<Vid>,
    linked: BTreeMap<(Atom, Atom), Vid>,
    retained: BTreeMap<Vid, i64>,
    namers: BTreeMap<Vid, BTreeSet<Sid>>,
    queued_at: BTreeMap<Vid, i64>,
    fresh: BTreeMap<Vid, i64>,
    touched: BTreeMap<Vid, i64>,
    retired_at: BTreeMap<Vid, i64>,
    streams: BTreeMap<Sid, Stream>,
    kinds: BTreeMap<Sid, SKind>,
    keyset_ver: BTreeMap<Atom, i64>,
    conn_of: BTreeMap<Sid, Atom>,
    expected_cause: BTreeMap<Sid, String>,
    result: i64,
    holder: i64,
    total: i64,
    kept: i64,
    reserve: i64,
    tick: i64,
    seq: i64,
    retires: i64,
    now: i64,
    pub(crate) violations: Vec<Violation>,
    pub(crate) stats: BTreeMap<String, i64>,
    // The step's state (`_reset_step`).
    command: Vec<Atom>,
    lent: Option<Atom>,
    pending: Option<Pending>,
    pending_refs: i64,
    allow: i64,
    entered: Option<i64>,
    cap_frees: i64,
    inline_due: Option<Vid>,
    own_due: BTreeMap<Vid, Sid>,
    store_effect: bool,
    refused: bool,
    admitted: bool,
    charged: BTreeSet<Sid>,
    maintain_frees: Vec<i64>,
    maintain_owed: bool,
    step_returns: i64,
    step_ends: i64,
    step_dooms: i64,
    grow_due: Option<(Vid, i64)>,
    drop_due: Option<Vid>,
    visit_end_due: Option<Sid>,
    pending_private: i64,
    flushed: BTreeSet<Atom>,
    keys_before: BTreeMap<Atom, BTreeSet<Atom>>,
}

const WRITERS: [&str; 5] = ["write", "delete", "flush", "write_open", "maintain"];

fn bump(stats: &mut BTreeMap<String, i64>, key: &str, by: impl Into<i64>) {
    *stats.entry(key.to_owned()).or_insert(0) += by.into();
}

impl Oracle {
    pub(crate) fn new(config: Config) -> Oracle {
        let mut oracle = Oracle {
            config,
            bytes: BTreeMap::new(),
            kind: BTreeMap::new(),
            owner: BTreeMap::new(),
            store_of: BTreeMap::new(),
            present: BTreeSet::new(),
            linked: BTreeMap::new(),
            retained: BTreeMap::new(),
            namers: BTreeMap::new(),
            queued_at: BTreeMap::new(),
            fresh: BTreeMap::new(),
            touched: BTreeMap::new(),
            retired_at: BTreeMap::new(),
            streams: BTreeMap::new(),
            kinds: BTreeMap::new(),
            keyset_ver: BTreeMap::new(),
            conn_of: BTreeMap::new(),
            expected_cause: BTreeMap::new(),
            result: 0,
            holder: 0,
            total: 0,
            kept: 0,
            reserve: 0,
            tick: 0,
            seq: 0,
            retires: 0,
            now: 0,
            violations: Vec::new(),
            stats: BTreeMap::new(),
            command: Vec::new(),
            lent: None,
            pending: None,
            pending_refs: 0,
            allow: 0,
            entered: None,
            cap_frees: 0,
            inline_due: None,
            own_due: BTreeMap::new(),
            store_effect: false,
            refused: false,
            admitted: false,
            charged: BTreeSet::new(),
            maintain_frees: Vec::new(),
            maintain_owed: false,
            step_returns: 0,
            step_ends: 0,
            step_dooms: 0,
            grow_due: None,
            drop_due: None,
            visit_end_due: None,
            pending_private: 0,
            flushed: BTreeSet::new(),
            keys_before: BTreeMap::new(),
        };
        oracle.reset_step(vec![Atom::word("none")]);
        oracle
    }

    /// The cell's retained cap and turn count as the harness set them:
    /// between steps, with the account empty, which the engine's setters
    /// assert, so no version is judged by two caps.
    pub(crate) fn set_limits(&mut self, retained_cap: i64, releases_per_turn: i64) {
        self.config.retained_cap = retained_cap;
        self.config.releases_per_turn = releases_per_turn;
    }

    /// The oracle's step number.
    pub(crate) fn tick(&self) -> i64 {
        self.tick
    }

    // ---- helpers --------------------------------------------------------------------

    fn fail(&mut self, letter: Letter, text: String) {
        self.violations.push((letter, self.tick, text));
    }

    fn name(&self) -> &str {
        match self.command.first() {
            Some(Atom::Word(name)) => name,
            _ => "",
        }
    }

    fn arg(&self, at: usize) -> &Atom {
        self.command.get(at).unwrap_or(&Atom::None)
    }

    fn named(&self, vid: Vid) -> bool {
        self.namers.get(&vid).is_some_and(|set| !set.is_empty())
    }

    fn kind_is(&self, vid: Vid, kind: VKind) -> bool {
        self.kind.get(&vid) == Some(&kind)
    }

    fn bytes_of(&self, vid: Vid) -> i64 {
        self.bytes.get(&vid).copied().unwrap_or(0)
    }

    fn charge(&self, vid: Vid) -> i64 {
        self.bytes_of(vid).max(self.config.charge_floor)
    }

    fn eligible(&self) -> Vec<Vid> {
        self.retained
            .keys()
            .copied()
            .filter(|&v| {
                !self.named(v) && Some(v) != self.inline_due && !self.kind_is(v, VKind::Private)
            })
            .collect()
    }

    fn held(&self) -> Vec<Vid> {
        self.retained.keys().copied().filter(|&v| self.named(v)).collect()
    }

    fn refs(&self, sid: Sid) -> i64 {
        if self.kinds.get(&sid) != Some(&SKind::Read) {
            return 0;
        }
        let stream = &self.streams[&sid];
        stream.named.iter().filter(|(v, _)| self.kind_is(**v, VKind::Value)).map(|(_, n)| *n).sum()
    }

    fn stale_key(&self, sid: Sid) -> (i64, i64) {
        let stream = &self.streams[&sid];
        (stream.last_pull, stream.seq)
    }

    fn keys(&self) -> BTreeMap<Atom, BTreeSet<Atom>> {
        let mut keys: BTreeMap<Atom, BTreeSet<Atom>> = BTreeMap::new();
        for (store, key) in self.linked.keys() {
            keys.entry(store.clone()).or_default().insert(key.clone());
        }
        keys
    }

    fn reset_step(&mut self, command: Vec<Atom>) {
        self.command = command;
        self.lent = self.lent_store();
        self.pending = None;
        self.pending_refs = 0;
        self.allow = 0;
        self.entered = None;
        self.cap_frees = 0;
        self.inline_due = None;
        self.own_due.clear();
        self.store_effect = false;
        self.refused = false;
        self.admitted = false;
        self.charged.clear();
        self.maintain_frees.clear();
        self.maintain_owed = false;
        self.step_returns = 0;
        self.step_ends = 0;
        self.step_dooms = 0;
        self.grow_due = None;
        self.drop_due = None;
        self.visit_end_due = None;
        self.pending_private = 0;
        self.flushed.clear();
        self.keys_before = self.keys();
    }

    fn close_substep(&mut self) {
        if let Some(entered) = self.entered {
            let least = self.config.charge_floor.max(1);
            let bound = (entered + least - 1).div_euclid(least);
            if self.cap_frees > bound {
                self.fail(
                    Letter::W,
                    format!("{} versions freed for a charge of {entered}", self.cap_frees),
                );
            }
            bump(&mut self.stats, "w_at_bound", bound >= 2 && self.cap_frees == bound);
        }
        if let Some(vid) = self.inline_due {
            self.fail(Letter::T, format!("unheld version {vid} was not freed inline"));
        }
        self.entered = None;
        self.cap_frees = 0;
        self.inline_due = None;
    }

    fn enter(&mut self, vid: Vid, fresh: i64) {
        self.close_substep();
        let charge = self.charge(vid);
        self.retained.insert(vid, charge);
        self.total += charge;
        self.kept += self.bytes_of(vid);
        self.allow = charge;
        self.entered = Some(charge);
        self.retires += 1;
        self.fresh.insert(vid, fresh);
        self.retired_at.insert(vid, self.retires);
    }

    fn leave(&mut self, vid: Vid) {
        if let Some(charge) = self.retained.remove(&vid) {
            self.total -= charge;
            self.kept -= self.bytes_of(vid);
        }
        self.queued_at.remove(&vid);
        self.fresh.remove(&vid);
        self.retired_at.remove(&vid);
    }

    fn lent_store(&self) -> Option<Atom> {
        match self.name() {
            "write" | "delete" | "flush" => Some(self.arg(1).clone()),
            "read_open" | "write_open" | "snapshot_open" => Some(self.arg(3).clone()),
            "pull" | "private_next" | "copy_grow" => {
                self.streams.get(&self.arg(1).int()).map(|stream| stream.store.clone())
            }
            _ => None,
        }
    }

    fn check_bounds(&mut self) {
        let config = self.config;
        if self.total > config.retained_cap + self.allow {
            let text = format!(
                "retained {} over cap {} + {}",
                self.total, config.retained_cap, self.allow
            );
            self.fail(Letter::B, text);
        }
        if self.holder > config.holder_cap {
            self.fail(
                Letter::B,
                format!("references {} over cap {}", self.holder, config.holder_cap),
            );
        }
        if self.reserve > config.reserve {
            let text = format!(
                "write rows' snapshot holds {} over the reserve {}",
                self.reserve, config.reserve
            );
            self.fail(Letter::B, text);
        }
        if self.result > config.result_cap {
            self.fail(
                Letter::O,
                format!("own results {} over cap {}", self.result, config.result_cap),
            );
        }
    }

    fn own_end(&self, sid: Sid, stream: &Stream) -> bool {
        match self.name() {
            "pull" => self.arg(1).is(sid) && self.arg(3).truthy(),
            "cancel" => self.arg(1).is(sid),
            "conn_close" => *self.arg(1) == stream.conn,
            _ => false,
        }
    }

    // ---- a step ---------------------------------------------------------------------

    pub(crate) fn begin(&mut self, command: Vec<Atom>) {
        self.tick += 1;
        self.reset_step(command);
        match self.name() {
            "read_open" | "write_open" | "snapshot_open" => self.begin_open(),
            "pull" => {
                let (sid, now) = (self.arg(1).int(), self.arg(2).int());
                self.now = self.now.max(now);
                if self.streams.contains_key(&sid) {
                    let learn = self.must_learn(sid);
                    let stream = self.streams.get_mut(&sid).expect("checked above");
                    stream.last_pull = now;
                    stream.asked = false;
                    if !learn {
                        let named: Vec<Vid> = stream.named.keys().copied().collect();
                        self.stamp(&named, now);
                    }
                }
            }
            "ask" => {
                self.now = self.now.max(self.arg(2).int());
                if let Some(stream) = self.streams.get_mut(&self.arg(1).int()) {
                    stream.asked = true;
                }
            }
            "copy_grow" => {
                let (sid, growth, now) = (self.arg(1).int(), self.arg(2).int(), self.arg(3).int());
                self.begin_visit(sid, growth, now);
            }
            "maintain" => self.maintain_owed = !self.eligible().is_empty(),
            _ => {}
        }
    }

    /// A stream's open: its pending admission, from the command.
    fn begin_open(&mut self) {
        match self.name() {
            "read_open" => {
                let (sid, store, now) = (self.arg(1).int(), self.arg(3).clone(), self.arg(6).int());
                self.now = self.now.max(now);
                let keys = match self.arg(4) {
                    Atom::Tuple(keys) => keys.clone(),
                    Atom::None | Atom::Int(_) | Atom::Word(_) => Vec::new(),
                };
                let named = keys
                    .iter()
                    .filter_map(|k| self.linked.get(&(store.clone(), k.clone())).copied())
                    .filter(|&v| self.kind_is(v, VKind::Value))
                    .collect::<Vec<_>>();
                self.kinds.insert(sid, SKind::Read);
                self.pending_refs = i64::try_from(named.len()).unwrap_or(i64::MAX);
                self.pending_private = self.arg(5).int();
                self.pending = Some(Pending {
                    sid,
                    conn: self.arg(2).clone(),
                    store,
                    named,
                    now,
                    membership: self.arg(7).truthy(),
                    copying: self.arg(8).truthy(),
                });
            }
            "write_open" => {
                let (sid, now) = (self.arg(1).int(), self.arg(8).int());
                self.now = self.now.max(now);
                self.kinds.insert(sid, SKind::Own);
                let (conn, store) = (self.arg(2).clone(), self.arg(3).clone());
                self.pending = Some(Pending {
                    sid,
                    conn,
                    store,
                    named: Vec::new(),
                    now,
                    membership: false,
                    copying: false,
                });
            }
            "snapshot_open" => {
                let (sid, store, now) = (self.arg(1).int(), self.arg(3).clone(), self.arg(5).int());
                self.now = self.now.max(now);
                self.kinds.insert(sid, SKind::Snap);
                let vid = self.linked.get(&(store.clone(), self.arg(4).clone())).copied();
                let named = vid.filter(|&v| self.kind_is(v, VKind::Value)).into_iter().collect();
                let conn = self.arg(2).clone();
                self.pending = Some(Pending {
                    sid,
                    conn,
                    store,
                    named,
                    now,
                    membership: false,
                    copying: false,
                });
            }
            _ => {}
        }
    }

    fn stamp(&mut self, named: &[Vid], now: i64) {
        for &vid in named {
            self.touched.insert(vid, now);
            if self.retained.contains_key(&vid) {
                self.fresh.insert(vid, now);
            }
        }
    }

    fn begin_visit(&mut self, sid: Sid, growth: i64, now: i64) {
        self.now = self.now.max(now);
        let copying = self.streams.get(&sid).is_some_and(|s| s.copying);
        if !copying || self.must_learn(sid) {
            return;
        }
        let stream = self.streams.get_mut(&sid).expect("copying above");
        stream.last_pull = now;
        let named: Vec<Vid> = stream.named.keys().copied().collect();
        self.stamp(&named, now);
        let Some(copy) = named.iter().copied().find(|&v| self.kind_is(v, VKind::Private)) else {
            return;
        };
        if self.bytes_of(copy) + growth > self.config.max_value {
            self.drop_due = Some(copy);
            return;
        }
        let mine = self.retained.get(&copy).copied().unwrap_or(0);
        let over = self.total + (self.bytes_of(copy) + growth).max(self.config.charge_floor)
            - mine
            - self.config.retained_cap;
        if over > 0 && self.reader_room(Some(copy), true) < over {
            self.visit_end_due = Some(sid);
            self.expected_cause.insert(sid, "released".to_owned());
        } else {
            self.grow_due = Some((copy, growth));
        }
    }

    fn reader_room(&self, exclude: Option<Vid>, asked: bool) -> i64 {
        let room: i64 = self.eligible().iter().map(|v| self.retained[v]).sum();
        room + self
            .held()
            .iter()
            .filter(|&&v| Some(v) != exclude && !(asked && self.asked_holder(v)))
            .filter(|&&v| self.now - self.fresh.get(&v).copied().unwrap_or(0) >= self.config.stall)
            .map(|v| self.retained[v])
            .sum::<i64>()
    }

    fn asked_holder(&self, vid: Vid) -> bool {
        self.namers.get(&vid).is_some_and(|set| {
            set.iter().any(|s| self.streams.get(s).is_some_and(|stream| stream.asked))
        })
    }

    /// The effects of the step, in order, each followed by the bounds' check.
    pub(crate) fn observe(&mut self, effects: &[Effect]) {
        for effect in effects {
            self.on(effect);
            self.check_bounds();
        }
    }

    fn on(&mut self, effect: &Effect) {
        match effect {
            Effect::Alloc { vid, kind, store, size, owner } => {
                self.on_alloc(*vid, *kind, store, *size, *owner)
            }
            Effect::Link { vid, store, key } => {
                self.linked.insert((store.clone(), key.clone()), *vid);
                self.store_effect = true;
            }
            Effect::Unlink { vid, cause, held } => self.on_unlink(*vid, cause, *held),
            Effect::Edit { vid, size } => self.on_edit(*vid, *size),
            Effect::Free { vid, store } => self.on_free(*vid, store),
            Effect::ArenaDrop { store, vids } => self.on_arena_drop(store, vids),
            Effect::Ask { sid } => {
                if !self.streams.contains_key(sid) {
                    self.fail(Letter::P, format!("stream {sid} marked Asked, which is not open"));
                }
            }
            Effect::Admit { sid } => self.on_admit(*sid),
            Effect::ChargeResult { sid } => {
                if self.store_effect {
                    self.fail(
                        Letter::O,
                        format!("own result of stream {sid} charged after an effect"),
                    );
                }
                self.charged.insert(*sid);
            }
            Effect::Refuse { sid } => self.on_refuse(*sid),
            Effect::Read { sid, vid } => self.on_read(*sid, *vid),
            Effect::Refill { sid, vid } => {
                if !self.present.contains(vid) || self.must_learn(*sid) {
                    self.fail(Letter::R, format!("stream {sid} refilled a buffer it lost"));
                }
                bump(&mut self.stats, "refills", 1);
            }
            Effect::Grow { sid, vid, size } => self.on_grow(*sid, *vid, *size),
            Effect::DropCopy { sid, vid } => self.on_drop_copy(*sid, *vid),
            Effect::Scan { sid, store } => {
                let ver = self.keyset_ver.get(store).copied().unwrap_or(0);
                if self.streams.get(sid).is_some_and(|stream| stream.membership != Some(ver)) {
                    self.fail(
                        Letter::R,
                        format!("stream {sid} enumerated a key set that changed under it"),
                    );
                }
                bump(&mut self.stats, "scans", 1);
            }
            Effect::VisitEnd { sid } => {
                bump(&mut self.stats, "visit_ends", 1);
                if self.visit_end_due != Some(*sid) {
                    self.fail(
                        Letter::P,
                        format!("the visit of stream {sid} ended its stream, and its growth fit"),
                    );
                }
            }
            Effect::Answer { sid, what, cause } => self.on_answer(*sid, what, cause.as_deref()),
            Effect::Doom { sid } => self.on_doom(*sid),
            Effect::Return { sid, vid } => self.on_return(*sid, *vid),
            Effect::End { sid } => self.on_end(*sid),
        }
    }

    /// A version the adapter sights in the engine: its `alloc`
    /// and its `link` under its own key, outside any step.
    pub(crate) fn sight(&mut self, vid: Vid, store: &Atom, bytes: i64) {
        self.bytes.insert(vid, bytes);
        self.kind.insert(vid, VKind::Value);
        self.owner.insert(vid, None);
        self.store_of.insert(vid, store.clone());
        self.present.insert(vid);
        self.linked.insert((store.clone(), Atom::Int(vid)), vid);
    }

    /// The step's command, which a reap's sub-step resumes.
    pub(crate) fn command(&self) -> &[Atom] {
        &self.command
    }

    /// A refused open's references, which it names and the engine never
    /// captures.
    pub(crate) fn set_pending_refs(&mut self, refs: i64) {
        self.pending_refs = refs;
    }

    /// The versions `sid` holds, by the books.
    pub(crate) fn named_of(&self, sid: Sid) -> Vec<Vid> {
        self.streams.get(&sid).map_or_else(Vec::new, |s| s.named.keys().copied().collect())
    }

    /// The store a stream lies in, while it is open.
    pub(crate) fn stream_store(&self, sid: Sid) -> Option<Atom> {
        self.streams.get(&sid).map(|s| s.store.clone())
    }

    /// The present versions of `store`: what its flush drops.
    pub(crate) fn present_in(&self, store: &Atom) -> Vec<Vid> {
        self.present.iter().copied().filter(|v| self.store_of.get(v) == Some(store)).collect()
    }

    /// The step's end: the work and the turn judged, and the counts compared;
    /// a step cut from an engine step (`cell` none) compares none.
    pub(crate) fn end(&mut self, cell: Option<&Seen>) {
        self.close_substep();
        for (vid, sid) in std::mem::take(&mut self.own_due) {
            self.fail(
                Letter::F,
                format!("stream {sid} ended and its own bytes {vid} were not freed in that step"),
            );
        }
        self.allow = 0;
        self.check_bounds();
        if let Some(cell) = cell {
            self.compare(cell);
        }
        self.check_work();
        if let Some(copy) = self.drop_due {
            self.fail(
                Letter::B,
                format!("copy {copy} was due to be dropped at one maximum value, and was kept"),
            );
        }
        if let Some(sid) = self.visit_end_due.filter(|s| self.streams.contains_key(s)) {
            let text = format!(
                "the visit of stream {sid} did not fit after Queued and stalled versions, \
                 and its stream goes on"
            );
            self.fail(Letter::P, text);
        }
        if self.name() == "maintain" {
            self.check_maintain();
        }
        let after = self.keys();
        let mut stores: BTreeSet<Atom> = after.keys().cloned().collect();
        stores.extend(self.keys_before.keys().cloned());
        stores.extend(self.flushed.iter().cloned());
        for store in stores {
            let same = after.get(&store) == self.keys_before.get(&store)
                || (after.get(&store).is_none_or(BTreeSet::is_empty)
                    && self.keys_before.get(&store).is_none_or(BTreeSet::is_empty));
            if !same || self.flushed.contains(&store) {
                *self.keyset_ver.entry(store).or_insert(0) += 1;
            }
        }
    }

    fn compare(&mut self, cell: &Seen) {
        let ours = [self.total, self.kept, self.holder, self.result, self.reserve];
        let differs =
            cell.counts.iter().zip(ours).any(|(theirs, ours)| theirs.is_some_and(|t| t != ours));
        if differs {
            // `cell_counts`, one token: a canary row names this check alone.
            self.fail(
                Letter::X,
                format!("cell_counts {:?}, bytes that exist {ours:?}", cell.counts),
            );
        }
        let queued: BTreeSet<Vid> = cell.queue.iter().copied().collect();
        if !queued.iter().all(|v| self.retained.contains_key(v)) {
            self.fail(
                Letter::X,
                "the cell's queue names a version that is not retained".to_owned(),
            );
        }
        for &vid in &queued {
            if self.named(vid) {
                self.fail(
                    Letter::V,
                    format!("the cell's queue names version {vid}, which a stream holds"),
                );
            }
        }
        let retained: Vec<Vid> = self.retained.keys().copied().collect();
        for vid in retained {
            if !self.named(vid) && !queued.contains(&vid) {
                self.fail(
                    Letter::F,
                    format!("version {vid} is charged, held by no stream and not Queued"),
                );
            } else if self.kind_is(vid, VKind::Private)
                && self.own_store(vid).is_some_and(|s| self.flushed.contains(&s))
            {
                self.fail(Letter::F, format!("own bytes {vid} charged after their store's flush"));
            }
        }
    }

    fn check_work(&mut self) {
        let name = self.name().to_owned();
        if WRITERS.contains(&name.as_str())
            && (self.step_returns > 0 || self.step_ends > 0 || self.step_dooms > 0)
        {
            let text = format!(
                "a {name} step returned {} holds and ended {} streams",
                self.step_returns,
                self.step_ends + self.step_dooms
            );
            self.fail(Letter::H, text);
        }
        if name == "read_open" {
            if self.step_returns > self.pending_refs || self.step_dooms > self.pending_refs {
                let text = format!(
                    "a capture of {} references returned {} holds and revoked {} streams",
                    self.pending_refs, self.step_returns, self.step_dooms
                );
                self.fail(Letter::H, text);
            }
            bump(&mut self.stats, "ref_returns", self.step_returns);
        }
    }

    fn check_maintain(&mut self) {
        let frees = std::mem::take(&mut self.maintain_frees);
        if self.maintain_owed && frees.is_empty() {
            self.fail(Letter::M, "a turn with a Queued version freed none".to_owned());
        }
        let count = i64::try_from(frees.len()).unwrap_or(i64::MAX);
        if count > self.config.releases_per_turn {
            self.fail(Letter::M, format!("a turn freed {count} versions"));
        }
        let before_last: i64 = frees.iter().rev().skip(1).sum();
        if before_last >= self.config.max_value {
            self.fail(Letter::M, format!("a turn went on after {before_last} bytes"));
        }
        bump(&mut self.stats, "maintain_count_bound", count == self.config.releases_per_turn);
        bump(
            &mut self.stats,
            "maintain_bytes_bound",
            frees.iter().sum::<i64>() >= self.config.max_value,
        );
    }

    // ---- effects --------------------------------------------------------------------

    fn on_alloc(&mut self, vid: Vid, kind: VKind, store: &Atom, size: i64, owner: Option<Sid>) {
        self.bytes.insert(vid, size);
        self.kind.insert(vid, kind);
        self.owner.insert(vid, owner);
        self.store_of.insert(vid, store.clone());
        self.present.insert(vid);
        match kind {
            VKind::Private => {
                let stream = owner.and_then(|o| self.streams.get(&o).map(|s| s.last_pull));
                self.enter(vid, stream.unwrap_or(self.now));
                if let (Some(sid), Some(_)) = (owner, stream) {
                    self.namers.entry(vid).or_default().insert(sid);
                    *self
                        .streams
                        .get_mut(&sid)
                        .expect("found above")
                        .named
                        .entry(vid)
                        .or_insert(0) += 1;
                }
                bump(&mut self.stats, "private_charged", 1);
            }
            VKind::Result => {
                let sid = owner.unwrap_or(-1);
                if !self.charged.contains(&sid) {
                    self.fail(
                        Letter::O,
                        format!("own result of stream {sid} exists before its charge"),
                    );
                }
                if self.store_effect {
                    self.fail(
                        Letter::O,
                        format!("own result of stream {sid} captured after an effect"),
                    );
                }
                self.result += size;
            }
            VKind::Value | VKind::Cold => {}
        }
    }

    fn on_unlink(&mut self, vid: Vid, cause: &str, answer_held: bool) {
        self.store_effect = true;
        if self.refused {
            self.fail(Letter::O, "an effect follows the refusal".to_owned());
        }
        self.linked.retain(|_, linked| *linked != vid);
        if !self.kind_is(vid, VKind::Value) {
            self.close_substep();
            self.inline_due = Some(vid);
            return;
        }
        let held = self.named(vid);
        if answer_held != held {
            let answer = if answer_held { "held" } else { "unheld" };
            self.fail(
                Letter::T,
                format!("{cause} of version {vid} took the answer {answer}, held is {held}"),
            );
        }
        let fresh = self.touched.get(&vid).copied().unwrap_or(self.now);
        self.enter(vid, fresh);
        bump(&mut self.stats, &format!("[{},{cause}]", if held { "held" } else { "unheld" }), 1);
        if !held {
            self.inline_due = Some(vid);
        }
    }

    fn on_edit(&mut self, vid: Vid, size: i64) {
        self.store_effect = true;
        if self.named(vid) {
            self.fail(Letter::R, format!("held version {vid} edited in place"));
        } else {
            bump(&mut self.stats, "[unheld,edit]", 1);
        }
        self.bytes.insert(vid, size);
    }

    fn on_free(&mut self, vid: Vid, store: &Atom) {
        if let Some(lies) = self.store_of.get(&vid).filter(|lies| *lies != store) {
            let text = format!("version {vid} freed in store {store:?}; it lies in {lies:?}");
            self.fail(Letter::V, text);
        }
        let retained = self.retained.contains_key(&vid);
        if self.kind_is(vid, VKind::Private) && retained && !self.named(vid) {
            self.judge_own_free(vid);
        } else if retained && Some(vid) != self.inline_due {
            self.judge_retained_free(vid);
        } else if Some(vid) == self.inline_due {
            bump(&mut self.stats, "inline_frees", 1);
        } else if self.kind_is(vid, VKind::Value) && self.named(vid) {
            self.fail(
                Letter::V,
                format!("version {vid} freed while live and held: it was no candidate"),
            );
        }
        if self.kind_is(vid, VKind::Result) {
            self.result -= self.bytes_of(vid);
            if self
                .owner
                .get(&vid)
                .copied()
                .flatten()
                .is_some_and(|o| self.streams.contains_key(&o))
            {
                self.fail(Letter::O, format!("own result {vid} freed while its stream is open"));
            }
        }
        if Some(vid) == self.inline_due {
            self.inline_due = None;
        }
        self.leave(vid);
        self.present.remove(&vid);
    }

    fn judge_own_free(&mut self, vid: Vid) {
        if self.own_due.remove(&vid).is_none() {
            let text = format!(
                "own bytes {vid} freed in a {} step, not in the step that ended their stream",
                self.name()
            );
            self.fail(Letter::F, text);
        } else {
            bump(&mut self.stats, "own_end_frees", 1);
        }
    }

    fn judge_retained_free(&mut self, vid: Vid) {
        let eligible = self.eligible();
        let turn = self.name() == "maintain";
        let across = !turn && self.store_of.get(&vid) != self.lent.as_ref();
        if eligible.contains(&vid) {
            let oldest = eligible.iter().map(|v| self.queued_at.get(v).copied().unwrap_or(0)).min();
            if self.queued_at.get(&vid).copied() != oldest {
                self.fail(Letter::V, format!("version {vid} freed before an older Queued one"));
            }
            bump(&mut self.stats, "cross_store_queued_frees", across);
        } else if turn {
            self.fail(
                Letter::V,
                format!("a MAINTAIN turn freed version {vid}, which a stream holds"),
            );
        } else {
            self.judge_revoke(vid, !eligible.is_empty(), across);
        }
        if turn {
            self.maintain_frees.push(self.bytes_of(vid));
        } else {
            self.cap_frees += 1;
            bump(&mut self.stats, "cap_frees", 1);
        }
    }

    fn judge_revoke(&mut self, vid: Vid, queued_waits: bool, across: bool) {
        let held = self.held();
        if queued_waits {
            self.fail(Letter::V, format!("version {vid} revoked while a Queued version waits"));
        }
        let reader = matches!(self.name(), "read_open" | "copy_grow");
        let spared: Vec<Vid> =
            held.iter().copied().filter(|&v| !(reader && self.asked_holder(v))).collect();
        let pool = if spared.is_empty() { held } else { spared };
        let order = |v: &Vid| (self.fresh.get(v).copied(), self.retired_at.get(v).copied());
        let least = pool.iter().map(order).min();
        if Some(order(&vid)) != least {
            self.fail(Letter::V, format!("version {vid} revoked before a less fresh one"));
        }
        if self.total <= self.config.retained_cap {
            self.fail(
                Letter::V,
                format!("version {vid} revoked with the account at or under its cap"),
            );
        }
        if reader {
            let live: Vec<Sid> = self.namers.get(&vid).map_or_else(Vec::new, |set| {
                set.iter()
                    .copied()
                    .filter(|s| self.streams.contains_key(s) && !self.stalled(*s))
                    .collect()
            });
            if let Some(&first) = live.first() {
                let stream = &self.streams[&first];
                let how = if stream.asked {
                    "has its Next read and not served".to_owned()
                } else {
                    format!("was pulled {} ticks ago", self.now - stream.last_pull)
                };
                let text = format!(
                    "version {vid} revoked in a {} step; stream {first}, which holds it, {how}",
                    self.name()
                );
                self.fail(Letter::P, text);
            }
            bump(&mut self.stats, "reader_step_revokes", 1);
        }
        bump(&mut self.stats, "revokes", 1);
        bump(&mut self.stats, "cross_store_revokes", across);
    }

    fn own_store(&self, vid: Vid) -> Option<Atom> {
        let stream = self.owner.get(&vid).copied().flatten().and_then(|o| self.streams.get(&o));
        stream.map(|s| s.store.clone()).or_else(|| self.store_of.get(&vid).cloned())
    }

    fn on_arena_drop(&mut self, store: &Atom, vids: &[Vid]) {
        self.store_effect = true;
        self.close_substep();
        for &vid in vids {
            if !self.present.contains(&vid) || self.store_of.get(&vid) != Some(store) {
                let text = format!(
                    "the flush of store {store:?} dropped version {vid}, which is not its own bytes"
                );
                self.fail(Letter::X, text);
            }
            let own = self.kind_is(vid, VKind::Private);
            bump(&mut self.stats, "flush_frees_own", own);
            self.leave(vid);
            self.present.remove(&vid);
        }
        self.linked.retain(|(s, _), _| s != store);
        self.flushed.insert(store.clone());
        bump(&mut self.stats, "flushes", 1);
    }

    fn on_admit(&mut self, sid: Sid) {
        let Some(pending) = self.pending.take_if(|p| p.sid == sid) else { return };
        self.admitted = true;
        if self.refused {
            self.fail(Letter::L, format!("stream {sid} admitted after its refusal"));
        }
        self.seq += 1;
        self.conn_of.insert(sid, pending.conn.clone());
        let mut named: BTreeMap<Vid, i64> = BTreeMap::new();
        for &vid in &pending.named {
            *named.entry(vid).or_insert(0) += 1;
        }
        let membership =
            pending.membership.then(|| self.keyset_ver.get(&pending.store).copied().unwrap_or(0));
        let stream = Stream {
            conn: pending.conn,
            store: pending.store,
            named,
            last_pull: pending.now,
            seq: self.seq,
            first: false,
            doomed: false,
            copying: pending.copying,
            asked: false,
            membership,
        };
        let distinct = stream.named.len();
        self.streams.insert(sid, stream);
        let kind = self.kinds.get(&sid).copied();
        if matches!(kind, Some(SKind::Read | SKind::Snap)) {
            for &vid in &pending.named {
                self.namers.entry(vid).or_default().insert(sid);
                let touched =
                    self.touched.get(&vid).copied().unwrap_or(pending.now).max(pending.now);
                self.touched.insert(vid, touched);
            }
            bump(&mut self.stats, "holds_twice", distinct < pending.named.len());
        }
        let count = i64::try_from(pending.named.len()).unwrap_or(i64::MAX);
        if kind == Some(SKind::Read) {
            self.holder += count * self.config.ref_bytes;
        } else if kind == Some(SKind::Snap) {
            bump(&mut self.stats, "snapshots", 1);
            let past = self.holder + self.config.ref_bytes > self.config.holder_cap;
            bump(&mut self.stats, "snapshot_past_reference_cap", past);
            self.reserve += count;
        }
        // The pending read is consumed: a second admit of it is no admit.
        self.pending = None;
    }

    fn stalled(&self, sid: Sid) -> bool {
        let stream = &self.streams[&sid];
        !stream.asked && self.now - stream.last_pull >= self.config.stall
    }

    fn on_refuse(&mut self, sid: Sid) {
        self.refused = true;
        if self.store_effect {
            self.fail(Letter::O, format!("stream {sid} refused after an effect"));
        }
        match self.name() {
            "snapshot_open" => {
                if self.reserve < self.config.reserve {
                    let text = format!(
                        "write row {sid}'s snapshot refused with the reserve not full: \
                         a write refused at L"
                    );
                    self.fail(Letter::L, text);
                }
                bump(&mut self.stats, "refusals", 1);
                return;
            }
            "read_open" => {}
            _ => {
                bump(&mut self.stats, "refusals", 1);
                return;
            }
        }
        self.judge_read_refusal(sid);
    }

    /// A capture refused at the reference cap or for its own bytes: only when
    /// stalled reads cannot make room, and before it took or returned anything.
    fn judge_read_refusal(&mut self, sid: Sid) {
        let config = self.config;
        let over = self.holder + self.pending_refs * config.ref_bytes - config.holder_cap;
        let own = self.pending_private;
        let first_own = self
            .owner
            .iter()
            .find(|(v, o)| **o == Some(sid) && self.kind_is(**v, VKind::Private))
            .map(|(v, _)| *v);
        let mine = first_own.and_then(|v| self.retained.get(&v).copied()).unwrap_or(0);
        let own_over = if own != 0 {
            self.total - mine + own.max(config.charge_floor) - config.retained_cap
        } else {
            0
        };
        let letter = if own_over > 0 && over <= 0 { Letter::P } else { Letter::L };
        if self.admitted || self.step_returns > 0 || self.step_dooms > 0 {
            let text = format!(
                "the read of stream {sid} was refused after it took {} stream's holds and \
                 returned {}",
                i64::from(self.admitted),
                self.step_returns
            );
            self.fail(letter, text);
            return;
        }
        let stalled_refs: i64 = self
            .streams
            .keys()
            .copied()
            .filter(|&s| self.kinds.get(&s) == Some(&SKind::Read) && self.stalled(s))
            .map(|s| self.refs(s))
            .sum();
        let room = stalled_refs * config.ref_bytes;
        let by_reference = over > 0 && room < over;
        let own_room = self.reader_room(None, true);
        let by_retained = own_over > 0 && own_room < own_over;
        if !by_reference && !by_retained {
            let text = format!(
                "the read of stream {sid} was refused: {over} over the reference cap with \
                 {room} held by stalled streams, \
                 {own_over} over the retained cap with {own_room} Queued or stalled"
            );
            self.fail(letter, text);
        }
        let only_retained = by_retained && !by_reference;
        let over_asked = only_retained && self.reader_room(None, false) >= own_over;
        bump(&mut self.stats, "capture_refusals", by_reference);
        bump(&mut self.stats, "refused_over_stalled_holds", by_reference && room > 0);
        bump(&mut self.stats, "own_refusals", only_retained);
        bump(&mut self.stats, "own_refused_over_stalled", only_retained && own_room > 0);
        bump(&mut self.stats, "own_refused_over_asked", over_asked);
    }

    fn lost(&self, sid: Sid) -> bool {
        self.streams.get(&sid).is_some_and(|s| s.named.keys().any(|v| !self.present.contains(v)))
    }

    fn must_learn(&self, sid: Sid) -> bool {
        let Some(stream) = self.streams.get(&sid) else { return false };
        if !matches!(self.kinds.get(&sid), Some(SKind::Read | SKind::Snap)) {
            return false;
        }
        let ver = self.keyset_ver.get(&stream.store).copied().unwrap_or(0);
        let changed = stream.membership.is_some_and(|m| m != ver);
        stream.doomed || self.lost(sid) || changed
    }

    fn foreign(&self, sid: Sid) -> bool {
        match self.name() {
            "pull" | "private_next" | "copy_grow" | "cancel" => !self.arg(1).is(sid),
            "conn_close" => self.conn_of.get(&sid) != Some(self.arg(1)),
            _ => false,
        }
    }

    fn on_read(&mut self, sid: Sid, vid: Vid) {
        if !self.present.contains(&vid) {
            self.fail(Letter::R, format!("stream {sid} read version {vid}, whose bytes are freed"));
        } else if self.must_learn(sid) {
            self.fail(Letter::R, format!("stream {sid} read on past a source it lost"));
        }
        if let Some(stream) = self.streams.get_mut(&sid) {
            stream.first = true;
        }
        bump(&mut self.stats, "reads", 1);
    }

    fn on_grow(&mut self, sid: Sid, vid: Vid, size: i64) {
        self.close_substep();
        let Some((_, growth)) =
            self.grow_due.filter(|(due, _)| *due == vid && self.present.contains(&vid))
        else {
            let letter = if self.visit_end_due == Some(sid) { Letter::P } else { Letter::R };
            let text = format!(
                "stream {sid} grew a copy that is lost, not its own, or due to be dropped or \
                 to end its stream"
            );
            self.fail(letter, text);
            return;
        };
        let before = self.retained.get(&vid).copied().unwrap_or(0);
        *self.bytes.entry(vid).or_insert(0) += growth;
        self.kept += growth;
        let charge = self.charge(vid);
        self.retained.insert(vid, charge);
        self.total += charge - before;
        self.allow = charge - before;
        self.entered = Some(charge - before);
        if size != self.bytes_of(vid) {
            self.fail(
                Letter::X,
                format!("copy {vid} reported at {size} bytes, and it holds {}", self.bytes_of(vid)),
            );
        }
        bump(&mut self.stats, "copy_grows", 1);
    }

    fn on_drop_copy(&mut self, sid: Sid, vid: Vid) {
        self.close_substep();
        if !self.streams.contains_key(&sid) || self.drop_due != Some(vid) {
            self.fail(Letter::V, format!("stream {sid} dropped copy {vid}, which was not due"));
            return;
        }
        self.leave(vid);
        self.present.remove(&vid);
        if let Some(set) = self.namers.get_mut(&vid) {
            set.remove(&sid);
        }
        let stream = self.streams.get_mut(&sid).expect("checked above");
        stream.named.remove(&vid);
        stream.copying = false;
        stream.membership = Some(self.keyset_ver.get(&stream.store).copied().unwrap_or(0));
        self.drop_due = None;
        bump(&mut self.stats, "copy_overflows", 1);
    }

    fn on_answer(&mut self, sid: Sid, what: &str, cause: Option<&str>) {
        bump(&mut self.stats, &format!("answer_{what}"), 1);
        if what != "Released" {
            return;
        }
        match self.expected_cause.remove(&sid) {
            None => self.fail(
                Letter::V,
                format!("stream {sid} answered Released, and nothing released it"),
            ),
            Some(expected) if cause != Some(expected.as_str()) => {
                let text = format!(
                    "stream {sid} answered Released for {cause:?}; its cause was {expected}"
                );
                self.fail(Letter::V, text);
            }
            Some(_) => {}
        }
    }

    fn on_doom(&mut self, sid: Sid) {
        self.step_dooms += 1;
        if self.name() != "read_open" {
            self.fail(Letter::H, format!("stream {sid} revoked in a {} step", self.name()));
        }
        if !self.streams.contains_key(&sid) || self.refs(sid) == 0 {
            self.fail(Letter::V, format!("stream {sid} revoked for references, and it holds none"));
        }
    }

    fn on_return(&mut self, sid: Sid, vid: Vid) {
        self.step_returns += 1;
        if self.foreign(sid) {
            self.fail(
                Letter::H,
                format!("a hold of stream {sid} returned in a step that is another stream's"),
            );
        }
        if self.streams.get(&sid).is_none_or(|s| s.named.get(&vid).copied().unwrap_or(0) == 0) {
            return; // the returns of a stream that ended were settled with its end
        }
        if self.name() == "read_open" {
            self.judge_reference_return(sid);
        }
        self.streams.get_mut(&sid).expect("checked above").doomed = true;
        self.drop_name(sid, vid);
    }

    fn judge_reference_return(&mut self, sid: Sid) {
        if !self.stalled(sid) {
            let since = self.now - self.streams[&sid].last_pull;
            let text = format!(
                "a hold of stream {sid} returned by the reference cap, {since} ticks after \
                 its last pull"
            );
            self.fail(Letter::L, text);
        }
        if self.refused {
            self.fail(
                Letter::L,
                format!("a hold of stream {sid} returned for a capture that was refused"),
            );
        }
        let holders: Vec<Sid> = self
            .streams
            .keys()
            .copied()
            .filter(|&s| {
                self.kinds.get(&s) == Some(&SKind::Read) && self.refs(s) > 0 && self.stalled(s)
            })
            .collect();
        let stalest = holders.iter().map(|&s| self.stale_key(s)).min();
        if holders.contains(&sid) && Some(self.stale_key(sid)) != stalest {
            self.fail(
                Letter::V,
                format!("a hold of stream {sid} returned before a staler stream's"),
            );
        }
        if self.holder + self.pending_refs * self.config.ref_bytes <= self.config.holder_cap {
            self.fail(
                Letter::V,
                format!("a hold of stream {sid} returned while the newcomer fits"),
            );
        }
    }

    fn drop_name(&mut self, sid: Sid, vid: Vid) {
        if let Some(stream) = self.streams.get_mut(&sid) {
            let left = stream.named.get(&vid).copied().unwrap_or(0) - 1;
            if left <= 0 {
                stream.named.remove(&vid);
                if let Some(set) = self.namers.get_mut(&vid) {
                    set.remove(&sid);
                }
            } else {
                stream.named.insert(vid, left);
            }
        }
        self.unname(sid, vid);
    }

    /// One hold of `sid`'s left: the holder's or the reserve's count, and the
    /// version Queued once no stream names it.
    fn unname(&mut self, sid: Sid, vid: Vid) {
        if self.kind_is(vid, VKind::Value) {
            match self.kinds.get(&sid) {
                Some(SKind::Read) => self.holder -= self.config.ref_bytes,
                Some(SKind::Snap) => self.reserve -= 1,
                Some(SKind::Own) | None => {}
            }
        }
        if !self.named(vid)
            && self.retained.contains_key(&vid)
            && !self.kind_is(vid, VKind::Private)
        {
            self.queued_at.insert(vid, self.tick);
        }
    }

    fn on_end(&mut self, sid: Sid) {
        if !self.streams.contains_key(&sid) {
            return;
        }
        self.step_ends += 1;
        let name = self.name().to_owned();
        let its_step =
            matches!(name.as_str(), "pull" | "private_next" | "copy_grow") && self.arg(1).is(sid);
        let first = self.streams[&sid].first;
        if its_step && self.visit_end_due == Some(sid) {
            bump(&mut self.stats, "released_after_first_byte", first);
        } else if its_step && self.must_learn(sid) {
            let capacity = self.streams[&sid].doomed || self.lost(sid);
            self.expected_cause
                .insert(sid, if capacity { "released" } else { "changed" }.to_owned());
            bump(&mut self.stats, if capacity { "learned" } else { "changed" }, 1);
            bump(&mut self.stats, "released_after_first_byte", first);
        } else if self.own_end(sid, &self.streams[&sid]) {
            let how = match name.as_str() {
                "pull" => "consumed",
                "cancel" => "cancelled",
                _ => "conn_close",
            };
            bump(&mut self.stats, how, 1);
        } else if self.kinds.get(&sid) == Some(&SKind::Own) {
            self.fail(
                Letter::O,
                format!("own result of stream {sid} ended in a {name} step, not by its own end"),
            );
        } else if its_step {
            self.fail(Letter::V, format!("stream {sid} released for nothing"));
        } else {
            self.fail(
                Letter::H,
                format!("stream {sid} ended in a {name} step that is not its own"),
            );
        }
        let stream = self.streams.remove(&sid).expect("checked above");
        for (vid, count) in stream.named {
            if let Some(set) = self.namers.get_mut(&vid) {
                set.remove(&sid);
            }
            for _ in 0..count {
                self.unname(sid, vid);
                if self.kind_is(vid, VKind::Private) && self.retained.contains_key(&vid) {
                    self.own_due.insert(vid, sid);
                }
            }
        }
    }

    /// After every stream ended and MAINTAIN ran dry: nothing charged, nothing kept.
    pub(crate) fn drained(&mut self, cell: &Seen) {
        let ours = [self.total, self.kept, self.holder, self.result, self.reserve];
        let left =
            cell.counts.iter().any(|c| c.is_some_and(|c| c != 0)) || ours.iter().any(|c| *c != 0);
        if left || !self.retained.is_empty() || !cell.queue.is_empty() {
            let text = format!(
                "bytes left after the drain: {:?}, {ours:?}, {} versions",
                cell.counts,
                self.retained.len()
            );
            self.fail(Letter::F, text);
        }
    }

    /// Forgets a version freed and named by no stream, retained nowhere: its
    /// per-version books go, so they hold only what still exists. `false`
    /// while it is present, named, retained or owed a free.
    pub(crate) fn forget(&mut self, vid: Vid) -> bool {
        if self.present.contains(&vid)
            || self.named(vid)
            || self.retained.contains_key(&vid)
            || self.own_due.contains_key(&vid)
        {
            return false;
        }
        self.bytes.remove(&vid);
        self.kind.remove(&vid);
        self.owner.remove(&vid);
        self.store_of.remove(&vid);
        self.namers.remove(&vid);
        self.queued_at.remove(&vid);
        self.fresh.remove(&vid);
        self.touched.remove(&vid);
        self.retired_at.remove(&vid);
        true
    }

    /// The entries of the per-version books.
    #[cfg(test)]
    pub(crate) fn books(&self) -> usize {
        self.bytes.len() + self.kind.len() + self.store_of.len() + self.touched.len()
    }

    /// The engagement counts above zero, keyed as the trace spells them.
    pub(crate) fn engaged(&self) -> BTreeMap<String, i64> {
        self.stats.iter().filter(|(_, n)| **n != 0).map(|(k, n)| (k.clone(), *n)).collect()
    }
}
