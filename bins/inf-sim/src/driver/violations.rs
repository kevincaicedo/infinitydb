//! A run's violations, each with the check and the clause that raised it
//! (ADR-0234 D9).
//!
//! A violation is its text, its *check* and its *clause*. The check is the
//! source location of the `push` that recorded it, which `#[track_caller]`
//! hands the one constructor. The clause is a typed argument of `push`,
//! given beside the text and never parsed from it: [`Clause::here`], the
//! line that decided the violation, or [`Clause::named`], a token, where one
//! line records several clauses by what a table or a caller passes. A
//! function that records a violation for its caller takes the caller's
//! clause as an argument, so its callers stay apart whatever its attributes.
//! The compiler, not a string, names both: no entry exists without them, and
//! an entry moved between lists keeps them (`extend` and `append` take a
//! `Violations`, and no conversion from strings exists).
//!
//! The list keeps every entry: in-process readers see them all. Only what a
//! single run prints is bounded ([`Violations::printed_lines`]): every entry
//! among the run's first [`VIOLATIONS_PRINTED_FIRST`] or the first of its
//! check and clause, in raise order, then one crossing line that counts the
//! rest by check and clause. A witness that is a fixed part of its clause's
//! message is printed whatever the run's order and count, and the first
//! entries are printed as a capped path printed them before.

use std::collections::BTreeMap;
use std::fmt;
use std::ops::Index;
use std::panic::Location;

use super::line::write_text;
use crate::limits::VIOLATIONS_PRINTED_FIRST;

/// One run's violations, in the order the run raised them.
#[derive(Clone, Default)]
pub struct Violations {
    entries: Vec<Entry>,
}

/// The clause a violation breaks. With the check, it keys what a single run
/// prints: the first entry of each check and clause is printed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Clause(ClauseName);

/// What names a clause: the source line that decided it, or a token.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum ClauseName {
    Line { file: &'static str, line: u32, column: u32 },
    Token(&'static str),
}

impl Clause {
    /// The clause the caller's line decides: a push, or a call of a function
    /// that records a violation for its caller, whose line records one
    /// clause whatever its text says.
    #[track_caller]
    #[must_use]
    pub fn here() -> Clause {
        let at = Location::caller();
        Clause(ClauseName::Line { file: at.file(), line: at.line(), column: at.column() })
    }

    /// The clause `token` names, for a line that records several clauses by
    /// what a table or its caller passes: one token, one clause, however
    /// many lines push it.
    #[must_use]
    pub const fn named(token: &'static str) -> Clause {
        Clause(ClauseName::Token(token))
    }
}

/// One violation: its text, the check that raised it and its clause.
#[derive(Clone)]
struct Entry {
    text: String,
    check: &'static Location<'static>,
    clause: Clause,
}

impl Violations {
    /// The empty list.
    #[must_use]
    pub const fn new() -> Violations {
        Violations { entries: Vec::new() }
    }

    /// Records one violation of `clause`; its check is the caller's source
    /// location.
    #[track_caller]
    pub fn push(&mut self, clause: Clause, text: String) {
        self.entries.push(Entry { text, check: Location::caller(), clause });
    }

    /// Records one violation of the clause `token` names, its text
    /// `<token>: <rest>`, so the token printed is the clause keyed; its
    /// check is the caller's source location.
    #[track_caller]
    pub fn push_named(&mut self, token: &'static str, rest: String) {
        self.push(Clause::named(token), format!("{token}: {rest}"));
    }

    /// Moves every entry of `other` here, each with its check.
    pub fn extend(&mut self, other: Violations) {
        self.entries.extend(other.entries);
    }

    /// Moves every entry of `other` here, each with its check, and leaves
    /// `other` empty.
    pub fn append(&mut self, other: &mut Violations) {
        self.entries.append(&mut other.entries);
    }

    /// Removes every entry of `clause`, for a caller that knows the run did
    /// not owe it.
    pub(crate) fn drop_clause(&mut self, clause: Clause) {
        self.entries.retain(|entry| entry.clause != clause);
    }

    /// The texts, in raise order.
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &str> + ExactSizeIterator {
        self.entries.iter().map(|entry| entry.text.as_str())
    }

    /// The first text the run raised.
    #[must_use]
    pub fn first(&self) -> Option<&str> {
        self.entries.first().map(|entry| entry.text.as_str())
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Every entry, printed or not: a report that folds the count into its
    /// trace counts them all.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// The texts, joined by `separator`.
    #[must_use]
    pub fn join(&self, separator: &str) -> String {
        self.iter().collect::<Vec<_>>().join(separator)
    }

    /// The lines a single run prints: every entry that is among the first
    /// [`VIOLATIONS_PRINTED_FIRST`] or is the first of its check and clause,
    /// in raise order, `inf-sim: ORACLE VIOLATION: <text>` each, the text
    /// through the line writer. If an entry was left out, one crossing line
    /// follows: `inf-sim: <n> more violations not printed: <m> from the check
    /// of line <j>, …`, one part for each check and clause with entries left
    /// out, in the order of its first printed line `j` (counted among the
    /// printed lines). With nothing left out there is no crossing line.
    #[must_use]
    pub fn printed_lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        // A check and clause's place in `left_out`, and per check and clause
        // its first printed line and the entries left out, in the order of
        // that line.
        let mut checks: BTreeMap<((&str, u32, u32), Clause), usize> = BTreeMap::new();
        let mut left_out: Vec<(usize, usize)> = Vec::new();
        for (index, entry) in self.entries.iter().enumerate() {
            let at = (entry.check.file(), entry.check.line(), entry.check.column());
            let check = (at, entry.clause);
            let seen = checks.get(&check).copied();
            if index < VIOLATIONS_PRINTED_FIRST || seen.is_none() {
                let mut line = String::from("inf-sim: ORACLE VIOLATION: ");
                write_text(&mut line, &entry.text);
                lines.push(line);
                if seen.is_none() {
                    checks.insert(check, left_out.len());
                    left_out.push((lines.len(), 0));
                }
            } else if let Some(clause) = seen.and_then(|place| left_out.get_mut(place)) {
                clause.1 += 1;
            }
        }
        let clauses: Vec<String> = left_out
            .iter()
            .filter(|(_, count)| *count > 0)
            .map(|(line, count)| format!("{count} from the check of line {line}"))
            .collect();
        let total: usize = left_out.iter().map(|(_, count)| count).sum();
        if total > 0 {
            lines.push(format!(
                "inf-sim: {total} more violations not printed: {}",
                clauses.join(", ")
            ));
        }
        lines
    }
}

impl Index<usize> for Violations {
    type Output = str;

    /// The text of the entry at `index`, which must be below `len()`.
    fn index(&self, index: usize) -> &str {
        &self.entries[index].text
    }
}

/// Every entry's text, as a `Vec<String>` prints: an assertion message that
/// prints a list with `{:?}` reads the same entries it read before the list
/// carried checks. The checks are not printed.
impl fmt::Debug for Violations {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

#[cfg(test)]
mod tests {
    use super::{Clause, Violations};

    /// Six entries from one check, one from a second and a 3,000-byte text
    /// with a control byte from a third: the first five print, then each
    /// later check's first, the long one escaped and cut, and the crossing
    /// line counts the sixth by its check's first printed line.
    #[test]
    fn a_run_prints_its_first_five_and_each_checks_first_then_counts_the_rest() {
        let mut violations = Violations::new();
        for i in 0..6 {
            violations.push(Clause::here(), format!("check A entry {i}"));
        }
        violations.push(Clause::here(), "check B entry".to_owned());
        violations.push(Clause::here(), format!("check C \u{1}{}", "c".repeat(3_000)));
        let lines = violations.printed_lines();
        assert_eq!(lines.len(), 8, "{lines:#?}");
        for (i, line) in lines.iter().take(5).enumerate() {
            assert_eq!(*line, format!("inf-sim: ORACLE VIOLATION: check A entry {i}"));
        }
        assert_eq!(lines[5], "inf-sim: ORACLE VIOLATION: check B entry");
        let long = format!("inf-sim: ORACLE VIOLATION: check C \\x01{}", "c".repeat(2_048 - 12));
        assert!(lines[6].starts_with(&long), "{}", &lines[6][..80]);
        assert!(lines[6].ends_with(" … (964 bytes not printed)"), "{}", lines[6]);
        assert_eq!(lines[7], "inf-sim: 1 more violations not printed: 1 from the check of line 1");
        assert_eq!(violations.len(), 8, "the list keeps every entry");
    }

    /// The control: five entries print whole, with no crossing line, since
    /// nothing is cut.
    #[test]
    fn five_entries_print_whole_with_no_crossing_line() {
        let mut violations = Violations::new();
        for i in 0..5 {
            violations.push(Clause::here(), format!("entry {i}"));
        }
        let lines = violations.printed_lines();
        assert_eq!(lines.len(), 5, "{lines:#?}");
        assert!(lines.iter().all(|line| line.starts_with("inf-sim: ORACLE VIOLATION: entry ")));
        assert!(Violations::new().printed_lines().is_empty());
    }

    /// An entry moved keeps its check: two lists pushed at two sites and
    /// merged print one line per check past the first five, and the crossing
    /// line names each check with entries left out.
    #[test]
    fn a_moved_entry_keeps_its_check() {
        let mut first = Violations::new();
        let mut second = Violations::new();
        for i in 0..4 {
            first.push(Clause::here(), format!("first {i}"));
            second.push(Clause::here(), format!("second {i}"));
        }
        let mut merged = Violations::new();
        merged.extend(first);
        merged.append(&mut second);
        assert!(second.is_empty(), "append leaves its source empty");
        let lines = merged.printed_lines();
        assert_eq!(lines.len(), 6, "{lines:#?}");
        assert_eq!(lines[4], "inf-sim: ORACLE VIOLATION: second 0", "{lines:#?}");
        assert_eq!(lines[5], "inf-sim: 3 more violations not printed: 3 from the check of line 5");
    }

    /// One push line that records two clauses by the token its table passes:
    /// six entries of the first, then one of the second, which prints as
    /// the first of its clause though it comes past the first five.
    #[test]
    fn a_named_clause_past_the_first_five_prints_from_a_shared_line() {
        let mut violations = Violations::new();
        for token in ["held-first"; 6].into_iter().chain(["held-second"]) {
            violations.push(Clause::named(token), format!("{token}: broken"));
        }
        let lines = violations.printed_lines();
        assert_eq!(lines.len(), 7, "{lines:#?}");
        assert_eq!(lines[5], "inf-sim: ORACLE VIOLATION: held-second: broken");
        assert_eq!(lines[6], "inf-sim: 1 more violations not printed: 1 from the check of line 1");
    }

    /// A token pushed by name opens its text and keys its clause: one push
    /// line of two tokens prints the second past the first five, and the
    /// check is the line that called `push_named`.
    #[test]
    fn a_token_pushed_by_name_opens_its_text_and_keys_its_clause() {
        let mut violations = Violations::new();
        for token in ["held-first"; 6].into_iter().chain(["held-second"]) {
            violations.push_named(token, "broken".to_owned());
        }
        let lines = violations.printed_lines();
        assert_eq!(lines.len(), 7, "{lines:#?}");
        assert_eq!(lines[0], "inf-sim: ORACLE VIOLATION: held-first: broken");
        assert_eq!(lines[5], "inf-sim: ORACLE VIOLATION: held-second: broken");
        assert_eq!(lines[6], "inf-sim: 1 more violations not printed: 1 from the check of line 1");
    }

    /// A function that records for its callers, without `#[track_caller]`,
    /// keeps each caller apart by the clause it is handed: the check is the
    /// function's one push line, and the clause is each caller's line.
    #[test]
    fn a_helper_keeps_its_callers_apart_by_their_clause() {
        fn record(violations: &mut Violations, clause: Clause, text: String) {
            violations.push(clause, text);
        }
        let mut violations = Violations::new();
        for i in 0..6 {
            record(&mut violations, Clause::here(), format!("first caller {i}"));
        }
        record(&mut violations, Clause::here(), "second caller".to_owned());
        let lines = violations.printed_lines();
        assert_eq!(lines.len(), 7, "{lines:#?}");
        assert_eq!(lines[5], "inf-sim: ORACLE VIOLATION: second caller");
    }

    /// `Debug` prints the texts as a `Vec<String>` does, and the readers
    /// outside the crate read the texts.
    #[test]
    fn debug_and_the_readers_see_the_texts() {
        let mut violations = Violations::new();
        violations.push(Clause::here(), "a \"quoted\" one".to_owned());
        violations.push(Clause::here(), String::from("two"));
        let strings = vec!["a \"quoted\" one".to_owned(), "two".to_owned()];
        assert_eq!(format!("{violations:?}"), format!("{strings:?}"));
        assert_eq!(violations.first(), Some("a \"quoted\" one"));
        assert_eq!(&violations[1], "two");
        assert_eq!(violations.join("|"), "a \"quoted\" one|two");
        assert_eq!(violations.iter().next_back(), Some("two"));
        let copy = violations.clone();
        assert_eq!(copy.printed_lines(), violations.printed_lines());
    }
}
