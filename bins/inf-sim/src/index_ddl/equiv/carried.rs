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
//! them, every one exactly.

use std::collections::BTreeMap;

use inf_store::{IndexId, IndexState, NsId};

use super::{
    Asked, CELLS, Clients, INDEXES, Index, Item, LOADING, Life, MiniClient, Node, PAGES_MAX, Page,
    Probe, Quiet, Row, Run, Typed, bulk_text, evicts, lossy, served, truth, violation,
};
use crate::ql_dst::lines::{Class, allowed, line_of};

/// What the lives' cuts and cursors met, one count each.
#[derive(Clone, Copy, Debug)]
pub(super) enum Count {
    CursorsKept,
    /// A cursor sent to the boot before its index served, refused.
    EarlyRefused,
    /// The same, answered by a page once its index served.
    EarlyPaged,
    /// The same, refused as moved between two cells' flips to `Ready`: its
    /// index did not move.
    EarlyFlips,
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
    /// Rows of the index over the fuzz corpus's documents, at the checks.
    CorpusRows,
}

const COUNTS: [(Count, &str); 11] = [
    (Count::CursorsKept, "cursors_kept"),
    (Count::EarlyRefused, "early_refused"),
    (Count::EarlyPaged, "early_paged"),
    (Count::EarlyFlips, "early_flips"),
    (Count::ExactRests, "exact_rests"),
    (Count::SharedKeyRests, "shared_key_rests"),
    (Count::StaleCursors, "stale_cursors"),
    (Count::ScansRestarted, "scans_restarted"),
    (Count::StampsRepeated, "stamps_repeated"),
    (Count::SidecarsLoaded, "sidecars_loaded"),
    (Count::CorpusRows, "corpus_rows"),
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
        COUNTS.map(|(_, name)| name).into_iter().zip(self.0)
    }

    /// The counts a shard owes once each: every one but the early answers a
    /// boot's timing alone decides.
    pub(super) fn of_a_shard(&self) -> impl Iterator<Item = (&'static str, u64)> {
        self.printed().filter(|(name, _)| !["early_paged", "early_flips"].contains(name))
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

/// The truth's rows past `on` that `probe` reads, over the node's cells.
fn rest_of(
    run: &Run<'_>,
    node: &Node,
    ns: NsId,
    (index, probe, on): (&Index, &Probe, &Row),
) -> Vec<Row> {
    use inf_foundation::time::Clock;
    let now = run.clock.now();
    let mut rows: Vec<Row> = (0..usize::from(CELLS))
        .flat_map(|cell| {
            truth(&node.plane(cell).keyspace(), ns, index.path, index.key_type, now).rows
        })
        .filter(|row| row > on && probe.reads(&row.0))
        .collect();
    rows.sort();
    rows
}

/// A cursor sent to a boot from its first step until a page or a line answers
/// it.
pub(super) struct Early<'a> {
    kept: &'a Kept,
    client: MiniClient,
    sent: bool,
    /// The cells that read the index `Ready` at the last step's end.
    ready: usize,
    /// Whether a cell flipped it to `Ready` since the cursor was sent, or one
    /// had and another had not.
    flipping: bool,
    /// The rest at the first step of the bracket every cell served the index
    /// at, `None` before one.
    before: Option<Vec<Row>>,
}

impl Carried {
    /// Each cursor's first request to a boot, on a connection of its own.
    pub(super) fn early(&self, node: &mut Node) -> Vec<Early<'_>> {
        let connected = |kept| Early {
            kept,
            client: MiniClient::connect(node, 1),
            sent: false,
            ready: 0,
            flipping: false,
            before: None,
        };
        self.kept.iter().map(connected).collect()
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
                    life.tally.cut.add(Count::ExactRests, u64::from(first.is_some()));
                    life.tally.cut.add(Count::SharedKeyRests, u64::from(shared));
                    let wanted = rest.wanted();
                    if let Some(items) = kept.drained(run, node, clients, "cut-cursor") {
                        kept.judge(run, "cut-cursor", &items, &wanted);
                    }
                }
                Reads::Scan { token, .. } if cut => {
                    let live = live_stamp(node, ns, token.cell);
                    life.tally.cut.add(Count::StampsRepeated, u64::from(live == token.stamp));
                    let reply = ask(run, node, clients, &kept.statement, Some(&kept.cursor));
                    kept.restarted(run, node, life, (ns, *token), &reply);
                }
                Reads::Scan { first, .. } => {
                    let Some(rest) = kept.drained(run, node, clients, "cut-scan") else { return };
                    let mut items: Vec<Item> = first.iter().cloned().chain(rest).collect();
                    items.sort();
                    let texts = quiet.texts.values();
                    let mut wanted: Vec<Item> = texts
                        .filter_map(|(key, reply)| Some((key.clone(), bulk_text(reply)?)))
                        .collect();
                    wanted.sort();
                    kept.judge(run, "cut-scan", &items, &wanted);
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
        if items == wanted {
            return;
        }
        let at = items.iter().zip(wanted).take_while(|(a, b)| a == b).count();
        let pair = |items: &[Item]| items.get(at).map(|(key, text)| (lossy(key), lossy(text)));
        let text = format!(
            "the rest of {:?}: {} items, {} of the documents; at {at} {:?}, not {:?}",
            self.statement,
            items.len(),
            wanted.len(),
            pair(items),
            pair(wanted)
        );
        violation(run, clause, text);
    }
}

/// The cells that read `index` as `Ready`.
fn ready_cells(node: &Node, ns: NsId, index: &Index) -> usize {
    let ready = |cell: &usize| {
        let ks = node.plane(*cell).keyspace();
        let spec = ks.idx_registry().get(ns, index.name.as_bytes());
        spec.is_some_and(|spec| spec.state == IndexState::Ready)
    };
    (0..usize::from(CELLS)).filter(ready).count()
}

impl Early<'_> {
    pub(super) fn send(&mut self, node: &mut Node) {
        if !self.sent {
            let Kept { statement, cursor, .. } = self.kept;
            self.client.send(node, &[b"INF.QL", statement.as_bytes(), cursor]);
            self.sent = true;
        }
    }

    /// One step's end: whether the cursor was answered. `read` is what the
    /// boot reads each index's binding as.
    pub(super) fn answered(
        &mut self,
        run: &mut Run<'_>,
        node: &mut Node,
        life: &mut Life,
        (ns, read): (NsId, &BTreeMap<Vec<u8>, (IndexId, u64)>),
    ) -> bool {
        if let Reads::Index { index, probe, on, .. } = &self.kept.reads {
            // Two cells may flip in one step, so an edge counts as well as a
            // step's end between them.
            let ready = ready_cells(node, ns, index);
            self.flipping |= ready != self.ready || (1..usize::from(CELLS)).contains(&ready);
            self.ready = ready;
            if self.before.is_none() && served(node, ns, index) {
                self.before = Some(rest_of(run, node, ns, (index, probe, on)));
            }
        }
        let Some(reply) = self.client.recv(node) else { return false };
        if reply == LOADING {
            (self.sent, self.flipping) = (false, false);
            return false;
        }
        match &self.kept.reads {
            Reads::Scan { token, .. } => self.kept.restarted(run, node, life, (ns, *token), &reply),
            Reads::Index { index, probe, bound, on } => {
                let class = match read.get(index.name.as_bytes()) {
                    None => Class::BootGone,
                    Some(pair) if pair == bound && self.flipping => Class::BootFlipping,
                    Some(pair) if pair == bound => Class::BootKept,
                    Some(_) => Class::BootMoved,
                };
                if self.kept.is_line_of(class, &reply) {
                    let stale = self.kept.is_line_of(Class::MovedServing, &reply);
                    let flipped = class == Class::BootFlipping && stale;
                    let count = if flipped { Count::EarlyFlips } else { Count::EarlyRefused };
                    life.tally.cut.add(count, 1);
                    return true;
                }
                let kept = matches!(class, Class::BootKept | Class::BootFlipping);
                let page = Page::parse(&reply).filter(|_| kept);
                let after = rest_of(run, node, ns, (index, probe, on));
                let right = page
                    .zip(self.before.as_ref())
                    .is_some_and(|(page, before)| is_the_rests_head(node, &page, before, &after));
                life.tally.cut.add(Count::EarlyPaged, u64::from(right));
                if !right {
                    let text = format!(
                        "{:?} sent early, {class:?}, served {}, answered {:?}",
                        self.kept.statement,
                        self.before.is_some(),
                        lossy(&reply)
                    );
                    violation(run, "cut-cursor", text);
                }
            }
        }
        true
    }
}

/// Whether a page sent before the rest is the head of the cursor's rest: its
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
