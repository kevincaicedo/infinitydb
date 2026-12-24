//! What a query connection asks and how it reads the answers: the statements
//! of a leg, each a function of the leg's stream, the cursor a page statement
//! follows, and the generator's own oracle over what came back.
//!
//! The oracle shares no code with the server. It recomputes a returned key's
//! document from the corpus, so it needs no store: a point answers the
//! document asked for and none that its condition refuses; a page's items stand
//! in index order inside the statement's range, each once, and every document
//! the corpus holds between a page's ends is on it; a page's first and last
//! item are the corpus's own bytes. Under a write load only documents no write
//! has named are compared, and the counts are printed.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use inf_foundation::rng::{Entropy, SplitMix64};

use crate::finehist::FineHistogram;
use crate::index_corpus::{Corpus, FIELDS, UNIFORM_BITS, key};
use crate::load::SentAt;
use crate::resp::encode_command;

use super::ql_load::{Talk, Window, quoted};

/// Items of a page, but a range's last.
pub(super) const PAGE_ITEMS: usize = 100;
/// Pages a statement is followed for; then the driver opens another.
const STATEMENT_PAGES: u32 = 4;
/// Documents a page statement's range holds on average: half as many again
/// as its pages carry, eight standard deviations, so no followed page is a
/// range's last and one that says so has lost the rest.
const RANGE_DOCUMENTS: u64 = PAGE_ITEMS as u64 * STATEMENT_PAGES as u64 * 3 / 2;
/// The texts of a leg that repeats its statements.
const HOT_TEXTS: u64 = 64;
/// A point's document is compared whole once in this many: the draw costs the
/// generator a microsecond.
const WHOLE_CHECK_EVERY: u64 = 64;
/// The hottest value of `$.z_num`, on about 7.8 % of the documents.
const HOTTEST: i64 = 0;
/// The answer to a `.SCAN` page whose table was rebuilt under its cursor.
const SCAN_RESTARTED: &[u8] = b"-ERR scan restarted";
/// A document's first member, ahead of its value.
const U_NUM: &[u8] = b"{\"u_num\":";

/// The statement class a reading belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum QueryClass {
    /// Equality on `$.u_num`: one document through its index.
    Equality,
    /// Equality on `$key`: one document, no index.
    Key,
    /// `JSON.GET`, the points' measure.
    Get,
    /// A page of a range over `$.u_num`.
    Page,
    /// A page of a `.SCAN`.
    Scan,
    /// Equality on `$.z_num`'s hottest value: a page of its documents, where
    /// a point reads one. The plant.
    Crowded,
}

impl QueryClass {
    pub(super) const ALL: [QueryClass; 6] = [
        QueryClass::Equality,
        QueryClass::Key,
        QueryClass::Get,
        QueryClass::Page,
        QueryClass::Scan,
        QueryClass::Crowded,
    ];

    pub(super) fn name(self) -> &'static str {
        match self {
            QueryClass::Equality => "equality",
            QueryClass::Key => "$key",
            QueryClass::Get => "JSON.GET",
            QueryClass::Page => "page",
            QueryClass::Scan => ".SCAN page",
            QueryClass::Crowded => "equality on the hottest value",
        }
    }
}

/// What a leg's connections ask.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Ask {
    /// One class, its document drawn uniformly, so nearly every text is new.
    Only(QueryClass),
    /// Equalities over 64 documents, so nearly every text is a repeat.
    HotTexts,
    /// Equalities, page statements and `.SCAN` statements, in percent of the
    /// statements.
    Mixed { equalities: u8, pages: u8 },
}

impl Ask {
    /// Every page statement but a point follows its cursor, so its connection
    /// has one request in flight.
    pub(super) fn follows_cursors(self) -> bool {
        match self {
            Ask::Only(class) => matches!(class, QueryClass::Page | QueryClass::Scan),
            Ask::HotTexts => false,
            Ask::Mixed { .. } => true,
        }
    }

    /// Every statement of the leg is a condition on an index, which no cell can
    /// answer for another: each is a leg on every one.
    pub(super) fn asks_every_cell(self) -> bool {
        match self {
            Ask::Only(class) => match class {
                QueryClass::Equality | QueryClass::Page | QueryClass::Crowded => true,
                QueryClass::Key | QueryClass::Get | QueryClass::Scan => false,
            },
            Ask::HotTexts => true,
            Ask::Mixed { .. } => false,
        }
    }

    /// A statement of the leg is a range, whose pages are read against the
    /// corpus in its order.
    pub(super) fn reads_ranges(self) -> bool {
        match self {
            Ask::Only(class) => class == QueryClass::Page,
            Ask::HotTexts => false,
            Ask::Mixed { pages, .. } => pages > 0,
        }
    }

    /// The class of statement `at` of a hundred.
    fn class_of(at: u8, equalities: u8, pages: u8) -> QueryClass {
        if at < equalities {
            QueryClass::Equality
        } else if at < equalities + pages {
            QueryClass::Page
        } else {
            QueryClass::Scan
        }
    }

    pub(super) fn name(self) -> String {
        match self {
            Ask::Only(class) => class.name().to_owned(),
            Ask::HotTexts => format!("equality over {HOT_TEXTS} texts"),
            Ask::Mixed { equalities, pages } => format!(
                "{equalities} % equalities, {pages} % ranges, {} % .SCAN",
                100 - equalities - pages
            ),
        }
    }
}

/// The documents a write has named since the node was filled, a bit each. The
/// writer marks one before it sends, so a page that shows a write's effect
/// arrives after its mark.
pub(super) struct Touched(Vec<AtomicU64>);

impl Touched {
    pub(super) fn none(documents: u64) -> Touched {
        Touched((0..documents.div_ceil(64)).map(|_| AtomicU64::new(0)).collect())
    }

    pub(super) fn mark(&self, document: u64) {
        self.0[(document / 64) as usize].fetch_or(1 << (document % 64), Ordering::AcqRel);
    }

    pub(super) fn holds(&self, document: u64) -> bool {
        self.0[(document / 64) as usize].load(Ordering::Acquire) >> (document % 64) & 1 == 1
    }
}

/// The corpus's documents by `$.u_num`: what a range's pages owe.
pub(super) struct Order(Vec<(i64, u64)>);

impl Order {
    pub(super) fn of(corpus: &Corpus, documents: u64) -> Order {
        let mut order: Vec<(i64, u64)> =
            (0..documents).map(|at| (corpus.integer(&FIELDS[0], at), at)).collect();
        order.sort_unstable();
        Order(order)
    }

    /// The documents whose value is in `[low, high]`.
    fn within(&self, low: i64, high: i64) -> &[(i64, u64)] {
        let from = self.0.partition_point(|&(value, _)| value < low);
        let held = &self.0[from..];
        &held[..held.partition_point(|&(value, _)| value <= high)]
    }
}

/// What a namespace was filled with, as an answer is read against it.
#[derive(Clone, Copy)]
pub(super) struct Stored<'a> {
    pub(super) corpus: &'a Corpus,
    pub(super) documents: u64,
    pub(super) touched: &'a Touched,
    /// `None` where the leg reads no range.
    pub(super) order: Option<&'a Order>,
}

/// A page statement and where it stands.
pub(super) struct Open {
    class: QueryClass,
    text: String,
    /// The values its range holds, both ends in.
    range: [i64; 2],
    cursor: Option<Vec<u8>>,
    /// The last value the statement returned, and the documents returned at
    /// it: others may share it across a cursor, these may not come again.
    after: i64,
    at_after: Vec<u64>,
    pages: u32,
}

/// One request in flight, with what its answer must be.
pub(super) enum Asked {
    /// The answer is `document`, whole when `whole`; every item of it holds
    /// `value`, the one an equality names.
    Point {
        class: QueryClass,
        document: u64,
        value: Option<i64>,
        whole: bool,
    },
    Page(Open),
}

/// What one connection's answers came to.
pub(super) struct Tally {
    /// By class, in nanoseconds from the slot a request was due at; a slot
    /// skipped counts as the wait until its connection was free.
    pub(super) latency: [FineHistogram; QueryClass::ALL.len()],
    /// Answers inside the window, by class.
    pub(super) completed: [u64; QueryClass::ALL.len()],
    /// `INF.QL` calls with no cursor, the warm-up's too, and the pages
    /// answered: what the node's own counters are read against.
    pub(super) statements: u64,
    pub(super) pages: u64,
    /// Items compared whole with the corpus, documents a page owed and held,
    /// and items a write had named.
    pub(super) checked: u64,
    pub(super) owed: u64,
    pub(super) written: u64,
    /// `.SCAN` statements a rebuilt table ended.
    pub(super) restarts: u64,
    pub(super) errors: u64,
    pub(super) first_error: Option<String>,
}

impl Tally {
    pub(super) fn new() -> Tally {
        Tally {
            latency: QueryClass::ALL.map(|_| FineHistogram::new()),
            completed: [0; QueryClass::ALL.len()],
            statements: 0,
            pages: 0,
            checked: 0,
            owed: 0,
            written: 0,
            restarts: 0,
            errors: 0,
            first_error: None,
        }
    }

    pub(super) fn merge(&mut self, other: Tally) {
        for (sum, more) in self.latency.iter_mut().zip(&other.latency) {
            sum.merge(more);
        }
        for (sum, more) in self.completed.iter_mut().zip(other.completed) {
            *sum += more;
        }
        self.statements += other.statements;
        self.pages += other.pages;
        self.checked += other.checked;
        self.owed += other.owed;
        self.written += other.written;
        self.restarts += other.restarts;
        self.errors += other.errors;
        self.first_error = self.first_error.take().or(other.first_error);
    }

    fn error(&mut self, why: String) {
        self.errors += 1;
        self.first_error.get_or_insert(why);
    }
}

/// One connection's side of a query leg.
pub(super) struct QueryTalk<'a> {
    stored: Stored<'a>,
    ask: Ask,
    window: Window,
    rng: SplitMix64,
    requests: u64,
    open: Option<Open>,
    scratch: Vec<u8>,
    /// The page being read: each item's value and document.
    items: Vec<(i64, u64)>,
    pub(super) tally: Tally,
}

/// The query legs' stream, XORed with the leg's and the connection's.
const QUERY_STREAM: u64 = 0x0A5C_0000_0000_000D;

impl<'a> QueryTalk<'a> {
    pub(super) fn new(stored: Stored<'a>, ask: Ask, window: Window, stream: u64) -> QueryTalk<'a> {
        QueryTalk {
            stored,
            ask,
            window,
            rng: SplitMix64::new(QUERY_STREAM ^ stream),
            requests: 0,
            open: None,
            scratch: Vec::new(),
            items: Vec::with_capacity(PAGE_ITEMS),
            tally: Tally::new(),
        }
    }

    fn class(&mut self) -> QueryClass {
        match self.ask {
            Ask::Only(class) => class,
            Ask::HotTexts => QueryClass::Equality,
            Ask::Mixed { equalities, pages } => {
                Ask::class_of(self.rng.next_below(100) as u8, equalities, pages)
            }
        }
    }

    /// A new statement of `class`, or its `JSON.GET`.
    fn start(&mut self, class: QueryClass, tx: &mut Vec<u8>) -> Asked {
        let documents = self.stored.documents;
        let drawn = if self.ask == Ask::HotTexts { HOT_TEXTS } else { documents };
        let document = self.rng.next_below(drawn);
        let whole = self.requests.is_multiple_of(WHOLE_CHECK_EVERY);
        let mut named = None;
        let text = match class {
            QueryClass::Get => {
                tx.extend_from_slice(&encode_command(&[b"JSON.GET", key(document).as_bytes()]));
                return Asked::Point { class, document, value: None, whole };
            }
            QueryClass::Key => format!("SELECT * FROM docs WHERE $key = '{}'", key(document)),
            QueryClass::Equality => {
                let value = self.stored.corpus.integer(&FIELDS[0], document);
                named = Some(value);
                format!("SELECT * FROM docs WHERE u_num = {value}")
            }
            QueryClass::Crowded => format!("SELECT * FROM docs WHERE z_num = {HOTTEST}"),
            QueryClass::Page => {
                let range = range(&mut self.rng, documents);
                let [low, high] = range;
                let text = format!("SELECT * FROM docs WHERE u_num BETWEEN {low} AND {high}");
                return self.page(Open::new(class, text, range), tx);
            }
            QueryClass::Scan => {
                let text = "SELECT * FROM docs.SCAN".to_owned();
                return self.page(Open::new(class, text, [i64::MIN, i64::MAX]), tx);
            }
        };
        self.tally.statements += 1;
        tx.extend_from_slice(&encode_command(&[b"INF.QL", text.as_bytes()]));
        Asked::Point { class, document, value: named, whole }
    }

    /// The open statement's next page.
    fn page(&mut self, open: Open, tx: &mut Vec<u8>) -> Asked {
        let argv: [&[u8]; 3] =
            [b"INF.QL", open.text.as_bytes(), open.cursor.as_deref().unwrap_or(b"")];
        let words = if open.cursor.is_some() { 3 } else { 2 };
        self.tally.statements += u64::from(open.cursor.is_none());
        tx.extend_from_slice(&encode_command(&argv[..words]));
        Asked::Page(open)
    }

    /// Reads `reply` against what was asked. `Ok` is an answer that counts.
    fn judge(&mut self, asked: Asked, reply: &[u8]) -> Result<QueryClass, String> {
        match asked {
            Asked::Point { class: QueryClass::Get, document, whole, .. } => {
                let (body, rest) = bulk(reply).ok_or_else(|| quoted(reply))?;
                if !rest.is_empty() {
                    return Err(quoted(reply));
                }
                self.compare(document, body, whole)?;
                Ok(QueryClass::Get)
            }
            Asked::Point { class, document, value, whole } => {
                let rows = Rows::of(reply)?;
                self.tally.pages += 1;
                if class != QueryClass::Crowded {
                    self.point(document, value, whole, rows)?;
                }
                Ok(class)
            }
            Asked::Page(open) => {
                let class = open.class;
                self.follow(open, reply)?;
                Ok(class)
            }
        }
    }

    /// A point's answer: `document`, and beside it none but others of the
    /// `value` an equality named. A stale entry of an index shows here as a
    /// document that no longer holds it.
    fn point(
        &mut self,
        document: u64,
        value: Option<i64>,
        whole: bool,
        mut rows: Rows<'_>,
    ) -> Result<(), String> {
        let (asked, held) = (key(document), rows.left);
        if rows.cursor.is_some() {
            return Err(format!("a point's page of {held} items goes on"));
        }
        let (mut read, mut found) = (0, None);
        for (key, body) in &mut rows {
            read += 1;
            let is_asked = key == asked.as_bytes();
            if value.map_or(!is_asked, |value| u_num(body) != Some(value)) {
                return Err(format!("{} for {asked}: {}", quoted(key), quoted(body)));
            }
            if is_asked && found.replace(body).is_some() {
                return Err(format!("{asked} twice"));
            }
        }
        if read != held {
            return Err(format!("a page of {held} items holds {read}"));
        }
        match found {
            Some(body) => self.compare(document, body, whole),
            // A write moved the value the statement named.
            None if self.stored.touched.holds(document) => {
                self.tally.written += 1;
                Ok(())
            }
            None => Err(format!("a point without {asked}")),
        }
    }

    /// One page of `open`: a full one with more to come, its items in order
    /// inside its range and all of the corpus's between its ends among them,
    /// its first and last item the corpus's.
    fn follow(&mut self, mut open: Open, reply: &[u8]) -> Result<(), String> {
        let rows = Rows::of(reply)?;
        self.tally.pages += 1;
        let (cursor, held) = (rows.cursor.map(<[u8]>::to_vec), rows.left);
        let ordered = open.class == QueryClass::Page;
        if ordered && (held != PAGE_ITEMS || cursor.is_none()) {
            let more = if cursor.is_some() { "more to come" } else { "the range's last" };
            return Err(format!("a page of {held} items inside its range, {more}"));
        }
        let (from, before) = (open.after.max(open.range[0]), open.at_after.clone());
        self.items.clear();
        let mut read = 0;
        for (at, (key, body)) in rows.enumerate() {
            read += 1;
            let document = index(key).ok_or_else(|| format!("a key: {}", quoted(key)))?;
            if ordered {
                let value = u_num(body).ok_or_else(|| format!("no $.u_num in {}", quoted(body)))?;
                let [low, high] = open.range;
                if value < low.max(open.after) || value > high {
                    return Err(format!("{value} after {} in {low} to {high}", open.after));
                }
                if value > open.after {
                    open.at_after.clear();
                } else if open.at_after.contains(&document) {
                    return Err(format!("document {document} twice at {value}"));
                }
                open.after = value;
                open.at_after.push(document);
                self.items.push((value, document));
            }
            if at == 0 || at + 1 == held {
                self.compare(document, body, true)?;
            }
        }
        if read != held {
            return Err(format!("a page of {held} items holds {read}"));
        }
        if ordered {
            self.complete(open.after, from, &before)?;
        }
        open.pages += 1;
        open.cursor = cursor;
        if open.cursor.is_some() && open.pages < STATEMENT_PAGES {
            self.open = Some(open);
        }
        Ok(())
    }

    /// The page's items against the corpus from the value `from`, the last of
    /// the page `before`, `to` its own last: no document of it is missing, and
    /// none stands at another's value. A document is marked before its write is
    /// sent, so one with no mark now stood where the corpus put it when the page
    /// was read.
    fn complete(&mut self, to: i64, from: i64, before: &[u64]) -> Result<(), String> {
        let order = self.stored.order.expect("a leg of pages has its corpus in order");
        let (owed, touched) = (order.within(from, to), self.stored.touched);
        for item @ &(value, document) in &self.items {
            if owed.binary_search(item).is_err() && !touched.holds(document) {
                return Err(format!("document {document} is not the corpus's at {value}"));
            }
        }
        for &(value, document) in owed {
            let at = self.items.partition_point(|&(held, _)| held < value);
            let mut here = self.items[at..].iter().take_while(|&&(held, _)| held == value);
            if here.any(|&(_, held)| held == document) {
                self.tally.owed += 1;
                continue;
            }
            // Of documents at one value some may be on the page before, and
            // some on the next.
            let elsewhere = value == to || (value == from && before.contains(&document));
            if !elsewhere && !touched.holds(document) {
                return Err(format!("no document {document} at {value}, in {from} to {to}"));
            }
        }
        Ok(())
    }

    /// `body` is `document` as the corpus wrote it, unless a write named it.
    fn compare(&mut self, document: u64, body: &[u8], whole: bool) -> Result<(), String> {
        let Stored { corpus, documents, touched, .. } = self.stored;
        if document >= documents {
            return Err(format!("document {document} is none of {documents}"));
        }
        if touched.holds(document) {
            self.tally.written += 1;
            return Ok(());
        }
        if whole {
            corpus.document(document, &mut self.scratch);
            if self.scratch != body {
                return Err(format!("document {document} is not the corpus's: {}", quoted(body)));
            }
            self.tally.checked += 1;
        }
        Ok(())
    }
}

impl Talk for QueryTalk<'_> {
    type Asked = Asked;

    fn ask(&mut self, tx: &mut Vec<u8>) -> Option<Asked> {
        let asked = match self.open.take() {
            Some(open) => self.page(open, tx),
            None => {
                let class = self.class();
                self.start(class, tx)
            }
        };
        self.requests += 1;
        Some(asked)
    }

    fn answered(&mut self, asked: Asked, at: SentAt, done: Instant, reply: &[u8]) {
        let scan = matches!(&asked, Asked::Page(open) if open.class == QueryClass::Scan);
        if scan && reply.starts_with(SCAN_RESTARTED) {
            self.tally.restarts += 1;
            return;
        }
        match self.judge(asked, reply) {
            Ok(class) => {
                self.tally.completed[class as usize] += u64::from(self.window.holds(done));
                if self.window.holds(at.intended) {
                    let waited = done.duration_since(at.intended).as_nanos() as u64;
                    self.tally.latency[class as usize].record(waited);
                }
            }
            Err(why) => self.tally.error(why),
        }
    }

    /// A mixed leg draws a slot's class as it sends it, so a slot it skips
    /// has none: it is counted alone.
    fn skipped(&mut self, intended: Instant, freed: Instant) {
        let class = match self.ask {
            Ask::Only(class) => class,
            Ask::HotTexts => QueryClass::Equality,
            Ask::Mixed { .. } => return,
        };
        if self.window.holds(intended) {
            let waited = freed.saturating_duration_since(intended).as_nanos() as u64;
            self.tally.latency[class as usize].record(waited);
        }
    }
}

impl Open {
    fn new(class: QueryClass, text: String, range: [i64; 2]) -> Open {
        let (after, at_after) = (i64::MIN, Vec::new());
        Open { class, text, range, cursor: None, after, at_after, pages: 0 }
    }
}

/// A range of [`RANGE_DOCUMENTS`] documents on average, at a uniform place
/// inside the field's values. A corpus of fewer than twice that gives its
/// whole width.
fn range(rng: &mut SplitMix64, documents: u64) -> [i64; 2] {
    let values = 1u64 << UNIFORM_BITS;
    let width = (values / documents * RANGE_DOCUMENTS).min(values - 1);
    let low = rng.next_below(values - width);
    [low as i64, (low + width) as i64]
}

/// The document a key names.
fn index(key: &[u8]) -> Option<u64> {
    std::str::from_utf8(key.strip_prefix(b"d:")?).ok()?.parse().ok()
}

/// The value of a document's first member.
fn u_num(body: &[u8]) -> Option<i64> {
    let rest = body.strip_prefix(U_NUM)?;
    let digits = rest.iter().position(|byte| !byte.is_ascii_digit())?;
    std::str::from_utf8(&rest[..digits]).ok()?.parse().ok()
}

/// A bulk's body and what follows it; `None` for anything else, a null among
/// them.
fn bulk(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    let (length, rest) = header(bytes, b'$')?;
    let body = rest.get(..length)?;
    Some((body, rest[length..].strip_prefix(b"\r\n")?))
}

/// A header line's number and what follows it.
fn header(bytes: &[u8], tag: u8) -> Option<(usize, &[u8])> {
    let line = bytes.strip_prefix(&[tag])?;
    let end = line.iter().position(|&byte| byte == b'\r')?;
    let number = std::str::from_utf8(&line[..end]).ok()?.parse().ok()?;
    Some((number, line[end..].strip_prefix(b"\r\n")?))
}

/// A documents page: its cursor, then its keys and documents in turn.
struct Rows<'r> {
    cursor: Option<&'r [u8]>,
    /// Pairs not read yet.
    left: usize,
    rest: &'r [u8],
}

impl<'r> Rows<'r> {
    fn of(reply: &'r [u8]) -> Result<Rows<'r>, String> {
        let read = || {
            let rest = reply.strip_prefix(b"*2\r\n")?;
            let (cursor, rest) = match rest.strip_prefix(b"$-1\r\n") {
                Some(rest) => (None, rest),
                None => bulk(rest).map(|(cursor, rest)| (Some(cursor), rest))?,
            };
            let (words, rest) = header(rest, b'*')?;
            (words % 2 == 0).then_some(Rows { cursor, left: words / 2, rest })
        };
        read().ok_or_else(|| quoted(reply))
    }
}

/// The page's pairs. A pair that does not parse ends it: the framer has read
/// the reply whole, so its caller's count is short and it is refused there.
impl<'r> Iterator for Rows<'r> {
    type Item = (&'r [u8], &'r [u8]);

    fn next(&mut self) -> Option<Self::Item> {
        self.left = self.left.checked_sub(1)?;
        let (key, rest) = bulk(self.rest)?;
        let (body, rest) = bulk(rest)?;
        self.rest = rest;
        Some((key, body))
    }
}

#[cfg(test)]
#[path = "ql_talk_tests.rs"]
mod tests;
