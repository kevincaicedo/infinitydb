//! The typed lines a request may answer in place of a page, one table keyed
//! by the request's class. The literals are the published texts' (the PartiQL
//! subset's rejected productions and the compatibility matrix's `INF.QL`
//! rows), the oracle's own copy: they are compared, never imported.

/// A line a page request may answer, by name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Line {
    /// A cursor's cells, namespace, index or generation not the live one.
    Stale,
    Busy,
    Limit,
    /// The index exists and does not serve, in the state named.
    NotReady(&'static str),
    UnknownIndex,
    NoPath,
    UnknownNs,
    ScanRestarted,
    ScanBusy,
}

/// When the request was sent, which decides the lines it may answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Class {
    /// The storm, the TTL churn, a round with no DDL in flight.
    Quiet,
    /// A `REBUILD` sent, until the index serves again.
    Rebuilding,
    /// A `DROP` sent: the named form's lines.
    DroppedNamed,
    /// A `DROP` sent: the path form's lines.
    DroppedPath,
    /// A cursor issued before a DDL, sent after the moved index serves again.
    MovedServing,
    /// `INF.NS DROP` sent.
    NsDropped,
    /// A cursor sent to the boot after a power cut, before its index serves:
    /// the boot read the index at the cursor's generation.
    BootKept,
    /// The same, while one cell reads the index `Ready` and another does not:
    /// the cell not there refuses its leg, which answers as a moved binding's.
    BootFlipping,
    /// The boot's index of that name is at another generation.
    BootMoved,
    /// A cursor whose index the boot did not read.
    BootGone,
    /// A `.SCAN` cursor of another run of the node.
    RunEnded,
}

/// The lines each class allows: the one table.
const ALLOWED: &[(Class, &[Line])] = &[
    (Class::Quiet, &[]),
    (Class::Rebuilding, &[Line::Stale, Line::NotReady("backfilling"), Line::Busy, Line::Limit]),
    (Class::DroppedNamed, &[Line::Stale, Line::UnknownIndex, Line::NotReady("dropping")]),
    (Class::DroppedPath, &[Line::Stale, Line::NoPath, Line::NotReady("dropping")]),
    (Class::MovedServing, &[Line::Stale]),
    (Class::NsDropped, &[Line::Stale, Line::UnknownNs]),
    (Class::BootKept, &[Line::NotReady("backfilling")]),
    (Class::BootFlipping, &[Line::Stale, Line::NotReady("backfilling")]),
    (Class::BootMoved, &[Line::Stale, Line::NotReady("backfilling")]),
    (Class::BootGone, &[Line::Stale, Line::UnknownIndex]),
    (Class::RunEnded, &[Line::ScanRestarted]),
];

/// A `.SCAN` statement's lines, in any class.
const SCAN_LINES: &[Line] = &[Line::ScanRestarted, Line::ScanBusy];

/// Whether `line` is allowed to a request of any of `classes`, a `.SCAN`
/// statement's when `scan`.
pub(crate) fn allowed(classes: &[Class], scan: bool, line: Line) -> bool {
    let of_class = ALLOWED
        .iter()
        .filter(|(class, _)| classes.contains(class))
        .any(|(_, lines)| lines.contains(&line));
    of_class || (scan && SCAN_LINES.contains(&line))
}

/// The line `reply` is, for a statement over `ns` naming `index`; `None` for
/// a reply that is no line this table names (a page, or a line never
/// allowed).
pub(crate) fn line_of(reply: &[u8], ns: &str, index: &str) -> Option<Line> {
    let text = reply.strip_suffix(b"\r\n")?;
    let fixed: [(&[u8], Line); 6] = [
        (b"-ERR stale query, re-issue the statement", Line::Stale),
        (b"-TRYAGAIN index capacity in use", Line::Busy),
        (b"-ERR index limit reached", Line::Limit),
        (b"-ERR scan restarted, re-issue the statement", Line::ScanRestarted),
        (b"-TRYAGAIN scan capacity in use", Line::ScanBusy),
        (
            b"-ERR no key condition names the primary key or a ready index; declare one \
              (INF.IDX CREATE) or scan with explicit consent (FROM ns.SCAN)",
            Line::NoPath,
        ),
    ];
    if let Some((_, line)) = fixed.iter().find(|(literal, _)| *literal == text) {
        return Some(*line);
    }
    let named = [
        (format!("-ERR unknown index '{index}'"), Line::UnknownIndex),
        (format!("-ERR unknown namespace '{ns}'"), Line::UnknownNs),
    ];
    if let Some((_, line)) = named.iter().find(|(literal, _)| literal.as_bytes() == text) {
        return Some(*line);
    }
    ["backfilling", "dropping"].into_iter().find_map(|state| {
        let literal = format!("-ERR index '{index}' is {state}; only ready indexes serve queries");
        (literal.as_bytes() == text).then_some(Line::NotReady(state))
    })
}

#[cfg(test)]
mod tests {
    use super::{Class, Line, allowed, line_of};

    #[test]
    fn each_class_allows_its_lines_and_no_other() {
        let stale = line_of(b"-ERR stale query, re-issue the statement\r\n", "qs", "by_p");
        assert_eq!(stale, Some(Line::Stale));
        assert!(!allowed(&[Class::Quiet], false, Line::Stale));
        assert!(allowed(&[Class::MovedServing], false, Line::Stale));
        let backfilling =
            b"-ERR index 'by_p' is backfilling; only ready indexes serve queries\r\n".as_slice();
        let line = line_of(backfilling, "qs", "by_p").expect("a line");
        assert!(allowed(&[Class::Rebuilding], false, line));
        assert!(!allowed(&[Class::MovedServing], false, line));
        assert!(!allowed(&[Class::DroppedNamed], false, line));
        let unknown = line_of(b"-ERR unknown index 'by_p'\r\n", "qs", "by_p").expect("a line");
        assert!(allowed(&[Class::DroppedNamed], false, unknown));
        assert!(!allowed(&[Class::DroppedPath], false, unknown));
        let restarted = line_of(b"-ERR scan restarted, re-issue the statement\r\n", "qs", "x");
        assert!(allowed(&[Class::Quiet], true, restarted.expect("a line")));
        assert!(!allowed(&[Class::Quiet], false, restarted.expect("a line")));
        assert!(allowed(&[Class::BootKept], false, line));
        assert!(!allowed(&[Class::BootKept], false, Line::Stale));
        assert!(allowed(&[Class::BootMoved], false, Line::Stale));
        assert!(allowed(&[Class::BootGone], false, unknown));
        assert!(!allowed(&[Class::BootGone], false, line));
        assert!(allowed(&[Class::RunEnded], false, Line::ScanRestarted));
        assert!(!allowed(&[Class::RunEnded], false, Line::ScanBusy));
        assert_eq!(line_of(b"-ERR invalid cursor\r\n", "qs", "by_p"), None);
    }
}
