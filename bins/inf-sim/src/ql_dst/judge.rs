//! W1 to W8, one judge a clause, over a statement's pages as the harness read
//! them and the shadow of what each cell applied.

use std::collections::{BTreeMap, BTreeSet};

use inf_store::NsId;

use super::lines::{self, Class, Line};
use super::shadow::{Mark, Shadow, Touches, live_through};
use super::statement::{Projection, Statement};
use super::{Page, Tally};
use crate::driver::Violations;

/// A statement the harness runs: what it sent, what its pages emitted.
#[derive(Debug)]
pub(crate) struct Open {
    pub(crate) statement: Statement,
    pub(crate) ns: NsId,
    /// The first request's send: the span's start.
    pub(crate) first: Mark,
    pub(crate) pages: u32,
    /// Every item emitted, its key and its `p`, in order.
    pub(crate) emitted: Vec<(Vec<u8>, i64)>,
    pub(crate) count: u64,
    pub(crate) cursor: Option<Vec<u8>>,
    /// Where the request in flight was sent from.
    pub(crate) sent: Mark,
    /// A label for a violation's text: the scenario, the reader and the
    /// statement's number.
    pub(crate) label: String,
}

/// How a statement ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ending {
    /// A null cursor.
    Drained,
    /// A line, allowed: the statement is re-issued.
    Lined(Line),
    /// The harness stopped paging it.
    Abandoned,
}

impl Open {
    pub(crate) fn new(statement: Statement, ns: NsId, first: Mark, label: String) -> Open {
        let sent = first.clone();
        Open {
            statement,
            ns,
            first,
            pages: 0,
            emitted: Vec::new(),
            count: 0,
            cursor: None,
            sent,
            label,
        }
    }

    /// The request to send: the statement, and the cursor after it.
    pub(crate) fn argv(&self) -> Vec<Vec<u8>> {
        let mut argv = vec![b"INF.QL".to_vec(), self.statement.text()];
        argv.extend(self.cursor.clone());
        argv
    }
}

/// One reply to `open`'s request, read at `recv`: a page judged (W1, W8, the
/// stub premise), or a line judged against `classes` (W5). `Some(ending)` when
/// the statement ended.
pub(crate) fn reply(
    shadow: &Shadow,
    open: &mut Open,
    (reply, recv): (&[u8], &Mark),
    classes: &[Class],
    (tally, violations): (&mut Tally, &mut Violations),
) -> Option<Ending> {
    let Some(page) = Page::parse(reply) else {
        let statement = &open.statement;
        let line = lines::line_of(reply, statement.ns, statement.index);
        let text = String::from_utf8_lossy(&reply[..reply.len().min(160)]).into_owned();
        return match line {
            Some(line) if lines::allowed(classes, statement.is_scan(), line) => {
                tally.lines += 1;
                Some(Ending::Lined(line))
            }
            _ => {
                let label = &open.label;
                violations.push_named("ql-line", format!("{label} page {}: {text:?}", open.pages));
                Some(Ending::Abandoned)
            }
        };
    };
    open.pages += 1;
    tally.pages += 1;
    page_items(shadow, open, &page, recv, (tally, violations));
    open.cursor = page.cursor.clone();
    if open.pages >= super::PAGES_MAX && open.cursor.is_some() {
        violations.push_named("ql-stall", format!("{}: {} pages", open.label, open.pages));
        return Some(Ending::Abandoned);
    }
    open.cursor.is_none().then_some(Ending::Drained)
}

/// W1 on each item of `page`, W8 across the statement's items, the stub
/// premise, and the count body's sum.
fn page_items(
    shadow: &Shadow,
    open: &mut Open,
    page: &Page,
    recv: &Mark,
    (tally, violations): (&mut Tally, &mut Violations),
) {
    let label = format!("{} page {}", open.label, open.pages);
    if let Some((count, _scanned)) = page.count {
        open.count += count;
        return;
    }
    let large = page.items.iter().filter(|(_, text)| text.len() > super::LARGE_TEXT_MIN).count();
    if large > 0 && page.items.len() > 1 {
        violations.push_named("ql-premise", format!("{label}: a large document shares a page"));
    }
    for (pk, text) in &page.items {
        let bracket = (&open.sent, recv);
        match shadow.judge((open.ns, &open.statement), (pk, text), bracket) {
            Ok(served) => {
                tally.items += 1;
                tally.resolution(served.admissible, served.contested);
                if large == 1 {
                    tally.fetched_stubs += 1;
                    tally.straddles += u64::from(straddles(shadow, open, pk, bracket));
                }
                let p = served.fields.p;
                let back = open.emitted.last().is_some_and(|(_, last)| *last > p);
                if open.statement.ordered() && back {
                    violations.push_named("ql-order", format!("{label}: {pk:?} at p {p}"));
                }
                open.emitted.push((pk.clone(), p));
            }
            Err(why) => violations.push_named("ql-serve", format!("{label}: {pk:?}: {why}")),
        }
    }
}

/// Whether the bracket on `pk`'s owner admits a segment the statement accepts
/// and one it rejects: a fetched document that could have flipped.
fn straddles(shadow: &Shadow, open: &Open, pk: &[u8], (lo, hi): (&Mark, &Mark)) -> bool {
    let Some(history) = shadow.history(open.ns, pk) else { return false };
    let (g_lo, g_hi) = (lo.gaps[history.cell], hi.gaps[history.cell]);
    let first = Shadow::at_gap(history, g_lo);
    let inside = history.segments.iter().filter(|s| s.gap > g_lo && s.gap <= g_hi);
    let states: Vec<bool> = std::iter::once(&first)
        .chain(inside)
        .map(|s| shadow.satisfying(&open.statement, pk, s))
        .collect();
    states.contains(&true) && states.contains(&false)
}

/// W2, W3 and W4 over a statement that ended, its span from its first send
/// to `last`; W7 too when `quiesced`.
pub(crate) fn ended(
    shadow: &Shadow,
    open: &Open,
    (ending, last): (Ending, &Mark),
    quiesced: bool,
    (tally, violations): (&mut Tally, &mut Violations),
) {
    let statement = &open.statement;
    let span = (&open.first, last);
    let mut untouched_satisfying = BTreeSet::new();
    let mut untouched_other = BTreeSet::new();
    let mut touched_bound = 0u64;
    for (pk, history) in shadow.keys(open.ns) {
        let touches = Touches::of(history, span);
        let start = Shadow::at_gap(history, open.first.gaps[history.cell]);
        if touches.untouched() {
            let live = live_through(&start, last);
            if live && shadow.satisfying(statement, pk, &start) {
                untouched_satisfying.insert(pk.clone());
            } else {
                untouched_other.insert(pk.clone());
            }
        } else if some_segment_satisfies(shadow, statement, pk, history, span) {
            touched_bound += touches.events + 1;
        }
    }
    let label = &open.label;
    let drained = ending == Ending::Drained;
    match statement.projection {
        Projection::Count if statement.is_point() => {}
        Projection::Count if drained => {
            let (lo, c) = (untouched_satisfying.len() as u64, open.count);
            if c < lo || c > lo + touched_bound {
                let bound = lo + touched_bound;
                violations.push_named("ql-count", format!("{label}: {c} outside [{lo}, {bound}]"));
            }
            if quiesced && c != lo {
                violations.push_named("ql-control", format!("{label}: count {c}, the model {lo}"));
            }
        }
        Projection::Count => {}
        Projection::Rows => {
            let emitted = emitted_counts(open);
            untouched(open, &untouched_satisfying, &untouched_other, &emitted, ending, violations);
            if quiesced && drained {
                control(open, &untouched_satisfying, &emitted, violations);
            }
        }
    }
    if drained && open.pages >= 2 {
        tally.multi_page_drained += 1;
    }
    if drained && statement.is_scan() {
        tally.scans_drained += 1;
    }
}

fn some_segment_satisfies(
    shadow: &Shadow,
    statement: &Statement,
    pk: &[u8],
    history: &super::shadow::History,
    (lo, hi): (&Mark, &Mark),
) -> bool {
    let (g_lo, g_hi) = (lo.gaps[history.cell], hi.gaps[history.cell]);
    let start = Shadow::at_gap(history, g_lo);
    let inside = history.segments.iter().filter(|s| s.gap > g_lo && s.gap <= g_hi);
    std::iter::once(&start).chain(inside).any(|s| shadow.satisfying(statement, pk, s))
}

fn emitted_counts(open: &Open) -> BTreeMap<&[u8], u32> {
    let mut counts = BTreeMap::new();
    for (pk, _) in &open.emitted {
        *counts.entry(pk.as_slice()).or_insert(0) += 1;
    }
    counts
}

/// W2: an untouched satisfying document exactly once by a drained statement
/// below its `LIMIT`, at most once otherwise; an untouched other, never.
fn untouched(
    open: &Open,
    satisfying: &BTreeSet<Vec<u8>>,
    other: &BTreeSet<Vec<u8>>,
    emitted: &BTreeMap<&[u8], u32>,
    ending: Ending,
    violations: &mut Violations,
) {
    let label = &open.label;
    let total = open.emitted.len() as u64;
    let limit = open.statement.limit.map(u64::from);
    if limit.is_some_and(|n| total > n) {
        violations.push_named("ql-untouched", format!("{label}: {total} items past LIMIT"));
    }
    let restarted = matches!(ending, Ending::Lined(Line::ScanRestarted));
    if restarted {
        return;
    }
    let exact = ending == Ending::Drained && limit.is_none_or(|n| total < n);
    for pk in satisfying {
        let times = emitted.get(pk.as_slice()).copied().unwrap_or(0);
        if times > 1 || (exact && times == 0) {
            violations.push_named("ql-untouched", format!("{label}: {pk:?} emitted {times} times"));
        }
    }
    for pk in other {
        if emitted.contains_key(pk.as_slice()) {
            violations.push_named("ql-untouched", format!("{label}: {pk:?} served, unmatched"));
        }
    }
}

/// W7: a quiesced statement's items, as a set, are the model's answer; under
/// `LIMIT n`, `n` of it, or all of it when it holds fewer.
fn control(
    open: &Open,
    satisfying: &BTreeSet<Vec<u8>>,
    emitted: &BTreeMap<&[u8], u32>,
    violations: &mut Violations,
) {
    let served: BTreeSet<&[u8]> = emitted.keys().copied().collect();
    let model: BTreeSet<&[u8]> = satisfying.iter().map(Vec::as_slice).collect();
    let owed = open.statement.limit.map_or(model.len(), |n| model.len().min(n as usize));
    if !served.is_subset(&model) || served.len() != owed {
        let (missing, extra) =
            (model.difference(&served).count(), served.difference(&model).count());
        let label = &open.label;
        let text = format!("{label}: {missing} of the model's missing, {extra} not the model's");
        violations.push_named("ql-control", text);
    }
}

/// W4 on a point statement's one page, read in the bracket `[sent, recv]`: a
/// document untouched over it is held iff it satisfies; a count is the same
/// reading.
pub(crate) fn point(
    shadow: &Shadow,
    open: &Open,
    page: &Page,
    recv: &Mark,
    violations: &mut Violations,
) -> bool {
    let super::statement::Access::Point { pk } = &open.statement.access else { return false };
    let Some(history) = shadow.history(open.ns, pk) else { return false };
    if !Touches::of(history, (&open.sent, recv)).untouched() {
        return false;
    }
    let start = Shadow::at_gap(history, open.sent.gaps[history.cell]);
    let live = live_through(&start, recv);
    let satisfies = live && shadow.satisfying(&open.statement, pk, &start);
    let label = &open.label;
    let held = match page.count {
        Some((count, scanned)) => {
            let want = match (satisfies, live) {
                (true, _) => (1, 1),
                (false, true) => (0, 1),
                (false, false) => (0, 0),
            };
            if (count, scanned) != want {
                let text = format!("{label}: count [{count}, {scanned}], owed {want:?}");
                violations.push_named("ql-point", text);
            }
            return true;
        }
        None => page.items.iter().any(|(item, _)| item == pk),
    };
    if held != satisfies {
        violations.push_named("ql-point", format!("{label}: {pk:?} held {held}, owed {satisfies}"));
    }
    true
}
