//! The index-range page step (ADR-0245 D3, D4): one place owns a leg's
//! paging semantics, in this order: the resume-key length gate, the seek
//! (`After` or `At` a `(key, ref)` pair, clamped to the lower edge), the
//! upper-edge check, the scan-quota check, then [`RangePager::peek`] of a
//! candidate. The caller resolves the candidate's group, evaluates the
//! residual and either [`RangePager::consume`]s it, the only call that
//! moves the frontier `F`, or stops before it. So a match that did not fit
//! is never passed: the next page meets it again.
//!
//! A page is bounded by work units, not matches: an entry examined is a
//! unit, and so are its residual's steps at the scale, which the leg's
//! judge debits from the pager's one counter, and the leg's reading of its
//! program, which the counter opens with; so neither a selective, a costly
//! nor a long residual makes one page unbounded work (L6; ADR-0245 D3, D7,
//! A1.2). A position is a pair, never a tree position: cursors re-seek, so
//! rebalancing cannot break them. The pager knows no `LIMIT` and counts no
//! match: a leg holds both, so the pager ends only at the range's end or
//! its quota ([`ScanEnd`]).
// ADR-0144 D2/D3: a decoder scope; docs/lint-scopes.tsv names its tier per lint family.
#![cfg_attr(
    not(test),
    deny(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_possible_wrap,
        clippy::arithmetic_side_effects
    )
)]

use core::num::NonZeroU32;

use inf_store::{IndexKeyType, IndexTree, LegWork, OrderedCursor, PkRef};

use crate::access::{RangeEdge, edge_len_ok};

/// Why a page could not start. The resume pair is client input (the
/// cursor token), so its shape is checked here, at the layer that owns the
/// seek, never by the tree's probe asserts (ADR-0141 D3 step 1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageError {
    /// The resume key's length does not fit the index key type: a
    /// `Fixed8` type is exactly 8 bytes, `Utf8` is `1..=ORDERED_KEY_MAX`,
    /// the rule the access program's edges obey (`BadEdge`).
    BadResumeKey,
}

/// A position in one cell's tree: an `(encoded key, pk ref)` pair.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PagePosition {
    pub key: Vec<u8>,
    pub entry_ref: PkRef,
}

/// Where a leg starts relative to a resume position `W` = (key, pk)
/// (ADR-0141 D2, D4): a cell under `W`'s cell seeks strictly after `W`'s
/// entry; `W`'s own cell at the entry, passing its alias group's records up
/// to `W.pk` by full primary key, since inside a group resume goes by it; a
/// cell above at the entry, whose records it has not consumed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Seek {
    After,
    /// At the entry, its records up to `W.pk` passed. The pager seeks as
    /// `At`, at entries; the leg passes the records.
    Within,
    At,
}

/// Why a leg's page ended (ADR-0141 D3). Only `Exhausted` and `Limit` say
/// no further page exists: a short page is never the range's end. The
/// pager answers `Exhausted` or `Budget` ([`ScanEnd`]); `Limit` is the
/// leg's, which holds the statement's `LIMIT`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageEnd {
    /// The range ended: no entry past the frontier is in it.
    Exhausted,
    /// The leg holds the statement's remaining `LIMIT` of matches.
    Limit,
    /// A budget ended the page: the scan quota, or the caller's bytes or
    /// items; the frontier says where the next page resumes.
    Budget,
}

/// Why the pager shows no further candidate: the range's end or the scan
/// quota, the two ends a scan has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanEnd {
    /// The range ended: no entry past the frontier is in it.
    Exhausted,
    /// The scan quota is spent; the frontier says where the next page
    /// resumes.
    Budget,
}

impl From<ScanEnd> for PageEnd {
    fn from(end: ScanEnd) -> PageEnd {
        match end {
            ScanEnd::Exhausted => PageEnd::Exhausted,
            ScanEnd::Budget => PageEnd::Budget,
        }
    }
}

/// The candidate [`RangePager::peek`] showed: a token, not a copy, since
/// its key is the pager's, read by [`RangePager::key_of`] for the call.
/// [`RangePager::consume`] takes it by value, so `F` passes only a candidate
/// the caller was shown (ADR-0141 D3 step 5).
#[derive(Debug, PartialEq, Eq)]
pub struct Peeked {
    entry_ref: PkRef,
}

impl Peeked {
    #[must_use]
    pub fn entry_ref(&self) -> PkRef {
        self.entry_ref
    }
}

/// Drives one leg's page over an [`IndexTree`] range. The cursor owns its
/// pair and never borrows the tree between calls: mutation between pages,
/// and between candidates, is the operating condition, not a hazard. The
/// shown candidate's key and `F`'s are two buffers a leg, rewritten in place
/// and swapped, so a candidate allocates nothing once they have grown.
pub struct RangePager {
    cursor: OrderedCursor,
    hi: RangeEdge,
    /// The leg's one work counter: it opens with the leg's reading of its
    /// program spent, an entry examined is a unit, and the leg's judge debits
    /// its residual's units here (ADR-0245 D3, A1.2).
    work: LegWork,
    /// Entries examined, which a count leg replies: the units' entries.
    examined: u32,
    /// The candidate shown and not yet consumed: a second `peek` shows it
    /// again, and the cursor does not move past it. Its key is `shown_key`.
    shown: Option<PkRef>,
    shown_key: Vec<u8>,
    /// The page's end once the range ended or the quota was spent: the
    /// cursor is not read again.
    ended: Option<ScanEnd>,
    /// `F`: the last consumed pair; `None` while nothing is consumed.
    frontier: Option<PagePosition>,
}

impl RangePager {
    /// A leg's page from `resume` (by `seek`) or the range's lower edge,
    /// whichever is later. A resume pair is client input and may come from
    /// another statement over the same index, so a pair below `lo` seeds
    /// from `lo`: one clamp at the seek is a lower-edge check on every
    /// candidate (ADR-0245 D3 step 2). `scan_quota` bounds this page's work
    /// in units, `reading` its program's, its entries examined and its
    /// residual's, nonzero by type, so no page is zero work; a leg that is not
    /// charged its reading passes [`LegWork::READING_UNCHARGED`].
    ///
    /// # Errors
    /// [`PageError::BadResumeKey`] for a resume key the key type refuses.
    pub fn new(
        lo: &RangeEdge,
        hi: &RangeEdge,
        resume: Option<(&PagePosition, Seek)>,
        key_type: IndexKeyType,
        scan_quota: NonZeroU32,
        reading: u64,
    ) -> Result<RangePager, PageError> {
        if let Some((r, _)) = resume
            && !edge_len_ok(r.key.len(), key_type)
        {
            return Err(PageError::BadResumeKey);
        }
        let cursor = match resume {
            // The plant: a resume starts past the pair's key, so that key's
            // other documents are lost.
            Some((r, _))
                if cfg!(inf_canary_ql_resume_skips_key) && lo.admits_from_below(&r.key) =>
            {
                OrderedCursor::from_key(&r.key, false)
            }
            // The plant: every seek is strictly after, so a cell above the
            // resume bound's skips its entry at the pair.
            Some((r, Seek::At | Seek::Within)) if lo.admits_from_below(&r.key) => {
                if cfg!(inf_canary_page_seek_after_only) {
                    OrderedCursor::resume_after(&r.key, r.entry_ref)
                } else {
                    OrderedCursor::resume_at(&r.key, r.entry_ref)
                }
            }
            Some((r, Seek::After)) if lo.admits_from_below(&r.key) => {
                OrderedCursor::resume_after(&r.key, r.entry_ref)
            }
            _ => match lo {
                RangeEdge::Unbounded => OrderedCursor::from_start(),
                RangeEdge::Included(key) => OrderedCursor::from_key(key, true),
                RangeEdge::Excluded(key) => OrderedCursor::from_key(key, false),
            },
        };
        Ok(RangePager {
            cursor,
            hi: hi.clone(),
            work: LegWork::new(u64::from(scan_quota.get()), reading),
            examined: 0,
            shown: None,
            shown_key: Vec::new(),
            ended: None,
            frontier: None,
        })
    }

    /// The next in-range candidate, or the page's end. It does not move
    /// `F`: until [`consume`](Self::consume) takes it, every call shows the
    /// same candidate again.
    ///
    /// # Errors
    /// The [`ScanEnd`] that stops the page: `Exhausted` past the range,
    /// `Budget` once the scan quota is spent, its residual's units among it.
    #[allow(
        clippy::arithmetic_side_effects,
        reason = "bound: an entry is examined only for a unit of the `u32` quota"
    )]
    pub fn peek(&mut self, tree: &IndexTree) -> Result<Peeked, ScanEnd> {
        if let Some(entry_ref) = self.shown {
            return Ok(Peeked { entry_ref });
        }
        if let Some(end) = self.ended {
            return Err(end);
        }
        // ADR-0245 D3 step 4: the upper edge before the scan quota, so a
        // quota spent at the range's last entry ends the range, not the
        // page. The entry read past the quota is not examined.
        // The plant: the quota first, so the range's end costs one more page.
        if cfg!(inf_canary_page_quota_before_edge) && self.work.left() == 0 {
            self.ended = Some(ScanEnd::Budget);
            return Err(ScanEnd::Budget);
        }
        let Some((key, entry_ref)) = tree.cursor_next(&mut self.cursor) else {
            self.ended = Some(ScanEnd::Exhausted);
            return Err(ScanEnd::Exhausted);
        };
        if !self.hi.admits_from_above(key) {
            self.ended = Some(ScanEnd::Exhausted);
            return Err(ScanEnd::Exhausted);
        }
        if !self.work.spend_one() {
            self.ended = Some(ScanEnd::Budget);
            return Err(ScanEnd::Budget);
        }
        self.examined += 1;
        self.shown_key.clear();
        self.shown_key.extend_from_slice(key);
        self.shown = Some(entry_ref);
        Ok(Peeked { entry_ref })
    }

    /// The key of the candidate `peeked`, the one shown: borrowed until the
    /// next call that moves the pager.
    #[must_use]
    pub fn key_of(&self, peeked: &Peeked) -> &[u8] {
        debug_assert_eq!(self.shown, Some(peeked.entry_ref), "the candidate shown");
        &self.shown_key
    }

    /// The key of the candidate `peeked`, with the leg's work counter, which
    /// the leg's judge charges as it judges the candidate's records
    /// (ADR-0245 D7.2): both borrowed until the next call that moves the
    /// pager.
    pub fn shown_with_work(&mut self, peeked: &Peeked) -> (&[u8], &mut LegWork) {
        debug_assert_eq!(self.shown, Some(peeked.entry_ref), "the candidate shown");
        (&self.shown_key, &mut self.work)
    }

    /// Passes the candidate `peeked`, matched or rejected: `F` moves to it.
    pub fn consume(&mut self, peeked: Peeked) {
        let shown = self.shown.take();
        debug_assert_eq!(shown, Some(peeked.entry_ref), "consume takes the candidate peek showed");
        // `F` takes the shown key's buffer, and the next candidate's key is
        // written into `F`'s old one.
        match &mut self.frontier {
            Some(frontier) => {
                core::mem::swap(&mut frontier.key, &mut self.shown_key);
                frontier.entry_ref = peeked.entry_ref;
            }
            None => {
                let key = core::mem::take(&mut self.shown_key);
                self.frontier = Some(PagePosition { key, entry_ref: peeked.entry_ref });
            }
        }
    }

    /// `F`, the last consumed pair, or `None` while nothing is consumed.
    #[must_use]
    pub fn frontier(&self) -> Option<&PagePosition> {
        self.frontier.as_ref()
    }

    /// Entries examined so far (at most the scan quota).
    #[must_use]
    pub fn examined(&self) -> u32 {
        self.examined
    }

    /// The leg's work counter: its program's reading, its entries examined
    /// and its residual's units.
    #[must_use]
    pub fn work(&self) -> &LegWork {
        &self.work
    }
}
