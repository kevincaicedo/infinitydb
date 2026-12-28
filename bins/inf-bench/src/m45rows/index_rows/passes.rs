//! What the earlier passes of a price row say of the next one. An exit stands
//! on three passes of one server binary, one harness and one limit, a boot
//! each (ADR-0270 D5.2), and no run knows the others: each is written to the
//! file `--price-log` names and read back before the next.
//!
//! A row that read `RED` or `UNRESOLVED` is shut. Another server binary does
//! not open it: every merge makes one, and three passes on the next would be a
//! retry until green. A change of the indexed write does, once a person has
//! named it in the file with the nanoseconds it is to save, on a binary that
//! no run before that line had. A harness whose planted red did not read red
//! gives no further pass, and a run without a word is run again once on a
//! binary. No figure of a run is shown before its word is on file, or a person
//! could end the run that reads dear and call it wordless. The clock tells one:
//! a run whose row is undecided takes its replicates once more. So that is on
//! file before they run (`AGAIN`), and a run that ends there leaves the row as
//! an `UNRESOLVED` does.
//!
//! The file is the only history, so what cannot be read refuses the run: no
//! file, a line that does not parse, a last line cut short, another run that
//! holds it. The first pass starts from an empty one.
//!
//! ```text
//! begin <server> <harness>
//! read <gate> <server> <harness> <limit ns> <read ns> <held|failed> <word>
//! change <ticket> <expected ns>
//! ```

use std::fs::{File, OpenOptions};
use std::io::{Read as _, Write as _};

use super::{Bar, PRICES, Row, Session, Verdict};
use crate::cli::Flags;
use crate::gates::Gate;
use crate::node::NodeBinary;
use crate::node::sha256;

/// The passes an exit asks of each row.
pub(super) const ASKED: usize = 3;
/// The runs without a word one server binary may give a row.
const WORDLESS_MAX: usize = 1;

/// The two programs a session was read with, each by its digest's first half.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Binaries {
    server: String,
    harness: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Word {
    Pass,
    Red,
    Unresolved,
    /// Undecided by the first replicates; the run's next line for the row is
    /// its word.
    Again,
    /// `VOID`, `VACUOUS`, `INVALID`: it says nothing of the price.
    None,
}

impl Word {
    const ALL: [Word; 5] = [Word::Pass, Word::Red, Word::Unresolved, Word::Again, Word::None];

    fn of(verdict: &Verdict) -> Word {
        match verdict {
            Verdict::Pass => Word::Pass,
            Verdict::Red => Word::Red,
            Verdict::Unresolved => Word::Unresolved,
            Verdict::Invalid(_) | Verdict::Vacuous(_) | Verdict::Void(_) => Word::None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Word::Pass => "PASS",
            Word::Red => "RED",
            Word::Unresolved => "UNRESOLVED",
            Word::Again => "AGAIN",
            Word::None => "NONE",
        }
    }
}

/// One row of one session.
#[derive(Clone, Debug, PartialEq)]
struct Read {
    gate: String,
    by: Binaries,
    limit_ns: f64,
    read_ns: f64,
    /// Every planted red of the session read as it must.
    held: bool,
    word: Word,
}

#[derive(Clone, Debug, PartialEq)]
enum Entry {
    Began(Binaries),
    Read(Read),
    /// A change of the indexed write, claimed in its ticket.
    Change,
}

impl Entry {
    /// The server binary of a run's line.
    fn server(&self) -> Option<&str> {
        match self {
            Entry::Began(by) | Entry::Read(Read { by, .. }) => Some(&by.server),
            Entry::Change => None,
        }
    }

    fn parse(line: &str) -> Option<Entry> {
        let words: Vec<&str> = line.split_whitespace().collect();
        let by = |server: &str, harness: &str| {
            let digest =
                |word: &str| word.len() == 32 && word.bytes().all(|b| b.is_ascii_hexdigit());
            let whole = digest(server) && digest(harness);
            whole.then(|| Binaries { server: server.to_owned(), harness: harness.to_owned() })
        };
        match words[..] {
            ["begin", server, harness] => Some(Entry::Began(by(server, harness)?)),
            ["read", gate, server, harness, limit_ns, read_ns, held, word] => {
                PRICES.iter().find(|price| price.gate == gate)?;
                Some(Entry::Read(Read {
                    gate: gate.to_owned(),
                    by: by(server, harness)?,
                    limit_ns: limit_ns.parse().ok()?,
                    read_ns: read_ns.parse().ok()?,
                    held: match held {
                        "held" => true,
                        "failed" => false,
                        _ => return None,
                    },
                    word: Word::ALL.into_iter().find(|known| known.name() == word)?,
                }))
            }
            ["change", _ticket, expected_ns] => {
                let expected_ns: f64 = expected_ns.parse().ok()?;
                (expected_ns.is_finite() && expected_ns > 0.0).then_some(Entry::Change)
            }
            _ => None,
        }
    }
}

fn parse(text: &str) -> Result<Vec<Entry>, String> {
    if !text.is_empty() && !text.ends_with('\n') {
        return Err("its last line has no end".to_owned());
    }
    let lines = text.lines().enumerate();
    let kept = lines.filter(|(_, line)| !line.trim().is_empty() && !line.starts_with('#'));
    kept.map(|(at, line)| Entry::parse(line).ok_or_else(|| format!("line {}: {line:?}", at + 1)))
        .collect()
}

/// How many passes stand for `gate` on `now` and at `limit_ns`, or why no
/// session of its may be read.
fn standing(entries: &[Entry], gate: &str, now: &Binaries, limit_ns: f64) -> Result<usize, String> {
    let named = entries.iter().rposition(|entry| *entry == Entry::Change);
    let mut before = entries[..named.unwrap_or(0)].iter().filter_map(Entry::server);
    let without_it = before.any(|server| server == now.server);
    let mut passes = 0;
    for (at, entry) in entries.iter().enumerate() {
        let Entry::Read(read) = entry else { continue };
        if read.gate != gate {
            continue;
        }
        let Read { by, read_ns, word, .. } = read;
        let undecided = match word {
            Word::Unresolved => true,
            Word::Again => !settled(&entries[at + 1..], gate),
            Word::Pass | Word::Red | Word::None => false,
        };
        if undecided || *word == Word::Red {
            let was = format!("{} at {read_ns:.1} ns on server {}", word.name(), by.server);
            if named.is_none_or(|named| named < at) {
                return Err(format!("{was}: only a named change of the indexed write opens it"));
            }
            if without_it {
                return Err(format!("{was}: the change named since is not in this binary"));
            }
        }
        if !read.held && by.harness == now.harness {
            return Err(format!("a planted red read otherwise on harness {}", by.harness));
        }
        // No two runs read one price to its last digit: that is a line copied.
        let own = !entries[..at].contains(entry);
        let clean = *word == Word::Pass && by == now && read.limit_ns == limit_ns;
        passes += usize::from(own && clean);
    }
    let wordless = wordless(entries, gate, &now.server);
    if wordless > WORDLESS_MAX {
        return Err(format!("{wordless} runs on server {} gave no word", now.server));
    }
    Ok(passes)
}

/// Whether the run that `after` goes on with has its word for `gate` there.
fn settled(after: &[Entry], gate: &str) -> bool {
    let run = after.iter().take_while(|entry| !matches!(entry, Entry::Began(_)));
    run.filter(|entry| matches!(entry, Entry::Read(read) if read.gate == gate)).count() > 0
}

/// The runs on `server` that say nothing of `gate`'s price, those that ended
/// before their word among them, and those whose line for `gate` is lost.
fn wordless(entries: &[Entry], gate: &str, server: &str) -> usize {
    let mut open = None;
    let mut count = 0;
    for entry in entries {
        match entry {
            Entry::Began(by) => {
                let left = open.replace(by.server.as_str());
                count += usize::from(left == Some(server));
            }
            Entry::Read(read) if read.gate == gate => {
                open = None;
                let none = read.word == Word::None && read.held;
                count += usize::from(none && read.by.server == server);
            }
            Entry::Read(_) | Entry::Change => {}
        }
    }
    count + usize::from(open == Some(server))
}

/// The file, and the two programs of this run.
pub(super) struct Book {
    path: String,
    /// Held to the end of the run: of two at once the second is refused.
    _lock: File,
    entries: Vec<Entry>,
    now: Binaries,
}

impl Book {
    pub(super) fn open(flags: &Flags, infinityd: &NodeBinary) -> Result<Book, String> {
        let path = flags.get("price-log").ok_or(
            "--only-s17's writes need --price-log FILE: what the earlier passes read, an empty \
             file before the first",
        )?;
        let (lock, entries) =
            Book::locked(path).map_err(|why| format!("--price-log {path}: {why}"))?;
        let harness = std::env::current_exe().map_err(|e| format!("this binary: {e}"))?;
        let half = |path: &str| sha256(path).map(|digest| digest[..32].to_owned());
        let now = Binaries {
            server: half(infinityd.path())?,
            harness: half(&harness.to_string_lossy())?,
        };
        Ok(Book { path: path.to_owned(), _lock: lock, entries, now })
    }

    fn locked(path: &str) -> Result<(File, Vec<Entry>), String> {
        let mut file = File::open(path).map_err(|e| e.to_string())?;
        file.try_lock().map_err(|e| format!("another run holds it: {e}"))?;
        let mut text = String::new();
        file.read_to_string(&mut text).map_err(|e| e.to_string())?;
        Ok((file, parse(&text)?))
    }

    pub(super) fn standing(&self, gate: &str, gates: &[Gate]) -> Result<usize, String> {
        standing(&self.entries, gate, &self.now, Bar::of(gates, gate)?.threshold)
    }

    pub(super) fn begin(&mut self) -> Result<(), String> {
        let Binaries { server, harness } = &self.now;
        self.append(&format!("begin {server} {harness}\n"))
    }

    /// The rows whose replicates run once more.
    pub(super) fn again(&mut self, rows: &[Row], gates: &[Gate]) -> Result<(), String> {
        let undecided = rows.iter().filter(|row| row.verdict == Verdict::Unresolved);
        self.write(undecided.map(|row| (row, Word::Again)), "held", gates)
    }

    pub(super) fn end(&mut self, session: &Session, gates: &[Gate]) -> Result<(), String> {
        let held = if session.planted.is_empty() { "held" } else { "failed" };
        self.write(session.rows.iter().map(|row| (row, Word::of(&row.verdict))), held, gates)
    }

    fn write<'r>(
        &mut self,
        rows: impl Iterator<Item = (&'r Row, Word)>,
        held: &str,
        gates: &[Gate],
    ) -> Result<(), String> {
        let Binaries { server, harness } = &self.now;
        let mut lines = String::new();
        for (Row { gate, reading, .. }, word) in rows {
            let (limit_ns, read_ns) = (Bar::of(gates, gate)?.threshold, reading.value);
            let word = word.name();
            lines +=
                &format!("read {gate} {server} {harness} {limit_ns} {read_ns} {held} {word}\n");
        }
        self.append(&lines)
    }

    /// Adds `lines` to the file and to what this run knows. It never creates
    /// the file: one that went away is a history lost.
    fn append(&mut self, lines: &str) -> Result<(), String> {
        let written = OpenOptions::new().append(true).open(&self.path).and_then(|mut file| {
            file.write_all(lines.as_bytes())?;
            file.sync_all()
        });
        written.map_err(|e| format!("--price-log {}: {e}", self.path))?;
        self.entries.extend(parse(lines)?);
        Ok(())
    }
}

#[cfg(test)]
#[path = "passes_tests.rs"]
mod tests;
