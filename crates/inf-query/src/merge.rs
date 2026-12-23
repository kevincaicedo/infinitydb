//! The coordinator's merge of a scatter page (ADR-0141 D2, D4; ADR-0142
//! D1, D3): the legs' buffered items in the total order T, emitted while
//! they are at or under the safe bound `S`, inside the page's room in items,
//! `LIMIT` and encoded bytes `B`; a stub fetched alone; a refill of the leg
//! that set `S`; and the resume bound `W` the next page seeks from.
//!
//! [`Merge`] is a pure step machine: the caller (the server's coordinator)
//! hands it the first round's legs, asks [`Merge::step`] for one step at a
//! time, and answers the step's effect (an emitted item's send, a stub's
//! fetch, a refill's leg) before the next. It holds no store borrow and no
//! socket, so a step may cross a suspension.

use core::num::NonZeroU32;

use inf_foundation::CellId;
use inf_store::PkRef;

use crate::page::{PageEnd, Seek};

/// An item's place in T = (index key, pk ref, cell, primary key) (ADR-0141
/// D2): one `Ord`, the fields' order, used by the merge, the cursor and the
/// oracle's generators. `ref` and `cell` are functions of the primary key,
/// so a cursor carries `(key, pk)` alone and the server re-derives the rest.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct OrderKey {
    pub key: Vec<u8>,
    pub entry_ref: PkRef,
    pub cell: CellId,
    pub pk: Vec<u8>,
}

/// An inline item's name at its receiver: the reply that holds it and its
/// place among that reply's inline items, set by the receiver when the item
/// enters and read back when [`Step::Emit`] hands it over. The merge never
/// reads it, so the item it names is the receiver's alone, and an emitted
/// item and its bytes cannot be paired by any other order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ItemHandle {
    reply: u32,
    item: u32,
}

impl ItemHandle {
    #[must_use]
    pub fn new(reply: u32, item: u32) -> ItemHandle {
        ItemHandle { reply, item }
    }

    /// The reply that holds the item, in the receiver's order.
    #[must_use]
    pub fn reply(self) -> u32 {
        self.reply
    }

    /// The item's place among its reply's inline items.
    #[must_use]
    pub fn item(self) -> u32 {
        self.item
    }
}

/// A stub's name at its receiver: the reply that shipped it, set by the
/// receiver when the stub enters and handed back by [`Step::FetchStub`], so
/// the fetch's reply takes that reply's place (ADR-0241 D2.3). The merge
/// never reads it: a first round's replies are held in settle order, not
/// cell order, so only the receiver can say which is the stub's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReplyHandle {
    reply: u32,
}

impl ReplyHandle {
    #[must_use]
    pub fn new(reply: u32) -> ReplyHandle {
        ReplyHandle { reply }
    }

    /// The reply that shipped the stub, in the receiver's order.
    #[must_use]
    pub fn reply(self) -> u32 {
        self.reply
    }
}

/// What a leg shipped for one match.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shipped {
    /// The item's bytes, inline; `encoded_len` is the coordinator's measure
    /// of its reply bytes (ADR-0142 D1), `handle` its receiver's name for it.
    Inline { encoded_len: u64, handle: ItemHandle },
    /// A match over the leg's allowance, its first: a position and stored
    /// length, fetched by a directed leg when it is first in T (ADR-0141 D4);
    /// `reply` its receiver's name for the reply that shipped it.
    Stub { stored_len: u64, reply: ReplyHandle },
}

/// One match a leg buffered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LegItem {
    pub at: OrderKey,
    pub shipped: Shipped,
}

/// One leg's answer: its items in T, why it ended, and its frontier `F`,
/// the last entry it consumed (`None` while it consumed nothing). Built only
/// by [`LegPage::new`], so every page the merge holds, a first round's or a
/// refill's, has the shape the bound `S` and the cursor `W` rest on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LegPage {
    cell: CellId,
    end: PageEnd,
    items: Vec<LegItem>,
    frontier: Option<OrderKey>,
}

/// A leg's answer no leg writes, refused where it enters the merge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LegPageRefused {
    /// An item not strictly after the one before it in T.
    OutOfOrder,
    /// An item past the frontier: a leg consumes every item it ships, so
    /// none lies beyond `F`.
    PastFrontier,
    /// A leg ended `Budget` or `Limit` with no frontier: no refill and no
    /// cursor could name where its range goes on.
    OpenWithoutFrontier,
    /// An item or the frontier at or before the position the leg was sought
    /// from: every seek (`After`, `Within`, `At`) reads strictly after it in
    /// T, so such an item would be emitted a second time.
    BeforeSeek,
}

impl LegPage {
    /// The one constructor: `items` strictly ascending in T, none past
    /// `frontier`, an open end (`Budget`, `Limit`) naming its frontier, and
    /// nothing at or before `after`, the position the leg was sought from
    /// (`None` for a leg from its range's lower edge).
    ///
    /// # Errors
    /// [`LegPageRefused`]: the page is no leg's; nothing of it is kept.
    pub fn new(
        cell: CellId,
        end: PageEnd,
        items: Vec<LegItem>,
        frontier: Option<OrderKey>,
        after: Option<&OrderKey>,
    ) -> Result<LegPage, LegPageRefused> {
        // The plant: every page is admitted, whatever its shape.
        if cfg!(inf_canary_leg_page_unchecked) {
            return Ok(LegPage { cell, end, items, frontier });
        }
        if !items.is_sorted_by(|a, b| a.at < b.at) {
            return Err(LegPageRefused::OutOfOrder);
        }
        // Ascending, so the last item is the one that could lie past `F`;
        // items with no frontier lie past one that does not exist.
        if let Some(last) = items.last()
            && frontier.as_ref().is_none_or(|f| last.at > *f)
        {
            return Err(LegPageRefused::PastFrontier);
        }
        let open = match end {
            PageEnd::Budget | PageEnd::Limit => true,
            PageEnd::Exhausted => false,
        };
        if open && frontier.is_none() {
            return Err(LegPageRefused::OpenWithoutFrontier);
        }
        // Ascending and none past `F`, so the first item and `F` are the
        // positions that could lie at or before the seek's.
        if let Some(after) = after {
            let first = items.first().map(|item| &item.at);
            if first.into_iter().chain(frontier.as_ref()).any(|at| at <= after) {
                return Err(LegPageRefused::BeforeSeek);
            }
        }
        Ok(LegPage { cell, end, items, frontier })
    }

    #[must_use]
    pub fn cell(&self) -> CellId {
        self.cell
    }

    #[must_use]
    pub fn end(&self) -> PageEnd {
        self.end
    }

    #[must_use]
    pub fn items(&self) -> &[LegItem] {
        &self.items
    }

    #[must_use]
    pub fn frontier(&self) -> Option<&OrderKey> {
        self.frontier.as_ref()
    }

    /// `F` of a leg that ended `Budget` or `Limit`, which names one by
    /// construction; `None` for an `Exhausted` leg, which bounds nothing.
    fn open_frontier(&self) -> Option<&OrderKey> {
        match self.end {
            PageEnd::Budget | PageEnd::Limit => self.frontier.as_ref(),
            PageEnd::Exhausted => None,
        }
    }

    /// The capacity the page's positions keep while the merge holds it: each
    /// item's and the frontier's key and pk, copied out of the leg's reply.
    #[must_use]
    pub fn retained_bytes(&self) -> u64 {
        let of = |at: &OrderKey| (at.key.capacity() + at.pk.capacity()) as u64;
        let items: u64 = self.items.iter().map(|item| of(&item.at)).sum();
        items + self.frontier.as_ref().map_or(0, of)
    }
}

/// The page's room (ADR-0142 D1, D7): items, the statement's `LIMIT` left,
/// and `B`, the encoded bytes added to a page that holds an item.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PageRoom {
    pub items: NonZeroU32,
    pub limit_remaining: Option<NonZeroU32>,
    pub bytes: u64,
}

/// How a page closed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PageClose {
    /// Every leg `Exhausted` and nothing left, or `LIMIT` spent: no cursor.
    Done,
    /// The next page resumes from `W`.
    Resume(OrderKey),
}

/// The coordinator's next step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    /// Send the item its receiver named so; it is consumed.
    Emit(ItemHandle),
    /// Fetch the stub at `at`, first in T on an empty page, its reply taking
    /// `reply`'s place; answer [`Merge::stub_rejected`] or
    /// [`Merge::stub_streamed`].
    FetchStub { at: OrderKey, reply: ReplyHandle },
    /// Ask `cell`'s leg again from its frontier `F`, by `seek`, the one
    /// [`seek_for`] gives `F`'s own cell (`Within`): this step is where a
    /// refill's seek is decided. Answer [`Merge::refilled`].
    Refill { cell: CellId, from: OrderKey, seek: Seek },
    /// The page is complete.
    Close(PageClose),
    /// The page's progress invariant broke, nothing consumed: an item left
    /// under `S` with nothing consumed to resume from (a `step` before a
    /// fetched stub's answer meets the stub again). The statement's error
    /// (`-ERR internal: query page`), never its end: a page that held a
    /// candidate does not close as `Done`.
    Stuck,
}

struct Leg {
    page: LegPage,
    /// The next unconsumed item of `page.items`.
    next: usize,
}

/// The last item consumed, named where it lies: an item of a leg's page
/// while that page stands, moved out of it when a refill replaces it. `W`
/// is cloned from it once, at the close.
enum Last {
    At { leg: usize, item: usize },
    Moved(OrderKey),
}

/// One page's merge.
pub struct Merge {
    legs: Vec<Leg>,
    room: PageRoom,
    refills_left: u32,
    emitted: u32,
    bytes: u64,
    /// The last item consumed: emitted, or a stub rejected at its fetch.
    last: Option<Last>,
    /// A stub was fetched this page (at most one, ADR-0141 D4).
    stub_fetched: bool,
    /// The page is one stream, or one item alone: nothing follows it.
    alone: bool,
}

impl Merge {
    /// The first round: one leg a cell, each in T. `refill_rounds` is the
    /// page's, of its receivers (ADR-0241 D2.3).
    #[must_use]
    pub fn new(legs: Vec<LegPage>, room: PageRoom, refill_rounds: u32) -> Merge {
        let legs = legs.into_iter().map(|page| Leg { page, next: 0 }).collect();
        Merge {
            legs,
            room,
            refills_left: refill_rounds,
            emitted: 0,
            bytes: 0,
            last: None,
            stub_fetched: false,
            alone: false,
        }
    }

    /// The safe bound `S`: the least `F` over the legs that ended `Budget`
    /// or `Limit`, and the leg that set it; `None` when every leg is
    /// `Exhausted` (`S` = +∞).
    fn safe_bound(&self) -> Option<(&OrderKey, usize)> {
        let mut bound: Option<(&OrderKey, usize)> = None;
        for (at, leg) in self.legs.iter().enumerate() {
            let Some(frontier) = leg.page.open_frontier() else { continue };
            if bound.is_none_or(|(least, _)| frontier < least) {
                bound = Some((frontier, at));
            }
        }
        bound
    }

    /// The least unconsumed item in T and its leg.
    fn head(&self) -> Option<(&LegItem, usize)> {
        let heads = self.legs.iter().enumerate();
        let mut best: Option<(&LegItem, usize)> = None;
        for (at, leg) in heads {
            let Some(item) = leg.page.items.get(leg.next) else { continue };
            if best.is_none_or(|(b, _)| item.at < b.at) {
                best = Some((item, at));
            }
        }
        best
    }

    fn room_left(&self) -> bool {
        let items = self.emitted < self.room.items.get();
        let limit = self.room.limit_remaining.is_none_or(|left| self.emitted < left.get());
        !self.alone && items && limit
    }

    /// The next step of the page.
    pub fn step(&mut self) -> Step {
        let bound = self.safe_bound();
        // The plant: every buffered item is under `S`, so an item past
        // a leg's frontier is emitted ahead of one that leg has not shipped.
        let past = cfg!(inf_canary_merge_past_safe_bound);
        let under = |item: &LegItem| past || bound.is_none_or(|(s, _)| item.at <= *s);
        let head = self.head().filter(|(item, _)| under(item)).map(|(i, at)| (i.shipped, at));
        let Some((shipped, at)) = head else {
            let setter = bound.map(|(s, at)| (s.clone(), at));
            return self.past_bound(setter);
        };
        if !self.room_left() {
            return self.close();
        }
        match shipped {
            Shipped::Stub { reply, .. } if self.emitted == 0 && !self.stub_fetched => {
                self.stub_fetched = true;
                let leg = &self.legs[at];
                Step::FetchStub { at: leg.page.items[leg.next].at.clone(), reply }
            }
            Shipped::Stub { .. } => self.close(),
            Shipped::Inline { encoded_len, handle } => {
                let fits = encoded_len <= self.room.bytes.saturating_sub(self.bytes);
                if !fits && self.emitted > 0 {
                    return self.close();
                }
                // Over `B` on an empty page: emitted alone (ADR-0142 D1).
                self.alone = !fits;
                self.consume(at, encoded_len);
                Step::Emit(handle)
            }
        }
    }

    /// No item at or under `S` is left: a refill of the leg that set it,
    /// from its frontier `S`, if it ended `Budget` and a round is left, else
    /// the page closes.
    fn past_bound(&mut self, setter: Option<(OrderKey, usize)>) -> Step {
        let Some((from, at)) = setter else { return self.close() };
        let (end, cell) = (self.legs[at].page.end, self.legs[at].page.cell);
        if end == PageEnd::Budget && self.refills_left > 0 && self.room_left() {
            self.refills_left -= 1;
            let seek = seek_for(&from, cell);
            return Step::Refill { cell, from, seek };
        }
        self.close()
    }

    fn consume(&mut self, at: usize, encoded_len: u64) {
        let leg = &mut self.legs[at];
        self.last = Some(Last::At { leg: at, item: leg.next });
        leg.next += 1;
        self.emitted += 1;
        self.bytes = self.bytes.saturating_add(encoded_len);
    }

    /// `W` (ADR-0141 D4): the last item consumed while an item at or under
    /// `S` is left unemitted; else `S`. With every leg `Exhausted` and
    /// nothing left, or `LIMIT` spent, no cursor.
    fn close(&mut self) -> Step {
        let limit_spent = self.room.limit_remaining.is_some_and(|left| self.emitted >= left.get());
        let bound = self.safe_bound().map(|(s, _)| s.clone());
        let left_under =
            self.head().is_some_and(|(item, _)| bound.as_ref().is_none_or(|s| item.at <= *s));
        // An item left under `S` with nothing consumed is met by a `step`
        // before a fetched stub's answer, whatever the bound: it consumes
        // nothing and answers the statement's error, never its end.
        // The plant: the stuck arm ends the statement, as `Done`.
        let stuck = if cfg!(inf_canary_merge_stuck_closes_done) {
            Step::Close(PageClose::Done)
        } else {
            Step::Stuck
        };
        let close = match (bound, left_under) {
            _ if limit_spent => PageClose::Done,
            (None, false) => PageClose::Done,
            (Some(s), false) => PageClose::Resume(s),
            (_, true) => match self.last_consumed() {
                Some(last) => PageClose::Resume(last),
                None => return stuck,
            },
        };
        Step::Close(close)
    }

    /// The last item consumed, cloned: `W`'s one copy, made at the close.
    fn last_consumed(&self) -> Option<OrderKey> {
        match self.last.as_ref()? {
            Last::At { leg, item } => Some(self.legs[*leg].page.items[*item].at.clone()),
            Last::Moved(at) => Some(at.clone()),
        }
    }

    /// The fetched stub was gone, TTL-dead or no longer held its key: it is
    /// consumed as rejected and the page goes on.
    pub fn stub_rejected(&mut self) {
        let Some((_, at)) = self.head() else {
            debug_assert!(false, "a stub's answer follows its fetch");
            return;
        };
        let leg = &mut self.legs[at];
        self.last = Some(Last::At { leg: at, item: leg.next });
        leg.next += 1;
    }

    /// The fetched stub streams: the page is that one item.
    pub fn stub_streamed(&mut self) {
        let Some((_, at)) = self.head() else {
            debug_assert!(false, "a stub's answer follows its fetch");
            return;
        };
        self.consume(at, 0);
        self.alone = true;
    }

    /// A refill's answer for its leg, checked as every page is by
    /// [`LegPage::new`]: its items replace the consumed ones. The last item
    /// consumed, if it was that leg's, moves out of the page it replaces.
    pub fn refilled(&mut self, page: LegPage) {
        let Some(at) = self.legs.iter().position(|l| l.page.cell == page.cell) else {
            debug_assert!(false, "a refill answers a leg of the page");
            return;
        };
        let leg = &mut self.legs[at];
        debug_assert!(leg.next == leg.page.items.len(), "a leg refills once consumed");
        let mut replaced = core::mem::replace(leg, Leg { page, next: 0 });
        if let Some(Last::At { leg, item }) = self.last
            && leg == at
        {
            self.last = Some(Last::Moved(replaced.page.items.swap_remove(item).at));
        }
    }

    /// Items emitted on this page.
    #[must_use]
    pub fn emitted(&self) -> u32 {
        self.emitted
    }
}

/// The next page's seek on `cell` from `W` (ADR-0141 D2, D4): after `W`'s
/// entry under `W`'s cell; within it on `W`'s own cell, whose alias group
/// may hold records after `W.pk`; at it above, whose records at the entry
/// are not consumed.
#[must_use]
pub fn seek_for(w: &OrderKey, cell: CellId) -> Seek {
    match cell.cmp(&w.cell) {
        core::cmp::Ordering::Less => Seek::After,
        // The plant: `W`'s own cell seeks past `W`'s entry, so the records
        // of its group after `W.pk` are never read.
        core::cmp::Ordering::Equal if cfg!(inf_canary_merge_own_cell_after) => Seek::After,
        core::cmp::Ordering::Equal => Seek::Within,
        core::cmp::Ordering::Greater => Seek::At,
    }
}
