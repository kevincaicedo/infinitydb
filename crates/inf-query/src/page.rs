//! The index-range page step (ADR-0141 D3, D4): one place owns a leg's
//! paging semantics, in this order: the resume-key length gate, the seek
//! (`After` or `At` a `(key, ref)` pair, clamped to the lower edge), the
//! upper-edge check, the scan-quota check, then [`RangePager::peek`] of a
//! candidate. The caller resolves the candidate's group, evaluates the
//! residual and either [`RangePager::consume`]s it, the only call that
//! moves the frontier `F`, or stops before it. So a match that did not fit
//! is never passed: the next page meets it again.
//!
//! A page is bounded by entries **examined**, not matched: a selective
//! residual never makes one page unbounded work (L6). A position is a pair,
//! never a tree position: cursors re-seek, so rebalancing cannot break them.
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

use inf_store::{IndexKeyType, IndexTree, OrderedCursor, PkRef};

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
/// no further page exists: a short page is never the range's end.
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

/// The caller's judgement of a peeked candidate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// The candidate is buffered (or stubbed): it counts toward `LIMIT`.
    Matched,
    /// Rejected by the residual, or TTL-dead: passed.
    Rejected,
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
    scan_quota: NonZeroU32,
    examined: u32,
    matched: u32,
    limit_remaining: Option<NonZeroU32>,
    /// The candidate shown and not yet consumed: a second `peek` shows it
    /// again, and the cursor does not move past it. Its key is `shown_key`.
    shown: Option<PkRef>,
    shown_key: Vec<u8>,
    /// The page's end once the range ended (`Exhausted`) or the quota was
    /// spent (`Budget`): the cursor is not read again.
    ended: Option<PageEnd>,
    /// `F`: the last consumed pair; `None` while nothing is consumed.
    frontier: Option<PagePosition>,
}

impl RangePager {
    /// A leg's page from `resume` (by `seek`) or the range's lower edge,
    /// whichever is later. A resume pair is client input and may come from
    /// another statement over the same index, so a pair below `lo` seeds
    /// from `lo`: one clamp at the seek is a lower-edge check on every
    /// candidate (ADR-0141 D3 step 2). `limit_remaining` is the statement's
    /// `LIMIT` less the items earlier pages emitted (`None` = no `LIMIT`);
    /// `scan_quota` bounds this page's work in entries examined; both are
    /// nonzero by type, so a zero-work page and a spent `LIMIT` page nothing.
    ///
    /// # Errors
    /// [`PageError::BadResumeKey`] for a resume key the key type refuses.
    pub fn new(
        lo: &RangeEdge,
        hi: &RangeEdge,
        resume: Option<(&PagePosition, Seek)>,
        key_type: IndexKeyType,
        scan_quota: NonZeroU32,
        limit_remaining: Option<NonZeroU32>,
    ) -> Result<RangePager, PageError> {
        if let Some((r, _)) = resume
            && !edge_len_ok(r.key.len(), key_type)
        {
            return Err(PageError::BadResumeKey);
        }
        let cursor = match resume {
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
            scan_quota,
            examined: 0,
            matched: 0,
            limit_remaining,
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
    /// The [`PageEnd`] that stops the page: `Exhausted` past the range,
    /// `Limit` once the leg holds the remaining `LIMIT`, `Budget` once the
    /// scan quota is spent.
    #[allow(
        clippy::arithmetic_side_effects,
        reason = "bound: the quota check above returned unless `examined < scan_quota`"
    )]
    pub fn peek(&mut self, tree: &IndexTree) -> Result<Peeked, PageEnd> {
        if let Some(entry_ref) = self.shown {
            return Ok(Peeked { entry_ref });
        }
        if let Some(end) = self.ended {
            return Err(end);
        }
        if self.limit_remaining.is_some_and(|left| self.matched >= left.get()) {
            return Err(PageEnd::Limit);
        }
        // ADR-0141 D3 step 4: the upper edge before the scan quota, so a
        // quota spent at the range's last entry ends the range, not the
        // page. The entry read past the quota is not examined.
        // The plant: the quota first, so the range's end costs one more page.
        if cfg!(inf_canary_page_quota_before_edge) && self.examined >= self.scan_quota.get() {
            self.ended = Some(PageEnd::Budget);
            return Err(PageEnd::Budget);
        }
        let Some((key, entry_ref)) = tree.cursor_next(&mut self.cursor) else {
            self.ended = Some(PageEnd::Exhausted);
            return Err(PageEnd::Exhausted);
        };
        if !self.hi.admits_from_above(key) {
            self.ended = Some(PageEnd::Exhausted);
            return Err(PageEnd::Exhausted);
        }
        if self.examined >= self.scan_quota.get() {
            self.ended = Some(PageEnd::Budget);
            return Err(PageEnd::Budget);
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

    /// Passes the candidate `peeked`: `F` moves to it, and a match counts
    /// toward the leg's `LIMIT`.
    #[allow(
        clippy::arithmetic_side_effects,
        reason = "bound: `matched < limit` or `matched < examined <= u32::MAX`, asserted"
    )]
    pub fn consume(&mut self, peeked: Peeked, verdict: Verdict) {
        let shown = self.shown.take();
        debug_assert_eq!(shown, Some(peeked.entry_ref), "consume takes the candidate peek showed");
        if verdict == Verdict::Matched {
            debug_assert!(self.matched < self.examined, "one match a candidate");
            self.matched += 1;
        }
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

    /// Candidates consumed as matches.
    #[must_use]
    pub fn matched(&self) -> u32 {
        self.matched
    }
}
