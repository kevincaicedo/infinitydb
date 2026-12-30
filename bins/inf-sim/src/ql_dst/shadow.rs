//! The shadow of each cell's applied writes, the bracket a page is read in,
//! and P1, an item judged at some gap of its bracket.
//!
//! A cell's order is the scenario namespace's writes it applied, in the
//! observer's order: a whole-document `JSON.SET` or a `JSON.MERGE` of `t` and
//! `v` (a version stamp), a `DEL` (absent), a `PEXPIRE` or `PEXPIREAT` (a
//! deadline). A gap `g` lies after the cell's `g`-th event and before the
//! next; a read on a cell runs inside one gap. A key's segments are the gaps
//! between two of its consecutive events, one state each. A page's bracket on
//! a cell is the gaps from the request's send to its reply's read. The shadow
//! keeps each version's stamp and fields, never its text: a text is generated
//! again from its stamp and fields, the pad's seed among them.

use std::collections::BTreeMap;

use inf_foundation::time::Nanos;
use inf_server::ExecScope;
use inf_store::NsId;

use super::statement::{Fields, Statement, document, stamp_of};
use crate::durable::Applied;

/// A write the harness sends, as the shadow takes it once applied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Write {
    /// A new version under its stamp: a whole document, or a merge of `t` and
    /// `v` in the one patch form, its other fields kept.
    Version(u64),
    Delete,
    /// A deadline this many milliseconds past the apply's millisecond.
    ExpireIn(u64),
    /// A deadline at this millisecond.
    ExpireAt(u64),
}

impl Write {
    /// The reply that applied it: any other is no event.
    pub(crate) fn success(self) -> &'static [u8] {
        match self {
            Write::Version(_) => b"+OK\r\n",
            Write::Delete | Write::ExpireIn(_) | Write::ExpireAt(_) => b":1\r\n",
        }
    }

    /// Whether `now` is the segment this write's event opened after `before`.
    pub(crate) fn opened(self, before: Segment, now: Segment) -> bool {
        let state = (now.version, now.deadline_ms);
        now.gap > before.gap
            && match self {
                Write::Version(stamp) => state == (Some(stamp), None),
                Write::Delete => state == (None, None),
                Write::ExpireIn(_) => now.version == before.version && now.deadline_ms.is_some(),
                Write::ExpireAt(ms) => state == (before.version, Some(ms)),
            }
    }
}

/// An argv as the feed holds it: each argument cut as [`Applied`]'s are.
fn cut(argv: &[Vec<u8>]) -> Vec<Vec<u8>> {
    let max = crate::durable::APPLIED_ARG_BYTES_MAX;
    argv.iter().map(|arg| arg[..arg.len().min(max)].to_vec()).collect()
}

/// The gaps each cell has reached and the clock, read between scheduler
/// steps: a bracket's one end.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Mark {
    pub(crate) gaps: Vec<u64>,
    pub(crate) at: Nanos,
}

/// One state of a key: from the gap its event opened, a version or absent,
/// with a deadline or none.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Segment {
    /// The position of the event that opened it on its cell, from 1.
    pub(crate) gap: u64,
    pub(crate) version: Option<u64>,
    pub(crate) deadline_ms: Option<u64>,
}

/// A key's history: the cell its events name and its segments in order.
#[derive(Clone, Debug, Default)]
pub(crate) struct History {
    pub(crate) cell: usize,
    pub(crate) segments: Vec<Segment>,
}

/// What P1 found for one item.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Served {
    pub(crate) stamp: u64,
    pub(crate) fields: Fields,
    /// The item's admissible segments: one is exact.
    pub(crate) admissible: u32,
    /// Whether an event on the item's key applied inside its bracket.
    pub(crate) contested: bool,
}

#[derive(Default)]
pub(crate) struct Shadow {
    /// Each cell's events' clocks, in apply order: the cell's gap count is
    /// its length.
    events: Vec<Vec<Nanos>>,
    keys: BTreeMap<NsId, BTreeMap<Vec<u8>, History>>,
    /// Every version the harness wrote, by its life-wide stamp.
    versions: BTreeMap<u64, (Vec<u8>, Fields)>,
    /// Writes sent and not yet applied, each by its argv as the feed cuts it.
    pending: Vec<(Vec<Vec<u8>>, Write)>,
    /// Writes whose reply was not their success reply: no event.
    pub(crate) refused: u64,
    /// Events whose key's earlier events named another cell, or whose stamp
    /// the harness never wrote: the premise broken.
    pub(crate) anomalies: Vec<String>,
}

impl Shadow {
    pub(crate) fn new(cells: usize) -> Shadow {
        Shadow { events: vec![Vec::new(); cells], ..Shadow::default() }
    }

    /// A version the harness is about to write: its stamp names it life-wide.
    pub(crate) fn register(&mut self, stamp: u64, pk: &[u8], fields: Fields) {
        let fresh = self.versions.insert(stamp, (pk.to_vec(), fields)).is_none();
        assert!(fresh, "harness: stamp {stamp} written twice");
    }

    pub(crate) fn mark(&self, at: Nanos) -> Mark {
        Mark { gaps: self.events.iter().map(|e| e.len() as u64).collect(), at }
    }

    /// A write the harness is about to send: an applied command whose argv,
    /// as the feed cuts it, is a pending write's is that write. The harness
    /// knows what it sent, so the oracle never reads a command's name.
    pub(crate) fn expect(&mut self, argv: &[Vec<u8>], write: Write) {
        self.pending.push((cut(argv), write));
    }

    /// One applied command: an event when it is a pending write to a named
    /// namespace and answered its success reply. Returns the write it took
    /// as an event.
    pub(crate) fn apply(&mut self, applied: &Applied) -> Option<Write> {
        let at = self.pending.iter().position(|(argv, _)| *argv == applied.argv)?;
        let (_, write) = self.pending.remove(at);
        let ExecScope::Ns(ns) = applied.scope else { return None };
        if applied.reply != write.success() {
            self.refused += 1;
            return None;
        }
        let pk = applied.argv.get(1)?;
        let now_ms = applied.now.0 / 1_000_000;
        let cell = usize::from(applied.cell.0);
        let last = self.last(ns, pk);
        let segment = match write {
            Write::Version(stamp) => Segment { gap: 0, version: Some(stamp), deadline_ms: None },
            Write::Delete => Segment { gap: 0, version: None, deadline_ms: None },
            Write::ExpireIn(ms) => Segment { deadline_ms: Some(now_ms + ms), ..last },
            Write::ExpireAt(ms) => Segment { deadline_ms: Some(ms), ..last },
        };
        self.events[cell].push(applied.now);
        let gap = self.events[cell].len() as u64;
        let history = self.keys.entry(ns).or_default().entry(pk.clone()).or_default();
        if history.segments.is_empty() {
            history.cell = cell;
        } else if history.cell != cell {
            let first = history.cell;
            self.anomalies.push(format!("{pk:?} applied on cell {cell}, before on {first}"));
        }
        history.segments.push(Segment { gap, ..segment });
        Some(write)
    }

    /// The key's last segment: absent before any event.
    pub(crate) fn last(&self, ns: NsId, pk: &[u8]) -> Segment {
        let history = self.keys.get(&ns).and_then(|keys| keys.get(pk));
        let last = history.and_then(|h| h.segments.last().copied());
        last.unwrap_or(Segment { gap: 0, version: None, deadline_ms: None })
    }

    /// The fields of the version `stamp`.
    pub(crate) fn fields_of(&self, stamp: u64) -> Option<Fields> {
        self.versions.get(&stamp).map(|(_, fields)| *fields)
    }

    /// Restarts at a boot, at clock `at`: each key of `kept` one segment, the
    /// state the wire answered, on the cell its history named. Nothing sent
    /// before the boot applies after it.
    pub(crate) fn restart(&mut self, ns: NsId, at: Nanos, kept: Vec<(Vec<u8>, Segment)>) {
        self.pending.clear();
        self.events.iter_mut().for_each(Vec::clear);
        let mut before = self.keys.remove(&ns).unwrap_or_default();
        let mut keys = BTreeMap::new();
        for (pk, segment) in kept {
            let Some(History { cell, .. }) = before.remove(&pk) else { continue };
            self.events[cell].push(at);
            let gap = self.events[cell].len() as u64;
            keys.insert(pk, History { cell, segments: vec![Segment { gap, ..segment }] });
        }
        self.keys.insert(ns, keys);
    }

    pub(crate) fn history(&self, ns: NsId, pk: &[u8]) -> Option<&History> {
        self.keys.get(&ns)?.get(pk)
    }

    pub(crate) fn keys(&self, ns: NsId) -> impl Iterator<Item = (&Vec<u8>, &History)> {
        self.keys.get(&ns).into_iter().flatten()
    }

    /// The clock of the event that opened gap `gap` on `cell`: 0 before any.
    fn opened_at(&self, cell: usize, gap: u64) -> Nanos {
        let index = usize::try_from(gap).expect("a gap");
        index.checked_sub(1).map_or(Nanos(0), |i| self.events[cell][i])
    }

    /// P1 for an item served as `text` under `pk` by `statement` over `ns`,
    /// read in the bracket `[lo, hi]`: `Err` names the first clause failed.
    pub(crate) fn judge(
        &self,
        (ns, statement): (NsId, &Statement),
        (pk, text): (&[u8], &[u8]),
        (lo, hi): (&Mark, &Mark),
    ) -> Result<Served, String> {
        let stamp = stamp_of(&text[..text.len().min(64)]).ok_or("the text names no stamp")?;
        let (owner, fields) = self.versions.get(&stamp).ok_or("no such version written")?;
        if owner.as_slice() != pk {
            return Err(format!("version {stamp} is {owner:?}'s"));
        }
        if document(stamp, fields).as_slice() != text {
            return Err(format!("version {stamp}'s text is not the bytes served"));
        }
        let history = self.history(ns, pk).ok_or("the key has no event in the namespace")?;
        let cell = history.cell;
        let (g_lo, g_hi) = (lo.gaps[cell], hi.gaps[cell]);
        let mut admissible = 0;
        for (index, segment) in history.segments.iter().enumerate() {
            if segment.version != Some(stamp) {
                continue;
            }
            let end = history.segments.get(index + 1).map_or(u64::MAX, |next| next.gap - 1);
            let first = segment.gap.max(g_lo);
            if first > end.min(g_hi) {
                continue;
            }
            let earliest = lo.at.0.max(self.opened_at(cell, first).0);
            if segment.deadline_ms.is_none_or(|d| earliest / 1_000_000 <= d) {
                admissible += 1;
            }
        }
        if admissible == 0 {
            return Err(format!("no live segment of version {stamp} in gaps [{g_lo}, {g_hi}]"));
        }
        if !statement.satisfies(pk, fields) {
            return Err(format!("version {stamp} ({fields:?}) does not satisfy the statement"));
        }
        let contested = history.segments.iter().any(|s| s.gap > g_lo && s.gap <= g_hi);
        Ok(Served { stamp, fields: *fields, admissible, contested })
    }

    /// The key's segment at gap `gap` of its cell.
    pub(crate) fn at_gap(history: &History, gap: u64) -> Segment {
        let before = history.segments.iter().take_while(|s| s.gap <= gap).last();
        before.copied().unwrap_or(Segment { gap: 0, version: None, deadline_ms: None })
    }

    /// Whether the version `segment` holds is live at `at` and meets
    /// `statement`.
    pub(crate) fn satisfying(&self, statement: &Statement, pk: &[u8], segment: &Segment) -> bool {
        let Some(stamp) = segment.version else { return false };
        let Some((_, fields)) = self.versions.get(&stamp) else { return false };
        statement.satisfies(pk, fields)
    }
}

/// A key's touches over a span: its events inside the gaps, and whether one
/// of its deadlines falls inside the clocks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Touches {
    pub(crate) events: u64,
    pub(crate) crossed: bool,
}

impl Touches {
    pub(crate) fn of(history: &History, (lo, hi): (&Mark, &Mark)) -> Touches {
        let (g_lo, g_hi) = (lo.gaps[history.cell], hi.gaps[history.cell]);
        let inside = |s: &&Segment| s.gap > g_lo && s.gap <= g_hi;
        let events = history.segments.iter().filter(inside).count() as u64;
        let (lo_ms, hi_ms) = (lo.at.0 / 1_000_000, hi.at.0 / 1_000_000);
        // A deadline `d` of a segment the span overlaps is crossed when the
        // span reads at `d` and at `d + 1`.
        let segments = &history.segments;
        let overlaps = |(index, s): &(usize, &Segment)| {
            let end = segments.get(index + 1).map_or(u64::MAX, |next| next.gap - 1);
            s.gap <= g_hi && end >= g_lo
        };
        let crossed = segments
            .iter()
            .enumerate()
            .filter(overlaps)
            .filter_map(|(_, s)| s.deadline_ms)
            .any(|d| lo_ms <= d && d < hi_ms);
        Touches { events, crossed }
    }

    pub(crate) fn untouched(self) -> bool {
        self.events == 0 && !self.crossed
    }
}

/// Whether `segment` is live at every clock of `[lo, hi]`: no deadline, or one
/// at or past the span's last millisecond.
pub(crate) fn live_through(segment: &Segment, hi: &Mark) -> bool {
    segment.version.is_some() && segment.deadline_ms.is_none_or(|d| hi.at.0 / 1_000_000 <= d)
}
