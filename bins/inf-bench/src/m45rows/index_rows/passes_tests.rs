//! What a history of sessions lets the next one read, each rule by the shortest
//! history that asks it.

use super::super::tests::price_session;
use super::super::{
    Log, Measurements, Part, count, disturbed, on_file, once_more, one_part, refused,
};
use super::*;

const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const FOUR: &str = "idx_pair_ns_4";

/// The entries of `lines`, where `<gate> <server> <harness> <word>` stands for
/// a session's `read` line at 2,000 ns, its plants held, each at a price of
/// its own: 1,930.5 ns and one more a line.
fn history(lines: &[&str]) -> Vec<Entry> {
    let digest = |name: &str| if name == "a" { A } else { B };
    let whole = |(at, line): (usize, &&str)| match line.split(' ').collect::<Vec<_>>()[..] {
        [server @ ("a" | "b"), harness, word] => {
            let (server, harness, read_ns) = (digest(server), digest(harness), 1930 + at);
            format!("read {FOUR} {server} {harness} 2000 {read_ns}.5 held {word}\n")
        }
        ["begin", server] => format!("begin {} {A}\n", digest(server)),
        _ => format!("{line}\n"),
    };
    parse(&lines.iter().enumerate().map(whole).collect::<String>()).expect("a history")
}

fn next(lines: &[&str], server: &str, harness: &str) -> Result<usize, String> {
    let digest = |name: &str| if name == "a" { A } else { B }.to_owned();
    let now = Binaries { server: digest(server), harness: digest(harness) };
    standing(&history(lines), FOUR, &now, 2_000.0)
}

fn shut(lines: &[&str], server: &str, harness: &str, because: &str) {
    let why = next(lines, server, harness).expect_err("a shut row");
    assert!(why.contains(because), "{why}");
}

const CHANGE: &str = "change M4.5-S70 60";

/// Three passes are three of one server binary and one harness, at one limit.
#[test]
fn passes_add_up_on_one_binary_one_harness_and_one_limit() {
    assert_eq!(next(&[], "a", "a"), Ok(0));
    let read = ["a a PASS", "a a PASS", "b a PASS", "a b PASS", "a a PASS"];
    assert_eq!(next(&read, "a", "a"), Ok(ASKED));
    assert_eq!(next(&read, "b", "a"), Ok(1));
    assert_eq!(next(&read, "a", "b"), Ok(1));
    assert_eq!(next(&read, "b", "b"), Ok(0));
    let now = Binaries { server: A.to_owned(), harness: A.to_owned() };
    let entries = history(&read);
    assert_eq!(standing(&entries, FOUR, &now, 1_990.0), Ok(0), "judged at another limit");
    assert_eq!(standing(&entries, "idx_pair_ns_1", &now, 2_000.0), Ok(0), "the other row's");
    let line = format!("read {FOUR} {A} {A} 2000 1890.25 held PASS");
    assert_eq!(next(&["a a PASS", &line, &line, &line], "a", "a"), Ok(2), "a line copied");
}

/// A dear or an undecided price shuts its row to every binary; a named change
/// opens it, and not to a binary that has read so.
#[test]
fn only_a_named_change_opens_a_shut_row() {
    for word in ["RED", "UNRESOLVED"] {
        let read = format!("a a {word}");
        let named = "only a named change of the indexed write opens it";
        for server in ["a", "b"] {
            shut(&["a a PASS", &read], server, "a", named);
            shut(&["a a PASS", &read], server, "b", named);
        }
        shut(&[CHANGE, &read], "b", "a", named);
        shut(&[&read, CHANGE], "a", "a", "is not in this binary");
        assert_eq!(next(&[&read, CHANGE], "b", "a"), Ok(0));
        let passed = [&*read, CHANGE, "b a PASS", "b a PASS", "b a PASS"];
        assert_eq!(next(&passed, "b", "a"), Ok(ASKED));
        shut(&[&read, CHANGE, "b a PASS", "b a RED"], "b", "a", named);
        // The change is in no binary that a run had before it, whose passes
        // would else be taken up again.
        let earlier = ["b a PASS", "b a PASS", &read, CHANGE];
        shut(&earlier, "b", "a", "is not in this binary");
        shut(&["begin b", "b a NONE", &read, CHANGE], "b", "a", "is not in this binary");
        shut(&["begin b", &read, CHANGE], "b", "a", "is not in this binary");
        // The last change named is the one that counts.
        let twice = [&*read, CHANGE, &read, CHANGE];
        assert_eq!(next(&twice, "b", "a"), Ok(0), "a second change opens it again");
    }
    let entries = history(&["a a RED"]);
    let now = Binaries { server: A.to_owned(), harness: A.to_owned() };
    assert_eq!(standing(&entries, "idx_pair_ns_1", &now, 2_000.0), Ok(0), "the other row's");
}

/// A planted red that read otherwise ends its harness, not the server, and
/// leaves a red a red.
#[test]
fn a_harness_whose_plant_failed_reads_no_more() {
    let failed = |word: &str| format!("read {FOUR} {A} {A} 2000 1930.5 failed {word}");
    let withheld = failed("NONE");
    shut(&["a a PASS", &withheld], "a", "a", "a planted red read otherwise");
    shut(&["a a PASS", &withheld], "b", "a", "a planted red read otherwise");
    assert_eq!(next(&["a a PASS", &withheld], "a", "b"), Ok(0), "three again");
    shut(&[&failed("RED")], "a", "b", "RED at 1930.5 ns");
}

/// A run without a word is run again once on a server binary, and one that
/// ended before its word is such a run.
#[test]
fn a_run_without_a_word_is_run_again_once() {
    assert_eq!(next(&["begin a", "a a NONE", "begin a", "a a PASS"], "a", "a"), Ok(1));
    let gave = "2 runs on server";
    shut(&["begin a", "a a NONE", "begin a", "a a NONE"], "a", "b", gave);
    shut(&["begin a", "begin a"], "a", "a", gave);
    shut(&["begin a", "begin a", "a a NONE"], "a", "a", gave);
    shut(&["a a NONE", "begin a"], "a", "a", gave);
    assert_eq!(next(&["a a NONE", "a a NONE"], "b", "a"), Ok(0), "another binary");
    assert_eq!(next(&["begin b", "a a NONE"], "a", "a"), Ok(0), "one each");
    // A run whose line for this row was lost gave it no word.
    let one = format!("read idx_pair_ns_1 {A} {A} 2000 1830.5 held PASS");
    shut(&["begin a", &one, "begin a", &one], "a", "a", gave);
    let other = format!("read idx_pair_ns_1 {A} {A} 2000 1930.5 held NONE");
    assert_eq!(next(&[&other, &other], "a", "a"), Ok(0), "the other row's");
    let failed = format!("read {FOUR} {A} {A} 2000 1930.5 failed NONE");
    assert_eq!(next(&[&failed, &failed], "a", "b"), Ok(0), "the harness's fault, not the row's");
}

/// What the file says that is not understood is no history.
#[test]
fn a_line_that_does_not_parse_refuses_the_file() {
    let read = |tail: &str| format!("read {FOUR} {A} {A} {tail}");
    for bad in [
        "pass",
        "begin aa bb",
        &format!("begin {A} {}", "z".repeat(32)),
        &format!("begin {} {A}", "z".repeat(32)),
        "change M4.5-S70",
        "change M4.5-S70 0",
        "change M4.5-S70 -60",
        "change M4.5-S70 inf",
        "change M4.5-S70 some",
        &read("2000 1930.5 held GOOD"),
        &read("2000 1930.5 kept PASS"),
        &read("2000 1930.5 held"),
        &format!("read idx_write_4 {A} {A} 2000 1930.5 held PASS"),
        &format!("read {FOUR} {A} short 2000 1930.5 held PASS"),
    ] {
        let why = parse(&format!("# a note\n\n{bad}\n")).expect_err(bad);
        assert!(why.starts_with("line 3: "), "{why}");
    }
    // The next line would be written on to it.
    let cut = parse(&read("2000 1930.5 held PASS")).expect_err("no end");
    assert_eq!(cut, "its last line has no end");
}

/// A book on a file of its own, read by two programs that stand in for the
/// server and the harness.
fn book(name: &str, text: &str) -> (Book, std::path::PathBuf) {
    let path = std::env::temp_dir().join(format!("price-log-{name}-{}", std::process::id()));
    std::fs::write(&path, text).expect("a file");
    let now = Binaries { server: A.to_owned(), harness: B.to_owned() };
    let path_text = path.to_string_lossy().into_owned();
    let (lock, entries) = Book::locked(&path_text).expect("a history");
    (Book { path: path_text, _lock: lock, entries, now }, path)
}

/// A run that ended while its replicates ran once more says what the clock
/// told: the row is undecided. One that went on has its later word.
#[test]
fn a_run_that_ends_in_its_second_round_is_undecided() {
    let opens = "AGAIN at 1930.5 ns";
    shut(&["a a AGAIN"], "a", "a", opens);
    shut(&["a a AGAIN"], "b", "a", "only a named change");
    shut(&["begin a", "a a AGAIN", "begin a", "a a PASS"], "a", "a", "AGAIN at 1931.5 ns");
    let other = format!("read idx_pair_ns_1 {A} {A} 2000 1830.5 held PASS");
    shut(&["a a AGAIN", &other], "a", "a", opens);
    assert_eq!(next(&["a a AGAIN", CHANGE], "b", "a"), Ok(0), "a named change");
    assert_eq!(next(&["begin a", "a a AGAIN", &other, "a a PASS"], "a", "a"), Ok(1));
    shut(&["a a AGAIN", "a a RED"], "a", "a", "RED at 1931.5 ns");
    // The box took its word later: run again once, as any other.
    assert_eq!(next(&["begin a", "a a AGAIN", "a a NONE"], "a", "a"), Ok(0));
    shut(&["begin a", "a a AGAIN", "a a NONE", "a a NONE"], "a", "a", "gave no word");
}

/// What a session writes is what the next run reads, and its own standing.
#[test]
fn a_session_is_written_as_it_is_read_back() {
    let gates = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/milestones/m4.5-gates.toml");
    let gates = crate::gates::load(gates).expect("the gates file");
    let (mut book, path) = book("written", "# before the first pass\n");
    book.begin().expect("begun");
    let session = price_session([Verdict::Pass, Verdict::Unresolved], &[]);
    let mut m = Measurements::owing(crate::gates::Reader::ALL);
    book.end(&session, &gates).expect("ended");
    count(&session, &gates, Some(&book), &mut m).expect("counted");
    let told = m.notes.join("; ");
    assert!(told.contains("idx_pair_ns_1 stands at 1 of 3 passes; "), "{told}");
    assert!(told.contains("idx_pair_ns_4 stands at SHUT (UNRESOLVED at "), "{told}");
    let text = std::fs::read_to_string(&path).expect("the file");
    assert_eq!(parse(&text), Ok(book.entries.clone()));
    assert_eq!(book.standing("idx_pair_ns_1", &gates), Ok(1));
    assert!(book.standing(FOUR, &gates).is_err_and(|why| why.starts_with("UNRESOLVED at ")));
    let failed = price_session([Verdict::Void("apart".into()), Verdict::Red], &["planted: PASS"]);
    book.end(&failed, &gates).expect("ended");
    assert!(book.standing("idx_pair_ns_1", &gates).is_err_and(|why| why.contains("planted")));
    std::fs::remove_file(&path).expect("removed");
    let gone = book.begin().expect_err("a history that went away");
    assert!(gone.contains("--price-log"), "{gone}");
    assert!(!path.exists(), "and it is not begun again");
}

/// A run is on file before its first leg, and its word before a figure of it
/// is shown; a session that broke leaves its line alone, one with no word.
#[test]
fn a_run_is_on_file_before_it_is_seen() {
    let gates = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/milestones/m4.5-gates.toml");
    let gates = crate::gates::load(gates).expect("the gates file");
    let (book, path) = book("order", "");
    let mut log = Log::default();
    let begun = format!("begin {A} {B}\n");
    let broken = |log: &mut Log| {
        assert_eq!(std::fs::read_to_string(&path).expect("the file"), begun);
        log.leg("docs0", "a leg");
        log.note("a price".into());
        let shown = log.held.as_ref().map(|held| held.lines.as_str());
        assert_eq!(shown, Some("  docs0: a leg\nindex-rows: a price\n"));
        let decided = price_session([Verdict::Pass, Verdict::Red], &[]);
        assert_eq!(once_more(&decided.rows, &gates, log), Ok(false));
        assert_eq!(std::fs::read_to_string(&path).expect("the file"), begun, "no word of it");
        Err("the node ended".into())
    };
    let shown = |lines: &str| assert!(lines.starts_with("  docs0: a leg\n"));
    let (book, ended) = on_file(book, &gates, &mut log, broken, shown).expect("on file");
    assert!(ended.is_err() && log.held.is_none(), "shown now");
    assert_eq!(book.standing(FOUR, &gates), Ok(0), "run again once");
    let red = |log: &mut Log| {
        log.note("a price".into());
        Ok(price_session([Verdict::Pass, Verdict::Red], &[]))
    };
    let seen = |lines: &str| {
        let text = std::fs::read_to_string(&path).expect("the file");
        assert!(text.ends_with(" RED\n") && lines == "index-rows: a price\n", "{text}{lines}");
    };
    let (book, ended) = on_file(book, &gates, &mut log, red, seen).expect("on file");
    assert!(ended.is_ok());
    assert!(book.standing(FOUR, &gates).is_err_and(|why| why.starts_with("RED at ")));
    std::fs::remove_file(&path).expect("removed");
    let lost = on_file(book, &gates, &mut log, |_| unreachable!("no leg runs"), |_| {});
    assert!(lost.err().is_some_and(|why| why.contains("--price-log")));
}

/// The undecided row, and it alone, is on file before its replicates run once
/// more, so a run ended by the clock is no run without a word.
#[test]
fn an_undecided_row_is_on_file_before_its_second_round() {
    let gates = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/milestones/m4.5-gates.toml");
    let gates = crate::gates::load(gates).expect("the gates file");
    let undecided = price_session([Verdict::Pass, Verdict::Unresolved], &[]);
    assert_eq!(once_more(&undecided.rows, &gates, &mut Log::default()), Ok(true), "a smoke");
    let (book, path) = book("again", "");
    let ended = |log: &mut Log| {
        assert_eq!(once_more(&undecided.rows, &gates, log), Ok(true));
        let text = std::fs::read_to_string(&path).expect("the file");
        let lines: Vec<&str> = text.lines().skip(1).collect();
        assert!(lines.len() == 1 && lines[0].starts_with(&format!("read {FOUR} ")), "{text}");
        assert!(lines[0].ends_with(" held AGAIN"), "{text}");
        Err("ended".into())
    };
    let (book, _) = on_file(book, &gates, &mut Log::default(), ended, |_| {}).expect("on file");
    assert!(book.standing(FOUR, &gates).is_err_and(|why| why.starts_with("AGAIN at ")));
    assert_eq!(book.standing("idx_pair_ns_1", &gates), Ok(0), "beside it, a run without a word");
    std::fs::remove_file(&path).expect("removed");
}

/// A box that did not stay as it was checked leaves the session no word: its
/// red shuts nothing, and its plant's word is not the harness's.
#[test]
fn a_disturbed_session_has_no_word() {
    let gates = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/milestones/m4.5-gates.toml");
    let gates = crate::gates::load(gates).expect("the gates file");
    let (mut book, path) = book("disturbed", "");
    let mut session = price_session([Verdict::Pass, Verdict::Red], &["planted: PASS"]);
    disturbed(&mut session, "cpu0 throttled");
    let void = Verdict::Void("cpu0 throttled".into());
    assert!(session.rows.iter().all(|row| row.verdict == void));
    assert_eq!((session.faults.len(), session.planted.len()), (1, 0), "told, not the harness's");
    book.end(&session, &gates).expect("ended");
    assert_eq!(book.standing(FOUR, &gates), Ok(0), "run again");
    std::fs::remove_file(&path).expect("removed");
}

/// The words of one part, read as `text` before it and by a box that reads
/// `after` once its legs ended: what stands on file, and what is told.
fn part(part: Part, text: &str, after: Option<&str>) -> (String, Measurements) {
    let gates = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/milestones/m4.5-gates.toml");
    let gates = crate::gates::load(gates).expect("the gates file");
    let (kept, path) = book(&format!("part-{}-{}", text.len(), after.is_some()), text);
    let (mut kept, mut m) = (Some(kept), Measurements::owing(crate::gates::Reader::ALL));
    let read = |_: &mut Log| {
        assert!(!text.contains("RED"), "a shut row was read");
        Ok(price_session([Verdict::Pass, Verdict::Red], &[]))
    };
    let after = || after.map(str::to_owned);
    one_part(part, &mut kept, &gates, Log::default(), read, after, &mut m).expect("told");
    assert!(kept.is_some(), "the next part has the book");
    let written = std::fs::read_to_string(&path).expect("the file");
    std::fs::remove_file(&path).expect("removed");
    (written, m)
}

/// A price part is written with its word, and with none where the box did not
/// stay as it was checked; another part's session loses its word alike and
/// writes nothing. A shut row is not read.
#[test]
fn a_part_has_its_word_by_the_box_after_it() {
    let words = |text: &str| -> Vec<String> {
        text.lines().map(|line| line.rsplit(' ').next().unwrap_or_default().to_owned()).collect()
    };
    let (text, calm) = part(Part::Writes, "", None);
    assert_eq!(words(&text), [B, "PASS", "RED"]);
    assert!(calm.notes.join("; ").contains("idx_pair_ns_1 stands at 1 of 3 passes"));
    assert!(calm.failures().iter().all(|why| !why.contains("VOID")), "{:?}", calm.failures());
    let (text, hot) = part(Part::Writes, "", Some("cpu0 throttled"));
    assert_eq!(words(&text), [B, "NONE", "NONE"]);
    let void = |m: &Measurements| {
        m.failures().iter().filter(|why| why.contains("VOID") && why.contains("throttled")).count()
    };
    assert_eq!(void(&hot), 2, "{:?}", hot.failures());
    let (text, other) = part(Part::Queries, "", Some("cpu0 throttled"));
    assert_eq!((text.as_str(), void(&other)), ("", 2), "every part's session");
    assert!(!other.notes.join("; ").contains("stands at"), "no price of it is counted");
    let shut = format!("read {FOUR} {A} {A} 2000 2110.5 held RED\n");
    let (text, unread) = part(Part::Writes, &shut, None);
    assert_eq!(text, shut, "and not begun");
    assert!(unread.failures().iter().any(|why| why.contains("not read, SHUT (RED at")));
}

/// A part that broke fails the run by its name, beside what its log holds.
#[test]
fn a_broken_part_is_told() {
    let (mut log, mut m) = (Log::default(), Measurements::owing(crate::gates::Reader::ALL));
    log.note("a leg".into());
    log.note("another".into());
    let broken = |_: &mut Log| Err("the node ended".to_owned());
    one_part(Part::Boot, &mut None, &[], log, broken, || None, &mut m).expect("told");
    assert_eq!(m.notes, ["a leg", "another"]);
    assert!(m.failures().iter().any(|why| why.contains("boot: INVALID (the node ended)")));
}

/// One shut row stops both: an exit reads them on one server binary, and the
/// next must be another.
#[test]
fn a_shut_row_is_told_and_its_neighbour_is_not_read() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/milestones/m4.5-gates.toml");
    let gates = crate::gates::load(path).expect("the gates file");
    let (mut open, path) = book("refused", "");
    let mut m = Measurements::owing(crate::gates::Reader::ALL);
    assert!(!refused(&open, &gates, &mut m));
    assert_eq!(m.failures(), [""; 0]);
    open.entries = history(&["b b RED"]);
    assert!(refused(&open, &gates, &mut m));
    let was = format!("RED at 1930.5 ns on server {B}");
    let shut = format!(
        "{FOUR}: not read, SHUT ({was}: only a named change of the indexed write opens it)"
    );
    assert_eq!(m.failures(), ["idx_pair_ns_1: not read, beside a shut row", &*shut]);
    std::fs::remove_file(path).expect("removed");
}

/// No file named, and one that is not there, refuse the run before its legs.
#[test]
fn a_run_with_no_history_is_refused() {
    let flags = |args: &[&str]| {
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        Flags::parse(&args, &[], &["price-log"]).expect("flags")
    };
    let harness = std::env::current_exe().expect("this binary");
    let harness = crate::node::NodeFile::for_test(&harness.to_string_lossy());
    let refused = |args: &[&str]| Book::open(&flags(args), &harness).err().expect("refused");
    assert!(refused(&[]).contains("need --price-log FILE"));
    assert!(refused(&["--price-log", "/no/such/file"]).contains("/no/such/file"));
    let (held, path) = book("opened", "");
    let text = path.to_string_lossy();
    assert!(refused(&["--price-log", &text]).contains("another run holds it"));
    drop(held);
    let opened = Book::open(&flags(&["--price-log", &text]), &harness).expect("an empty history");
    assert_eq!((opened.entries.len(), &opened.now.server), (0, &opened.now.harness));
    drop(opened);
    std::fs::write(&path, "pass\n").expect("a bad line");
    assert!(refused(&["--price-log", &text]).contains("line 1: "));
    std::fs::remove_file(&path).expect("removed");
}
