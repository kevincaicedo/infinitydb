use std::time::Duration;

use crate::index_corpus::SEED;

use super::*;

const DOCUMENTS: u64 = 2_000;

/// A server of one namespace that answers as the engine must, in the
/// generator's process: what a statement reads is recomputed from the corpus.
struct Answers<'a> {
    corpus: &'a Corpus,
    /// The documents by `$.u_num`, then by key.
    by_u_num: Vec<(i64, u64)>,
}

fn stored<'a>(corpus: &'a Corpus, touched: &'a Touched, order: &'a Order) -> Stored<'a> {
    Stored { corpus, documents: DOCUMENTS, touched, order: Some(order) }
}

impl Answers<'_> {
    fn of(corpus: &Corpus) -> Answers<'_> {
        let mut by_u_num: Vec<(i64, u64)> =
            (0..DOCUMENTS).map(|at| (corpus.integer(&FIELDS[0], at), at)).collect();
        by_u_num.sort_unstable();
        Answers { corpus, by_u_num }
    }

    fn document(&self, at: u64) -> Vec<u8> {
        let mut body = Vec::new();
        self.corpus.document(at, &mut body);
        body
    }

    /// The page that starts `skip` items into the range `[low, high]`, whose
    /// cursor is the next page's `skip`.
    fn page(&self, [low, high]: [i64; 2], skip: usize) -> (Option<usize>, Vec<u64>) {
        let held: Vec<u64> = self
            .by_u_num
            .iter()
            .filter(|(value, _)| (low..=high).contains(value))
            .map(|(_, at)| *at)
            .collect();
        let page: Vec<u64> = held.iter().copied().skip(skip).take(PAGE_ITEMS).collect();
        let next = skip + page.len();
        ((next < held.len()).then_some(next), page)
    }

    /// The reply to one request of a talk.
    fn answer(&self, request: &[u8]) -> Vec<u8> {
        let words = argv(request);
        // A single read names a key, every other request a statement.
        if let Some(at) = index(&words[1]) {
            return framed(&self.document(at));
        }
        let text = std::str::from_utf8(&words[1]).expect("text");
        if let Some(value) = text.strip_prefix("SELECT * FROM docs WHERE u_num = ") {
            let value: i64 = value.parse().expect("an integer");
            return self.reply(self.page([value, value], 0));
        }
        if let Some(key) = text.strip_prefix("SELECT * FROM docs WHERE $key = '") {
            let at = index(key.trim_end_matches('\'').as_bytes()).expect("a key");
            return self.reply((None, vec![at]));
        }
        let range = text.strip_prefix("SELECT * FROM docs WHERE u_num BETWEEN ").expect("a range");
        let (low, high) = range.split_once(" AND ").expect("two bounds");
        let range = [low, high].map(|bound| bound.parse().expect("an integer"));
        let skip = words.get(2).map_or(0, |cursor| {
            std::str::from_utf8(cursor).expect("a cursor").parse().expect("a count")
        });
        self.reply(self.page(range, skip))
    }

    fn reply(&self, (cursor, page): (Option<usize>, Vec<u64>)) -> Vec<u8> {
        let cursor = cursor.map(|next| next.to_string().into_bytes());
        let rows: Vec<(String, Vec<u8>)> =
            page.into_iter().map(|at| (key(at), self.document(at))).collect();
        page_reply(cursor.as_deref(), &rows)
    }
}

fn framed(body: &[u8]) -> Vec<u8> {
    let mut out = format!("${}\r\n", body.len()).into_bytes();
    out.extend_from_slice(body);
    out.extend_from_slice(b"\r\n");
    out
}

fn page_reply(cursor: Option<&[u8]>, rows: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut out = b"*2\r\n".to_vec();
    out.extend(cursor.map_or(b"$-1\r\n".to_vec(), framed));
    out.extend(format!("*{}\r\n", rows.len() * 2).into_bytes());
    for (key, body) in rows {
        out.extend(framed(key.as_bytes()));
        out.extend(framed(body));
    }
    out
}

/// The words of one encoded command.
fn argv(request: &[u8]) -> Vec<Vec<u8>> {
    let (words, mut rest) = header(request, b'*').expect("an array");
    let mut read = Vec::new();
    for _ in 0..words {
        let (word, after) = bulk(rest).expect("a word");
        read.push(word.to_vec());
        rest = after;
    }
    assert!(rest.is_empty(), "one command a request");
    read
}

fn open_window() -> Window {
    Window::after(Duration::ZERO, Duration::from_secs(3_600))
}

/// Runs `requests` requests of `ask` against `server`, each sent 3 ms after
/// its slot and answered 7 ms after it, and returns the talk's tally and the
/// texts asked.
fn talked(
    ask: Ask,
    touched: &Touched,
    corpus: &Corpus,
    requests: usize,
    mut server: impl FnMut(&[u8]) -> Vec<u8>,
) -> (Tally, Vec<Vec<Vec<u8>>>) {
    let window = open_window();
    let order = Order::of(corpus, DOCUMENTS);
    let mut talk = QueryTalk::new(stored(corpus, touched, &order), ask, window, 1);
    let mut texts = Vec::new();
    for _ in 0..requests {
        let mut tx = Vec::new();
        let asked = talk.ask(&mut tx).expect("a query leg never ends itself");
        let at = SentAt { intended: window.from, sent: window.from + Duration::from_millis(3) };
        let reply = server(&tx);
        talk.answered(asked, at, window.from + Duration::from_millis(7), &reply);
        texts.push(argv(&tx));
    }
    (talk.tally, texts)
}

/// Asserts that `reply` to a leg of `ask` is refused, with `why` in its text.
fn refused(ask: Ask, server: impl FnMut(&[u8]) -> Vec<u8>, why: &str) {
    let corpus = Corpus::new(SEED);
    let (tally, _) = talked(ask, &Touched::none(DOCUMENTS), &corpus, 1, server);
    assert_eq!((tally.errors, tally.completed.iter().sum::<u64>()), (1, 0), "{why}");
    let first = tally.first_error.expect("an error's text");
    assert!(first.contains(why), "{first:?} names {why:?}");
}

#[test]
fn a_right_answer_of_each_point_counts_once() {
    let corpus = Corpus::new(SEED);
    let server = Answers::of(&corpus);
    let untouched = Touched::none(DOCUMENTS);
    for (class, statements) in
        [(QueryClass::Equality, 130), (QueryClass::Key, 130), (QueryClass::Get, 0)]
    {
        let (tally, _) =
            talked(Ask::Only(class), &untouched, &corpus, 130, |request| server.answer(request));
        assert_eq!(tally.first_error, None, "{}", class.name());
        assert_eq!(tally.completed[class as usize], 130);
        assert_eq!(tally.completed.iter().sum::<u64>(), 130, "{} alone", class.name());
        // The node counts a statement and its page; `JSON.GET` is neither.
        assert_eq!((tally.statements, tally.pages), (statements, statements));
        // Requests 0, 64 and 128 are compared whole.
        assert_eq!((tally.checked, tally.written), (3, 0));
        let read = tally.latency[class as usize].percentile(50.0);
        assert_eq!(read, 7_000_000, "nanoseconds from the slot");
    }
}

/// A statement is one count and as many pages as were read of it: four, then
/// the driver opens another, each page after the first by the cursor the page
/// before it answered.
#[test]
fn a_page_statement_is_followed_by_its_cursor_for_four_pages() {
    let corpus = Corpus::new(SEED);
    let server = Answers::of(&corpus);
    let ask = Ask::Only(QueryClass::Page);
    let (tally, texts) =
        talked(ask, &Touched::none(DOCUMENTS), &corpus, 10, |request| server.answer(request));
    assert_eq!(tally.first_error, None);
    assert_eq!((tally.statements, tally.pages), (3, 10));
    assert_eq!(tally.checked, 20, "each page's first item and its last");
    assert_eq!(tally.owed, 1_000, "every item is one the corpus owes");
    assert_eq!(tally.completed[QueryClass::Page as usize], 10);
    let cursors: Vec<Option<&[u8]>> =
        texts.iter().map(|words| words.get(2).map(Vec::as_slice)).collect();
    let four = [None, Some(&b"100"[..]), Some(b"200"), Some(b"300")];
    assert_eq!(cursors[..4], four);
    assert_eq!(cursors[4..8], four);
    assert_eq!(cursors[8..], four[..2]);
    let text = |at: usize| &texts[at][1];
    assert!((0..4).all(|at| text(at) == text(0)), "one statement");
    assert_ne!(text(4), text(0), "then another range");
}

/// A page that begins before the last one ended is no continuation of it,
/// whole and in order as it may be.
#[test]
fn a_page_that_starts_its_range_again_is_an_error() {
    let corpus = Corpus::new(SEED);
    let server = Answers::of(&corpus);
    let ask = Ask::Only(QueryClass::Page);
    let (tally, _) = talked(ask, &Touched::none(DOCUMENTS), &corpus, 2, |request| {
        let text = argv(request).swap_remove(1);
        server.answer(&encode_command(&[b"INF.QL", &text]))
    });
    assert_eq!((tally.completed[QueryClass::Page as usize], tally.errors), (1, 1));
    assert!(tally.first_error.is_some_and(|why| why.contains(" after ")));
}

/// No range ends inside its four pages, so a page that says it is the last has
/// lost the rest: whole or short, it is an error.
#[test]
fn a_range_that_ends_inside_its_pages_is_an_error() {
    let corpus = Corpus::new(SEED);
    let server = Answers::of(&corpus);
    for (kept, why) in [(PAGE_ITEMS / 2, "a page of 50 items"), (PAGE_ITEMS, "the range's last")] {
        let answer = |request: &[u8]| {
            let mut rows = rows_of(&server.answer(request));
            rows.truncate(kept);
            page_reply(None, &rows)
        };
        refused(Ask::Only(QueryClass::Page), answer, why);
    }
}

/// A cell left out of a page: a hundred items in order and in range, each the
/// corpus's own, and a document between them not there. One a write has named
/// may be anywhere.
#[test]
fn a_page_that_lost_a_document_is_an_error() {
    let corpus = Corpus::new(SEED);
    let server = Answers::of(&corpus);
    let ask = Ask::Only(QueryClass::Page);
    let without = |lost: usize, request: &[u8]| {
        let text = argv(request).swap_remove(1);
        let first = rows_of(&server.answer(&encode_command(&[b"INF.QL", &text])));
        let next = rows_of(&server.answer(&encode_command(&[b"INF.QL", &text, b"100"])));
        let mut rows: Page = first.into_iter().chain(next).collect();
        let document = index(rows.remove(lost).0.as_bytes()).expect("a key");
        rows.truncate(PAGE_ITEMS);
        (document, page_reply(Some(b"9"), &rows))
    };
    for lost in [0, 40, 99] {
        refused(ask, |request| without(lost, request).1, "no document ");
    }
    let touched = Touched::none(DOCUMENTS);
    let (tally, _) = talked(ask, &touched, &corpus, 1, |request| {
        let (document, reply) = without(40, request);
        touched.mark(document);
        reply
    });
    assert_eq!((tally.first_error, tally.owed), (None, 100));
}

/// The document a page ended on, again at the head of the next: in order, in
/// range, and an item short of what the page owes.
#[test]
fn an_item_repeated_across_a_cursor_is_an_error() {
    let corpus = Corpus::new(SEED);
    let server = Answers::of(&corpus);
    let ask = Ask::Only(QueryClass::Page);
    let (tally, _) = talked(ask, &Touched::none(DOCUMENTS), &corpus, 2, |request| {
        let words = argv(request);
        let from: &[u8] = if words.len() == 3 { b"99" } else { b"0" };
        let rows = rows_of(&server.answer(&encode_command(&[b"INF.QL", &words[1], from])));
        page_reply(Some(b"9"), &rows)
    });
    assert_eq!((tally.completed[QueryClass::Page as usize], tally.errors), (1, 1));
    assert!(tally.first_error.is_some_and(|why| why.contains(" twice at ")));
}

/// Two documents of one value on two pages: neither page lacks the other's,
/// and the second lacks its own.
#[test]
fn documents_of_one_value_may_stand_on_two_pages() {
    let corpus = Corpus::new(SEED);
    let untouched = Touched::none(DOCUMENTS);
    let order = Order(vec![(5, 1), (7, 2), (7, 3), (9, 4)]);
    let stored = stored(&corpus, &untouched, &order);
    let mut talk = QueryTalk::new(stored, Ask::Only(QueryClass::Page), open_window(), 1);
    let mut read = |items: &[(i64, u64)], from, before: &[u64]| {
        talk.items = items.to_vec();
        talk.complete(items.last().expect("an item").0, from, before)
    };
    assert_eq!(read(&[(5, 1), (7, 3)], 0, &[]), Ok(()), "document 2 may come next");
    assert_eq!(read(&[(7, 2), (9, 4)], 7, &[3]), Ok(()));
    assert_eq!(read(&[(9, 4)], 7, &[3]).expect_err("2 is gone"), "no document 2 at 7, in 7 to 9");
    assert_eq!(read(&[(7, 2), (7, 3), (9, 4)], 7, &[]), Ok(()), "a range's first value");
    assert!(read(&[(7, 3), (9, 4)], 7, &[]).is_err(), "and none of it on a page before");
    assert!(read(&[(5, 1), (6, 2), (7, 3)], 0, &[]).is_err(), "document 2 is not at 6");
    // A write moved it there: it stood where the page says, or owes nothing.
    untouched.mark(2);
    assert_eq!(read(&[(5, 1), (6, 2), (7, 3)], 0, &[]), Ok(()));
    assert_eq!(read(&[(5, 1), (7, 3), (9, 4)], 0, &[]), Ok(()));
}

/// Two documents of one value beside each other on a page, and two rows of one
/// value for an equality: each is right, and none is a repeat.
#[test]
fn documents_of_one_value_are_no_repeat() {
    let corpus = Corpus::new(SEED);
    let server = Answers::of(&corpus);
    let untouched = Touched::none(DOCUMENTS);
    let at = |document| corpus.integer(&FIELDS[0], document);
    let mut order = Order::of(&corpus, DOCUMENTS);
    let ([(low, _), (tied, moved)], high) = ([order.0[0], order.0[1]], order.0[99].0);
    // The second document takes the third's value.
    let shared = order.0[2].0;
    order.0[1] = (shared, moved);
    order.0.sort_unstable();
    assert!(tied < shared && at(moved) == tied);
    let mut rows: Page = order.0[..PAGE_ITEMS]
        .iter()
        .map(|&(_, document)| (key(document), server.document(document)))
        .collect();
    let row = rows.iter().position(|(name, _)| *name == key(moved)).expect("on the page");
    let digits = U_NUM.len() + tied.to_string().len();
    rows[row].1 = [U_NUM, shared.to_string().as_bytes(), &rows[row].1[digits..]].concat();
    let stored = stored(&corpus, &untouched, &order);
    let mut talk = QueryTalk::new(stored, Ask::Only(QueryClass::Page), open_window(), 1);
    let open = Open::new(QueryClass::Page, String::new(), [low, high]);
    assert_eq!(talk.follow(open, &page_reply(Some(b"9"), &rows)), Ok(()));
    assert_eq!(talk.tally.owed, 100);
    // The equality's: the document asked for is among others of its value.
    let reply = page_reply(None, &rows[1..3]);
    let asked = index(rows[1].0.as_bytes()).expect("a key");
    let answered = talk.point(asked, Some(shared), false, Rows::of(&reply).expect("rows"));
    assert_eq!(answered, Ok(()));
}

/// A page's rows, and what a wrong server makes of them: its cursor returned.
type Page = Vec<(String, Vec<u8>)>;
type Wrong = fn(&mut Page) -> Option<&'static [u8]>;

fn no_row(rows: &mut Page) -> Option<&'static [u8]> {
    rows.clear();
    None
}

fn a_row_less(rows: &mut Page) -> Option<&'static [u8]> {
    rows.pop();
    Some(b"9")
}

fn out_of_order(rows: &mut Page) -> Option<&'static [u8]> {
    rows.swap(40, 41);
    Some(b"9")
}

fn anothers_key(rows: &mut Page) -> Option<&'static [u8]> {
    rows[0].0 = rows[1].0.clone();
    Some(b"9")
}

/// A document in its place whose value is one less than the corpus's.
fn a_value_moved(rows: &mut Page) -> Option<&'static [u8]> {
    let value = u_num(&rows[50].1).expect("a value");
    let rest = rows[50].1.split_off(U_NUM.len() + value.to_string().len());
    rows[50].1 = [U_NUM, (value - 1).to_string().as_bytes(), &rest].concat();
    Some(b"9")
}

fn a_byte_off(rows: &mut Page) -> Option<&'static [u8]> {
    rows[99].1[900] ^= 1;
    Some(b"9")
}

fn no_u_num(rows: &mut Page) -> Option<&'static [u8]> {
    rows[7].1 = b"{\"z\":1}".to_vec();
    Some(b"9")
}

fn a_key_past_the_corpus(rows: &mut Page) -> Option<&'static [u8]> {
    rows[0].0 = "d:2000".into();
    Some(b"9")
}

fn a_foreign_key(rows: &mut Page) -> Option<&'static [u8]> {
    rows[0].0 = "e:1".into();
    Some(b"9")
}

#[test]
fn a_wrong_page_is_an_error_not_an_operation() {
    let corpus = Corpus::new(SEED);
    let server = Answers::of(&corpus);
    let wrongs: [(Wrong, &str); 9] = [
        (no_row, "a page of 0 items"),
        (a_value_moved, "is not the corpus's at"),
        (a_row_less, "a page of 99 items"),
        (out_of_order, " after "),
        (anothers_key, "not the corpus's"),
        (a_byte_off, "not the corpus's"),
        (no_u_num, "no $.u_num"),
        (a_key_past_the_corpus, "none of 2000"),
        (a_foreign_key, "a key: e:1"),
    ];
    for (wrong, why) in wrongs {
        let answer = |request: &[u8]| {
            let mut rows = rows_of(&server.answer(request));
            let cursor = wrong(&mut rows);
            page_reply(cursor, &rows)
        };
        refused(Ask::Only(QueryClass::Page), answer, why);
    }
}

fn rows_of(reply: &[u8]) -> Page {
    let owned = |(key, body): (&[u8], &[u8])| {
        (String::from_utf8(key.to_vec()).expect("a key"), body.to_vec())
    };
    Rows::of(reply).expect("a page").map(owned).collect()
}

/// An item outside the statement's range, in order or not.
#[test]
fn an_item_outside_its_range_is_an_error() {
    let corpus = Corpus::new(SEED);
    let server = Answers::of(&corpus);
    let all = server.page([0, i64::MAX], 0);
    let wide = server.reply((Some(100), all.1));
    let untouched = Touched::none(DOCUMENTS);
    let order = Order::of(&corpus, DOCUMENTS);
    let stored = stored(&corpus, &untouched, &order);
    let mut talk = QueryTalk::new(stored, Ask::Only(QueryClass::Page), open_window(), 1);
    let [first, last] = [0, PAGE_ITEMS - 1].map(|at| server.by_u_num[at].0);
    for (range, right) in [
        ([first, last], true),
        ([first + 1, last], false),
        ([first, last - 1], false),
        ([0, first], false),
    ] {
        let open = Open::new(QueryClass::Page, String::new(), range);
        assert_eq!(talk.follow(open, &wide).is_ok(), right, "{range:?}");
    }
}

#[test]
fn a_wrong_point_is_an_error_not_an_operation() {
    let corpus = Corpus::new(SEED);
    let server = Answers::of(&corpus);
    let [equality, get] = [QueryClass::Equality, QueryClass::Get].map(Ask::Only);
    // The answer of another document than the one asked for.
    let other = |request: &[u8]| {
        let right = server.answer(request);
        let (key, _) = Rows::of(&right).expect("a page").next().expect("a row");
        server.reply((None, vec![(index(key).expect("a key") + 1) % DOCUMENTS]))
    };
    refused(equality, other, " for d:");
    refused(equality, |_| server.reply((None, Vec::new())), "a point without d:");
    refused(equality, |_| b"-BUSY a page is held\r\n".to_vec(), "-BUSY");
    // The document asked for beside one its condition refuses, twice, and as
    // the first of more.
    let asked = |request: &[u8]| rows_of(&server.answer(request)).swap_remove(0);
    let beside = |request: &[u8]| {
        let mut rows = vec![asked(request)];
        let next = (index(rows[0].0.as_bytes()).expect("a key") + 1) % DOCUMENTS;
        rows.push((key(next), server.document(next)));
        page_reply(None, &rows)
    };
    for point in [equality, Ask::Only(QueryClass::Key)] {
        refused(point, beside, " for d:");
        refused(point, |request| page_reply(None, &[asked(request), asked(request)]), " twice");
        refused(point, |request| page_reply(Some(b"9"), &[asked(request)]), " goes on");
    }
    refused(get, |_| framed(b"{}"), "not the corpus's");
    refused(get, |_| b"$-1\r\n".to_vec(), "$-1");
    refused(get, |_| b"-LOADING\r\n".to_vec(), "-LOADING");
}

/// A document a write has named is not compared, and is counted as such; its
/// place in the page still is.
#[test]
fn a_written_document_is_not_compared() {
    let corpus = Corpus::new(SEED);
    let server = Answers::of(&corpus);
    let ask = Ask::Only(QueryClass::Get);
    let touched = Touched::none(DOCUMENTS);
    for document in (0..DOCUMENTS).filter(|document| *document != 65) {
        touched.mark(document);
    }
    assert!(!touched.holds(65) && touched.holds(64) && touched.holds(1), "a bit each");
    let (tally, _) = talked(ask, &touched, &corpus, 8, |_| framed(b"{\"u_num\":1}"));
    assert_eq!((tally.errors, tally.written, tally.checked), (0, 8, 0));
    let (tally, _) = talked(ask, &touched, &corpus, 8, |request| server.answer(request));
    assert_eq!((tally.completed[QueryClass::Get as usize], tally.written), (8, 8));
    // Its value moved, so the statement that names the old one finds nothing.
    let equality = Ask::Only(QueryClass::Equality);
    let (tally, _) = talked(equality, &touched, &corpus, 8, |_| server.reply((None, Vec::new())));
    assert_eq!((tally.errors, tally.written), (0, 8));
    assert_eq!(tally.completed[QueryClass::Equality as usize], 8);
    // An index that kept the entry a write moved answers a document that no
    // longer holds the value named.
    let stale = |request: &[u8]| {
        let (key, _) = rows_of(&server.answer(request)).swap_remove(0);
        page_reply(None, &[(key, b"{\"u_num\":1}".to_vec())])
    };
    let (tally, _) = talked(equality, &touched, &corpus, 8, stale);
    assert_eq!(tally.errors, 8);
}

/// A `.SCAN` page is in no order and may be short under a cursor; an equality
/// on a value many documents hold answers a page of them.
#[test]
fn a_page_that_owes_no_order_is_right_in_any() {
    let corpus = Corpus::new(SEED);
    let server = Answers::of(&corpus);
    let untouched = Touched::none(DOCUMENTS);
    let any = |_: &[u8]| server.reply((Some(7), vec![9, 2, 1_400, 3]));
    for class in [QueryClass::Scan, QueryClass::Crowded] {
        let (tally, _) = talked(Ask::Only(class), &untouched, &corpus, 5, any);
        assert_eq!((tally.first_error, tally.completed[class as usize]), (None, 5));
    }
}

/// Two hundred equalities over 64 texts repeat them; as many over the corpus
/// hardly repeat one.
#[test]
fn hot_texts_repeat_and_uniform_ones_do_not() {
    let corpus = Corpus::new(SEED);
    let server = Answers::of(&corpus);
    let distinct = |ask| {
        let untouched = Touched::none(DOCUMENTS);
        let (tally, texts) =
            talked(ask, &untouched, &corpus, 200, |request| server.answer(request));
        assert_eq!(tally.first_error, None);
        texts.into_iter().collect::<std::collections::BTreeSet<_>>().len()
    };
    assert!(distinct(Ask::HotTexts) <= HOT_TEXTS as usize);
    assert!(distinct(Ask::Only(QueryClass::Equality)) > 180);
}

/// The mix's three classes in their proportions of a hundred, and none of a
/// class left out.
#[test]
fn a_mix_draws_its_classes_by_their_weights() {
    const CLASSES: [QueryClass; 3] = [QueryClass::Equality, QueryClass::Page, QueryClass::Scan];
    let of = |equalities, pages| {
        let hundred: Vec<_> = (0..100).map(|at| Ask::class_of(at, equalities, pages)).collect();
        CLASSES.map(|class| hundred.iter().filter(|&&one| one == class).count())
    };
    assert_eq!((of(60, 30), of(60, 40)), ([60, 30, 10], [60, 40, 0]));
    let corpus = Corpus::new(SEED);
    let untouched = Touched::none(DOCUMENTS);
    let ask = Ask::Mixed { equalities: 60, pages: 30 };
    let order = Order::of(&corpus, DOCUMENTS);
    let mut talk = QueryTalk::new(stored(&corpus, &untouched, &order), ask, open_window(), 3);
    let drawn: Vec<_> = (0..1_000).map(|_| talk.class()).collect();
    assert!(CLASSES.iter().all(|class| drawn.contains(class)), "each is drawn");
}

/// A slot a full pipeline skipped is a latency of what it waited, not a hole
/// in the tail; before the window it is nothing.
#[test]
fn a_skipped_slot_is_the_wait_until_its_connection_was_free() {
    let corpus = Corpus::new(SEED);
    let untouched = Touched::none(DOCUMENTS);
    let window = open_window();
    let order = Order::of(&corpus, DOCUMENTS);
    let talk = |ask| QueryTalk::new(stored(&corpus, &untouched, &order), ask, window, 1);
    let freed = window.from + Duration::from_millis(9);
    let mut page = talk(Ask::Only(QueryClass::Page));
    page.skipped(window.from, freed);
    page.skipped(window.from - Duration::from_nanos(1), freed);
    let read = &page.tally.latency[QueryClass::Page as usize];
    assert_eq!((read.count(), read.max()), (1, 9_000_000));
    assert_eq!(page.tally.completed, [0; QueryClass::ALL.len()], "it was never sent");
    let mut mix = talk(Ask::Mixed { equalities: 60, pages: 30 });
    mix.skipped(window.from, freed);
    assert!(mix.tally.latency.iter().all(|read| read.count() == 0), "it has no class");
}

/// A `.SCAN` whose table was rebuilt under its cursor ends its statement: a
/// count of its own, no error, and the next request opens another.
#[test]
fn a_restarted_scan_is_counted_apart() {
    let corpus = Corpus::new(SEED);
    let restarted = [SCAN_RESTARTED, b": rebuilt\r\n"].concat();
    let ask = Ask::Only(QueryClass::Scan);
    let (tally, texts) = talked(ask, &Touched::none(DOCUMENTS), &corpus, 2, |_| restarted.clone());
    assert_eq!((tally.restarts, tally.errors, tally.statements), (2, 0, 2));
    refused(Ask::Only(QueryClass::Page), |_| restarted.clone(), "-ERR scan restarted");
    assert!(texts.iter().all(|words| words.len() == 2));
}

/// A range holds what a statement's four pages need, wherever it falls.
#[test]
fn a_range_holds_more_than_its_pages_carry() {
    let mut rng = SplitMix64::new(5);
    let documents = 1_000_000;
    let values = 1i64 << UNIFORM_BITS;
    for _ in 0..1_000 {
        let [low, high] = range(&mut rng, documents);
        assert!(low >= 0 && high < values);
        let held = (high - low) as f64 / values as f64 * documents as f64;
        assert!((held - RANGE_DOCUMENTS as f64).abs() < 1.0, "{held}");
    }
    let [low, high] = range(&mut rng, 100);
    assert_eq!((low, high), (0, values - 1), "a small corpus gives its whole width");
}

/// The connections' tallies are one: every count is summed, and the first
/// error is the first connection's that had one.
#[test]
fn a_legs_tally_is_its_connections_sum() {
    let of = |at: u64, error: Option<&str>| {
        let mut tally = Tally::new();
        for class in QueryClass::ALL {
            tally.completed[class as usize] = at;
            tally.latency[class as usize].record(at);
        }
        [tally.statements, tally.pages, tally.checked] = [at * 2, at * 3, at * 5];
        [tally.written, tally.restarts, tally.errors] = [at * 7, at * 11, at * 13];
        tally.owed = at * 17;
        tally.first_error = error.map(str::to_owned);
        tally
    };
    let mut sum = of(1, None);
    sum.merge(of(2, Some("the second")));
    sum.merge(of(4, Some("the third")));
    assert_eq!(sum.completed, [7; QueryClass::ALL.len()]);
    assert!(sum.latency.iter().all(|read| (read.count(), read.max()) == (3, 4)));
    assert_eq!([sum.statements, sum.pages, sum.checked], [14, 21, 35]);
    assert_eq!([sum.written, sum.restarts, sum.errors, sum.owed], [49, 77, 91, 119]);
    assert_eq!(sum.first_error.as_deref(), Some("the second"));
}

/// What follows its cursors holds one request in flight.
#[test]
fn a_statement_of_pages_follows_its_cursor_and_a_point_none() {
    let follows = QueryClass::ALL.map(|class| (class, Ask::Only(class).follows_cursors()));
    for (class, follows) in follows {
        assert_eq!(follows, matches!(class, QueryClass::Page | QueryClass::Scan));
    }
    assert!(!Ask::HotTexts.follows_cursors());
    assert!(Ask::Mixed { equalities: 60, pages: 30 }.follows_cursors());
}

/// A reply that frames and is no page, or no document, is refused whole.
#[test]
fn a_reply_that_is_no_answer_is_refused() {
    let page: [(&[u8], &str); 3] = [
        (b"*2\r\n$-1\r\n*3\r\n$3\r\nd:1\r\n$2\r\n{}\r\n$3\r\nd:2\r\n", "*2"),
        (b"*1\r\n$-1\r\n", "*1"),
        (b"-ERR no such index\r\n", "-ERR no such index"),
    ];
    for (reply, why) in page {
        for class in [QueryClass::Page, QueryClass::Scan, QueryClass::Key] {
            refused(Ask::Only(class), |_| reply.to_vec(), why);
        }
    }
    refused(Ask::Only(QueryClass::Get), |_| b"$-1\r\n".to_vec(), "$-1");
    let two = |_: &[u8]| b"$2\r\n{}\r\n$2\r\n{}\r\n".to_vec();
    refused(Ask::Only(QueryClass::Get), two, "$2");
    // A key with no document: the page is a pair short of what its header says.
    let short = |_: &[u8]| b"*2\r\n$-1\r\n*2\r\n$3\r\nd:1\r\n:1\r\n".to_vec();
    refused(Ask::Only(QueryClass::Scan), short, "a page of 1 items holds 0");
}

/// An answer's rate is the window's its reply fell in, its latency the
/// window's its slot did.
#[test]
fn a_reply_after_the_window_is_a_latency_and_no_completion() {
    let corpus = Corpus::new(SEED);
    let server = Answers::of(&corpus);
    let untouched = Touched::none(DOCUMENTS);
    let window = open_window();
    let ask = Ask::Only(QueryClass::Get);
    let order = Order::of(&corpus, DOCUMENTS);
    let mut talk = QueryTalk::new(stored(&corpus, &untouched, &order), ask, window, 1);
    let tick = Duration::from_nanos(1);
    for (slot, done) in [
        (window.from - tick, window.from),
        (window.to - tick, window.to),
        (window.to, window.to + tick),
    ] {
        let mut tx = Vec::new();
        let asked = talk.ask(&mut tx).expect("a request");
        let at = SentAt { intended: slot, sent: slot };
        talk.answered(asked, at, done, &server.answer(&tx));
    }
    let get = QueryClass::Get as usize;
    assert_eq!((talk.tally.completed[get], talk.tally.latency[get].count()), (1, 1));
}

/// Which legs owe a leg on every cell, and which read their pages against the
/// corpus's order.
#[test]
fn a_leg_owes_every_cell_or_an_order_by_what_it_asks() {
    use QueryClass::{Crowded, Equality, Get, Key, Page, Scan};
    let of = |ask: Ask| (ask.asks_every_cell(), ask.reads_ranges());
    let one = |class| of(Ask::Only(class));
    assert_eq!([Equality, Crowded].map(one), [(true, false); 2]);
    assert_eq!([Key, Get, Scan].map(one), [(false, false); 3]);
    assert_eq!(one(Page), (true, true));
    assert_eq!(of(Ask::HotTexts), (true, false));
    let mixed = |pages| of(Ask::Mixed { equalities: 60, pages });
    assert_eq!([mixed(0), mixed(30)], [(false, false), (false, true)]);
}
