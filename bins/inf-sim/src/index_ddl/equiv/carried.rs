//! Cursors carried over the power cut. Page 1 of three statements is read at
//! the first check's rest: a range on `i`, an equality on `t[*]` and
//! `FROM ex.SCAN`. Each cursor is sent from the boot's first step, and again
//! at the second check's rest, where no writer runs, so a rest has one right
//! answer: the truth's rows past the cursor's (value, document), over what
//! recovery kept.
//!
//! - `cut-cursor`: an index cursor answers that rest exactly, or a line its
//!   class of [`lines`](crate::ql_dst::lines) allows, by what the boot read of
//!   its index: the same generation, another, or none;
//! - `cut-scan`: a `.SCAN` cursor answers `scan restarted` alone, since a
//!   boot is another run of the node (ADR-0231 D5).
//!
//! The eviction arm cuts nothing: its cursors resume in the run that issued
//! them, every one exactly, under a clause of its own, `kept-cursor`, so a red
//! or a count of the cut's is never this arm's.

use std::collections::BTreeMap;

use inf_foundation::time::{Clock, Nanos};
use inf_store::{IndexId, NsId};

use super::{
    Asked, CELLS, CUT_SEEDS_JUDGED, Clients, INDEXES, Index, Item, LOADING, Life, MiniClient, Node,
    PAGES_MAX, Page, Probe, Quiet, Row, Run, SHARD_SEEDS_JUDGED, Typed, bulk_text, evicts,
    items_fault, lossy, served, serves, truth, violation,
};
use crate::ql_dst::lines::{Class, Line, allowed, line_of};

/// What the lives' cuts and cursors met, one count each.
#[derive(Clone, Copy, Debug)]
pub(super) enum Count {
    CursorsKept,
    /// A cursor sent to the boot before its index served, refused.
    EarlyRefused,
    /// The same, answered by a page once its index served.
    EarlyPaged,
    /// A rest drained at rest that served a row.
    ExactRests,
    /// The same, its first row under the key the cursor stands on.
    SharedKeyRests,
    StaleCursors,
    ScansRestarted,
    /// A `.SCAN` token whose stamp its cell's rebuilt table repeats: the run
    /// alone refuses it.
    StampsRepeated,
    /// Copies a boot took from a published checkpoint, its tail replayed.
    SidecarsLoaded,
    /// Those whose checkpoint was begun as the first storm was: the tail holds
    /// that storm's writes and the second's.
    LoadedUnderStorms,
    /// Rows of the index over the fuzz corpus's documents, at the checks.
    CorpusRows,
}

/// Each count, its name, and the seeds of a shard past which it must have been
/// met.
const COUNTS: [(Count, &str, u64); 11] = [
    (Count::CursorsKept, "cursors_kept", SHARD_SEEDS_JUDGED),
    (Count::EarlyRefused, "early_refused", CUT_SEEDS_JUDGED),
    (Count::EarlyPaged, "early_paged", SHARD_SEEDS_JUDGED),
    (Count::ExactRests, "exact_rests", SHARD_SEEDS_JUDGED),
    (Count::SharedKeyRests, "shared_key_rests", SHARD_SEEDS_JUDGED),
    (Count::StaleCursors, "stale_cursors", CUT_SEEDS_JUDGED),
    (Count::ScansRestarted, "scans_restarted", SHARD_SEEDS_JUDGED),
    (Count::StampsRepeated, "stamps_repeated", CUT_SEEDS_JUDGED),
    (Count::SidecarsLoaded, "sidecars_loaded", SHARD_SEEDS_JUDGED),
    (Count::LoadedUnderStorms, "loaded_under_storms", SHARD_SEEDS_JUDGED),
    (Count::CorpusRows, "corpus_rows", CUT_SEEDS_JUDGED),
];

const _: () = {
    let mut at = 0;
    while at < COUNTS.len() {
        assert!(COUNTS[at].0 as usize == at, "a count's place is its own");
        at += 1;
    }
};

#[derive(Clone, Copy, Debug, Default)]
pub struct CutTally([u64; COUNTS.len()]);

impl CutTally {
    pub(super) fn add(&mut self, count: Count, met: u64) {
        self.0[count as usize] += met;
    }

    pub(super) fn absorb(&mut self, life: &CutTally) {
        self.0.iter_mut().zip(life.0).for_each(|(sum, one)| *sum += one);
    }

    pub(super) fn printed(&self) -> impl Iterator<Item = (&'static str, u64)> {
        COUNTS.map(|(_, name, _)| name).into_iter().zip(self.0)
    }

    /// The counts a shard owes once each, by the seeds past which it does.
    pub(super) fn of_a_shard(&self) -> impl Iterator<Item = (u64, (&'static str, u64))> {
        COUNTS.into_iter().zip(self.0).map(|((_, name, judged), met)| (judged, (name, met)))
    }

    #[cfg(test)]
    pub(super) fn once() -> CutTally {
        CutTally([1; COUNTS.len()])
    }
}

/// A `.SCAN` token's cell and the stamp of the table that issued it, 0 at a
/// cell's start: read from the token's published layout (ADR-0241 D4.1), the
/// oracle's own reader of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stamped {
    cell: u16,
    stamp: u64,
}

impl Stamped {
    /// The body starts at byte 24: `run u64 · cell u16 · instance u64`.
    fn of(token: &[u8]) -> Option<Stamped> {
        let bytes = base64_bytes(token)?;
        let cell = u16::from_le_bytes(bytes.get(32..34)?.try_into().ok()?);
        let stamp = u64::from_le_bytes(bytes.get(34..42)?.try_into().ok()?);
        Some(Stamped { cell, stamp })
    }
}

/// The bytes of base64 text (RFC 4648 §4), its padding dropped.
fn base64_bytes(text: &[u8]) -> Option<Vec<u8>> {
    let (mut bytes, mut bits, mut held) = (Vec::new(), 0u32, 0);
    for &c in text.iter().take_while(|c| **c != b'=') {
        let sextet = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        (bits, held) = ((bits << 6 | u32::from(sextet)) & 0xFFFF, held + 6);
        if held >= 8 {
            held -= 8;
            bytes.push((bits >> held) as u8);
        }
    }
    Some(bytes)
}

/// What a kept cursor reads, and what its rest is judged by.
enum Reads {
    /// An index: the statement's range, the binding page 1 read and the row
    /// the cursor stands on.
    Index { index: &'static Index, probe: Probe, bound: (IndexId, u64), on: Row },
    /// Every document: page 1's items.
    Scan { token: Stamped, first: Vec<Item> },
}

struct Kept {
    statement: String,
    cursor: Vec<u8>,
    reads: Reads,
}

/// The cursors a life holds.
#[derive(Default)]
pub(super) struct Carried {
    kept: Vec<Kept>,
}

/// The binding every cell reads for `index`, by cell 0's registry.
fn binding(node: &Node, ns: NsId, index: &Index) -> Option<(IndexId, u64)> {
    let ks = node.plane(0).keyspace();
    ks.idx_registry().get(ns, index.name.as_bytes()).map(|spec| (spec.id, spec.generation))
}

/// The two index statements: every `i` below the greatest, and the string the
/// most documents hold.
fn index_probes(quiet: &Quiet) -> Vec<(&'static Index, &[Row], Probe)> {
    let of = |name: &str| {
        let at = INDEXES.iter().position(|index| index.name == name).expect("an index's name");
        (&INDEXES[at], quiet.truths[at].as_slice())
    };
    let ((i, i_rows), (s, s_rows)) = (of("i"), of("s"));
    let (lo, hi) = (Typed::I64(i64::MIN), Some(Typed::I64(i64::MAX)));
    let mut asked = vec![(i, i_rows, Probe { lo, hi, at_an_edge: true })];
    let most = s_rows.chunk_by(|a, b| a.0 == b.0).max_by_key(|run| run.len());
    if let Some([(value, _), ..]) = most {
        asked.push((s, s_rows, Probe { lo: value.clone(), hi: None, at_an_edge: false }));
    }
    asked
}

fn ask(
    run: &mut Run<'_>,
    node: &mut Node,
    clients: &mut Clients,
    statement: &str,
    cursor: Option<&[u8]>,
) -> Vec<u8> {
    let mut request: Vec<&[u8]> = vec![b"INF.QL", statement.as_bytes()];
    request.extend(cursor);
    run.call(node, &mut clients.writers[2], &request)
}

/// Page 1 of each statement, its cursor kept where the page left a rest. A
/// wrong page 1 is a probe's red: the `cut-` clauses are the rests' alone.
pub(super) fn first_pages(
    run: &mut Run<'_>,
    node: &mut Node,
    clients: &mut Clients,
    life: &mut Life,
    (ns, quiet): (NsId, &Quiet),
) -> Carried {
    let mut carried = Carried::default();
    if cfg!(inf_canary_equiv_vacuous) {
        return carried;
    }
    for (index, held, probe) in index_probes(quiet) {
        let asked = Asked { index, held, texts: &quiet.texts, probe };
        let statement = asked.statement();
        let reply = ask(run, node, clients, &statement, None);
        let items = asked.wanted();
        let page = Page::parse(&reply).filter(|page| items.starts_with(&page.items));
        let (Some(page), Some(bound)) = (page, binding(node, ns, index)) else {
            let text = format!("page 1 of {statement:?} is not its rows' first: {}", lossy(&reply));
            violation(run, "equiv-probe", text);
            return carried;
        };
        let on = page.items.len().checked_sub(1).and_then(|last| asked.rows().nth(last)).cloned();
        if let (Some(cursor), Some(on)) = (page.cursor, on) {
            let reads = Reads::Index { index, probe: asked.probe, bound, on };
            carried.kept.push(Kept { statement, cursor, reads });
        }
    }
    let statement = "SELECT * FROM ex.SCAN".to_owned();
    let reply = ask(run, node, clients, &statement, None);
    let Some(page) = Page::parse(&reply) else {
        violation(run, "equiv-probe", format!("page 1 answered {:?}", lossy(&reply)));
        return carried;
    };
    if let Some(cursor) = page.cursor {
        let token = Stamped::of(&cursor).expect("a scan token of the published layout");
        let reads = Reads::Scan { token, first: page.items };
        carried.kept.push(Kept { statement, cursor, reads });
    }
    let kept = carried.kept.len() as u64;
    life.tally.cut.add(Count::CursorsKept, kept);
    // Under the arm's budget half the documents stand, and a range over them
    // may be one page.
    let least = if evicts(run) { 1 } else { 2 };
    life.owes("cursors_kept", "the first check", kept, least);
    carried
}

/// The stamp of `cell`'s table of the namespace, 0 with none.
fn live_stamp(node: &Node, ns: NsId, cell: u16) -> u64 {
    let ks = node.plane(usize::from(cell)).keyspace();
    ks.ns_store(ns).map_or(0, |store| store.table_stamp().get())
}

/// `cut-scan` against a reply that is not the restart's line.
fn scan_answered(run: &mut Run<'_>, node: &Node, ns: NsId, token: Stamped, reply: &[u8]) {
    let live = live_stamp(node, ns, token.cell);
    let text = format!(
        "a token of another run, cell {} stamp {} beside its table's {live}, answered {:?}",
        token.cell,
        token.stamp,
        lossy(reply)
    );
    violation(run, "cut-scan", text);
}

/// One request to a boot, from its sending to its answer, and what its page is
/// held against.
pub(super) struct Bracket<'a> {
    index: &'a Index,
    probe: Probe,
    /// The row its cursor stands on, none of a fresh statement.
    on: Option<Row>,
    /// Every cell served the index as it was sent: no flip is left to refuse
    /// it for.
    ready: bool,
    /// The clock the step's cells read: a step moves it at its end.
    read_at: Nanos,
    /// Each cell's rows of the request at the first step of the bracket it
    /// served the index at, `None` before one: its leg reads no earlier.
    before: [Option<Vec<Row>>; CELLS as usize],
}

impl<'a> Bracket<'a> {
    pub(super) fn of(index: &'a Index, probe: Probe, on: Option<Row>) -> Bracket<'a> {
        let (ready, read_at) = (false, Nanos(0));
        Bracket { index, probe, on, ready, read_at, before: Default::default() }
    }

    /// The request sent, or sent again: what an earlier one could have read is
    /// not this one's.
    pub(super) fn sent(&mut self, node: &Node, ns: NsId) {
        self.ready = served(node, ns, self.index);
        self.before = Default::default();
    }

    /// A step's start, by the clock its cells read.
    pub(super) fn step_starts(&mut self, read_at: Nanos) {
        self.read_at = read_at;
    }

    pub(super) fn step_ends(&mut self, node: &Node, ns: NsId) {
        let Bracket { index, probe, on, read_at, before, .. } = self;
        for (cell, before) in before.iter_mut().enumerate() {
            if before.is_none() && serves(node, cell, ns, index) {
                *before = Some(rest_of(node, (ns, cell), (index, probe, on.as_ref()), *read_at));
            }
        }
    }

    /// Whether `line` may answer the request: not ready, only where a cell did
    /// not serve the index as it was sent.
    pub(super) fn admits(&self, line: Line) -> bool {
        !(self.ready && matches!(line, Line::NotReady(_)))
    }

    /// Whether every cell served the index at some step of the bracket.
    pub(super) fn served(&self) -> bool {
        self.before.iter().all(Option::is_some)
    }

    /// Whether `page`, answered by `now`, is the head of the request's rows.
    pub(super) fn holds(&self, node: &Node, ns: NsId, page: &Page, now: Nanos) -> bool {
        let of = (self.index, &self.probe, self.on.as_ref());
        let after = (0..self.before.len()).map(|cell| rest_of(node, (ns, cell), of, now));
        let before: Option<Vec<_>> = self.before.iter().cloned().collect();
        before.is_some_and(|before| is_the_rests_head(node, page, &merged(before), &merged(after)))
    }
}

/// The truth's rows that `probe` reads in one cell's documents, those past `on`
/// where a cursor stands on it, by the clock of the reader they are held
/// against: a step moves the clock at its end, past what its cells read.
fn rest_of(
    node: &Node,
    (ns, cell): (NsId, usize),
    (index, probe, on): (&Index, &Probe, Option<&Row>),
    read_at: Nanos,
) -> Vec<Row> {
    let keyspace = node.plane(cell).keyspace();
    let mut rows = truth(&keyspace, ns, index.path, index.key_type, read_at).rows;
    rows.retain(|row| on.is_none_or(|on| row > on) && probe.reads(&row.0));
    rows
}

/// The cells' rests as one, in the statement's order.
fn merged(cells: impl IntoIterator<Item = Vec<Row>>) -> Vec<Row> {
    let mut rows: Vec<Row> = cells.into_iter().flatten().collect();
    rows.sort();
    rows
}

/// One step of the boot after the cut, as its cursors are judged at its end.
pub(super) struct BootStep<'a> {
    pub(super) ns: NsId,
    /// What the boot reads each index's binding as.
    pub(super) bindings: &'a BTreeMap<Vec<u8>, (IndexId, u64)>,
}

/// A cursor sent to a boot from its first step until a page or a line answers
/// it.
pub(super) struct Early<'a> {
    kept: &'a Kept,
    client: MiniClient,
    sent: bool,
    /// An index cursor's, none of a `.SCAN`'s.
    bracket: Option<Bracket<'a>>,
}

impl Carried {
    /// Each cursor's first request to a boot, on a connection of its own.
    pub(super) fn early(&self, node: &mut Node) -> Vec<Early<'_>> {
        let connected = self.kept.iter().map(|kept| {
            let client = MiniClient::connect(node, 1);
            let bracket = match &kept.reads {
                Reads::Index { index, probe, on, .. } => {
                    Some(Bracket::of(index, probe.clone(), Some(on.clone())))
                }
                Reads::Scan { .. } => None,
            };
            Early { kept, client, sent: false, bracket }
        });
        connected.collect()
    }

    /// The cursors whose index the boot did not read, sent before it is
    /// declared again.
    pub(super) fn of_no_index(
        &self,
        run: &mut Run<'_>,
        node: &mut Node,
        clients: &mut Clients,
        life: &mut Life,
        ns: NsId,
    ) {
        for kept in &self.kept {
            let Reads::Index { index, .. } = &kept.reads else { continue };
            if binding(node, ns, index).is_none() {
                kept.refused(run, node, clients, life, Class::BootGone);
            }
        }
    }

    /// Each cursor at a check's rest, `cut` when a power cut stands between
    /// it and its page 1.
    pub(super) fn at_rest(
        &self,
        run: &mut Run<'_>,
        node: &mut Node,
        clients: &mut Clients,
        life: &mut Life,
        (ns, quiet, cut): (NsId, &Quiet, bool),
    ) {
        for kept in &self.kept {
            match &kept.reads {
                Reads::Index { index, bound, .. } if binding(node, ns, index) != Some(*bound) => {
                    kept.refused(run, node, clients, life, Class::MovedServing);
                }
                Reads::Index { index, probe, on, .. } => {
                    let at = INDEXES.iter().position(|i| i.name == index.name).expect("an index");
                    let held: Vec<Row> =
                        quiet.truths[at].iter().filter(|row| *row > on).cloned().collect();
                    let probe = probe.clone();
                    let rest = Asked { index, held: &held, texts: &quiet.texts, probe };
                    let first = rest.rows().next();
                    let shared = first.is_some_and(|row| row.0 == on.0);
                    // The arm that cuts nothing meets neither count: they are
                    // the cut's.
                    life.tally.cut.add(Count::ExactRests, u64::from(cut && first.is_some()));
                    life.tally.cut.add(Count::SharedKeyRests, u64::from(cut && shared));
                    let clause = if cut { "cut-cursor" } else { "kept-cursor" };
                    let wanted = rest.wanted();
                    if let Some(items) = kept.drained(run, node, clients, clause) {
                        kept.judge(run, clause, &items, &wanted);
                    }
                }
                Reads::Scan { token, .. } if cut => {
                    let live = live_stamp(node, ns, token.cell);
                    life.tally.cut.add(Count::StampsRepeated, u64::from(live == token.stamp));
                    let reply = ask(run, node, clients, &kept.statement, Some(&kept.cursor));
                    kept.restarted(run, node, life, (ns, *token), &reply);
                }
                Reads::Scan { first, .. } => {
                    let Some(rest) = kept.drained(run, node, clients, "kept-cursor") else {
                        return;
                    };
                    let mut items: Vec<Item> = first.iter().cloned().chain(rest).collect();
                    items.sort();
                    let texts = quiet.texts.values();
                    let mut wanted: Vec<Item> = texts
                        .filter_map(|(key, reply)| Some((key.clone(), bulk_text(reply)?)))
                        .collect();
                    wanted.sort();
                    kept.judge(run, "kept-cursor", &items, &wanted);
                }
            }
            if run.red() {
                return;
            }
        }
    }
}

impl Kept {
    /// One request, answered by a line of `class` and never a page.
    fn refused(
        &self,
        run: &mut Run<'_>,
        node: &mut Node,
        clients: &mut Clients,
        life: &mut Life,
        class: Class,
    ) {
        let reply = ask(run, node, clients, &self.statement, Some(&self.cursor));
        life.tally.cut.add(Count::StaleCursors, 1);
        if !self.is_line_of(class, &reply) {
            let text = format!("{:?} answered {:?} as {class:?}", self.statement, lossy(&reply));
            violation(run, "cut-cursor", text);
        }
    }

    fn is_line_of(&self, class: Class, reply: &[u8]) -> bool {
        let name = match &self.reads {
            Reads::Index { index, .. } => index.name,
            Reads::Scan { .. } => "",
        };
        line_of(reply, "ex", name).is_some_and(|line| allowed(&[class], false, line))
    }

    /// `cut-scan` of a cursor of the run before the cut.
    fn restarted(
        &self,
        run: &mut Run<'_>,
        node: &Node,
        life: &mut Life,
        (ns, token): (NsId, Stamped),
        reply: &[u8],
    ) {
        if self.is_line_of(Class::RunEnded, reply) {
            life.tally.cut.add(Count::ScansRestarted, 1);
        } else {
            scan_answered(run, node, ns, token, reply);
        }
    }

    /// The cursor's rest, drained; `None` is a red.
    fn drained(
        &self,
        run: &mut Run<'_>,
        node: &mut Node,
        clients: &mut Clients,
        clause: &'static str,
    ) -> Option<Vec<Item>> {
        let mut cursor = Some(self.cursor.clone());
        let mut items = Vec::new();
        for _ in 0..PAGES_MAX {
            let Some(at) = cursor else { return Some(items) };
            let reply = ask(run, node, clients, &self.statement, Some(&at));
            let Some(page) = Page::parse(&reply) else {
                let text = format!("{:?} answered {:?}", self.statement, lossy(&reply));
                violation(run, clause, text);
                return None;
            };
            items.extend(page.items);
            cursor = page.cursor;
        }
        violation(run, clause, format!("{:?} did not end in {PAGES_MAX} pages", self.statement));
        None
    }

    fn judge(&self, run: &mut Run<'_>, clause: &'static str, items: &[Item], wanted: &[Item]) {
        if let Some(parts) = items_fault(items, wanted) {
            violation(run, clause, format!("the rest of {:?}: {parts}", self.statement));
        }
    }
}

impl Early<'_> {
    /// A step's start: the cursor sent, where none is outstanding.
    pub(super) fn send(&mut self, node: &mut Node, ns: NsId, read_at: Nanos) {
        let sends = !std::mem::replace(&mut self.sent, true);
        if sends {
            let Kept { statement, cursor, .. } = self.kept;
            self.client.send(node, &[b"INF.QL", statement.as_bytes(), cursor]);
        }
        if let Some(bracket) = &mut self.bracket {
            if sends {
                bracket.sent(node, ns);
            }
            bracket.step_starts(read_at);
        }
    }

    /// One step's end: whether the cursor was answered.
    pub(super) fn answered(
        &mut self,
        run: &mut Run<'_>,
        node: &mut Node,
        life: &mut Life,
        step: &BootStep<'_>,
    ) -> bool {
        let ns = step.ns;
        if let Some(bracket) = &mut self.bracket {
            bracket.step_ends(node, ns);
        }
        let Some(reply) = self.client.recv(node) else { return false };
        if reply == LOADING {
            self.sent = false;
            return false;
        }
        match (&self.kept.reads, &self.bracket) {
            (Reads::Scan { token, .. }, _) => {
                self.kept.restarted(run, node, life, (ns, *token), &reply);
            }
            (Reads::Index { .. }, None) => unreachable!("an index cursor's request has a bracket"),
            (Reads::Index { index, bound, .. }, Some(bracket)) => {
                let class = match step.bindings.get(index.name.as_bytes()) {
                    None => Class::BootGone,
                    Some(pair) if pair == bound => Class::BootKept,
                    Some(_) => Class::BootMoved,
                };
                let line = line_of(&reply, "ex", index.name);
                if line.is_some_and(|line| allowed(&[class], false, line) && bracket.admits(line)) {
                    life.tally.cut.add(Count::EarlyRefused, 1);
                    return true;
                }
                let page = Page::parse(&reply).filter(|_| class == Class::BootKept);
                let now = run.clock.now();
                let right = page.is_some_and(|page| bracket.holds(node, ns, &page, now));
                life.tally.cut.add(Count::EarlyPaged, u64::from(right));
                if !right {
                    let text = format!(
                        "{:?} sent early, {class:?}, served {}, ready as sent {}, answered {:?}",
                        self.kept.statement,
                        bracket.served(),
                        bracket.ready,
                        lossy(&reply)
                    );
                    violation(run, "cut-cursor", text);
                }
            }
        }
        true
    }
}

/// Whether a page sent before the rest is the head of its request's rows: its
/// rows among `before`'s in order, and none of `after`'s up to its last one
/// left out, or none at all when the page ends the statement. A deadline may
/// take a row between the two.
fn is_the_rests_head(node: &Node, page: &Page, before: &[Row], after: &[Row]) -> bool {
    let hasher = node.plane(0).keyspace().hasher();
    let mut left = before.iter();
    let mut last = None;
    for (key, _) in &page.items {
        let entry_ref = hasher.hash(key);
        let Some(row) = left.find(|row| row.1 == entry_ref) else { return false };
        last = Some(row);
    }
    let read = |row: &&Row| page.cursor.is_none() || last.is_some_and(|last| *row <= last);
    let mut items = page.items.iter().map(|(key, _)| hasher.hash(key));
    after.iter().filter(read).all(|row| items.any(|entry_ref| entry_ref == row.1))
}

#[cfg(test)]
mod tests {
    use super::{Bracket, INDEXES, Line, Probe, Typed};

    /// A request sent once every cell served the index is refused for no cell
    /// yet to; one sent before may be, and either as moved, by its class.
    #[test]
    fn a_served_index_refuses_no_request_as_not_ready() {
        let probe = Probe { lo: Typed::I64(0), hi: None, at_an_edge: false };
        let mut bracket = Bracket::of(&INDEXES[0], probe, None);
        let backfilling = Line::NotReady("backfilling");
        assert!(bracket.admits(backfilling));
        bracket.ready = true;
        assert!(!bracket.admits(backfilling));
        assert!(bracket.admits(Line::Stale));
    }
}
