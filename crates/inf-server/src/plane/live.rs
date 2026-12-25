//! `PUBSUB CHANNELS` and `NUMPAT` (ADR-0248 D14): every cell answers the names some connection of
//! its own receives, a page at a time and in the order of their bytes, and the asking cell merges
//! the cells' walks, so a name that stands on several of them is taken once.

use core::ops::Range;

#[cfg(test)]
use super::publish::poll_meter;
use super::pumps::YieldOnce;
use super::scatter::{LivePageSpans, parse_live_page, read_leg};
use super::*;
use crate::glob::glob_match;
use crate::limits::{LIVE_LEG_PATTERN_BYTES, LIVE_PAGE_NAMES};
use crate::pubsub::{Listing, LivePage};

/// Where a walk's next page goes on.
#[derive(Clone, PartialEq, Eq, Debug)]
enum GoesOn {
    FromTheFirst,
    /// After the name at these bytes of the page held.
    After(Range<usize>),
    /// The page held is the walk's last.
    Ended,
}

/// One cell's walk at the asker: the page that landed last, and how many of its names are taken.
/// It owes a page once they all are and it goes on.
#[derive(Debug)]
struct Walk {
    bytes: Vec<u8>,
    names: Vec<Range<usize>>,
    taken: usize,
    goes_on: GoesOn,
}

impl Walk {
    /// A walk whose first page is owed.
    fn begun() -> Walk {
        Walk { bytes: Vec::new(), names: Vec::new(), taken: 0, goes_on: GoesOn::FromTheFirst }
    }

    /// A peer's page, its names read where they lie in the leg's reply.
    fn landed(reply: OwnedReply, spans: LivePageSpans) -> Walk {
        let goes_on = spans.stopped_at.map_or(GoesOn::Ended, GoesOn::After);
        Walk { bytes: reply.into_bytes(), names: spans.names, taken: 0, goes_on }
    }

    /// The asking cell's page, copied into the empty `bytes`: its borrow of the registry ends with
    /// the step.
    fn copied(page: &LivePage<'_>, mut bytes: Vec<u8>) -> Walk {
        let mut copy = |name: &[u8]| {
            let start = bytes.len();
            bytes.extend_from_slice(name);
            start..bytes.len()
        };
        let names = page.names.iter().map(|name| copy(name)).collect();
        let goes_on = page.stopped_at.map_or(GoesOn::Ended, |name| GoesOn::After(copy(name)));
        Walk { bytes, names, taken: 0, goes_on }
    }

    /// The next name to take, `None` where the page is spent.
    fn head(&self) -> Option<&[u8]> {
        self.names.get(self.taken).map(|name| &self.bytes[name.clone()])
    }

    fn owes_a_page(&self) -> bool {
        self.taken == self.names.len() && self.goes_on != GoesOn::Ended
    }

    /// The name its next page goes on after, `None` for the walk's first page.
    fn from(&self) -> Option<&[u8]> {
        match &self.goes_on {
            GoesOn::After(name) => Some(&self.bytes[name.clone()]),
            GoesOn::FromTheFirst | GoesOn::Ended => None,
        }
    }
}

/// The merge of the cells' walks: the least name of all of them is next, and every walk whose own
/// is that name passes it too. It waits while a walk owes a page, whose names could be less.
#[derive(Debug)]
struct LiveMerge {
    walks: Vec<Walk>,
}

/// What the merge comes to at a step.
#[derive(PartialEq, Eq, Debug)]
enum Next<'a> {
    Name(&'a [u8]),
    /// A walk owes a page.
    Waits,
    Ended,
}

impl LiveMerge {
    fn of(walks: usize) -> LiveMerge {
        LiveMerge { walks: (0..walks).map(|_| Walk::begun()).collect() }
    }

    fn owes_a_page(&self, walk: usize) -> bool {
        self.walks[walk].owes_a_page()
    }

    /// A page's place in the merge; the buffer of the spent one it replaces.
    fn land(&mut self, walk: usize, page: Walk) -> Vec<u8> {
        debug_assert!(self.owes_a_page(walk), "a page lands where one is owed");
        core::mem::replace(&mut self.walks[walk], page).bytes
    }

    fn next(&mut self) -> Next<'_> {
        let mut least: Option<usize> = None;
        for (at, walk) in self.walks.iter().enumerate() {
            match walk.head() {
                Some(name) if least.is_none_or(|held| Some(name) < self.walks[held].head()) => {
                    least = Some(at);
                }
                Some(_) => {}
                None if walk.owes_a_page() => return Next::Waits,
                None => {}
            }
        }
        let Some(least) = least else { return Next::Ended };
        // Canary: the walks that stand at the same name are not moved past it.
        if !cfg!(inf_canary_live_merge_keeps_twins) {
            // The earlier walks stand past it already: `least` is the first that holds it.
            for at in least + 1..self.walks.len() {
                let twin = self.walks[at].head() == self.walks[least].head();
                self.walks[at].taken += usize::from(twin);
            }
        }
        let walk = &mut self.walks[least];
        let name = walk.names[walk.taken].clone();
        walk.taken += 1;
        Next::Name(&walk.bytes[name])
    }
}

/// A list's walks with the legs out for their next pages, at most one a peer.
struct PagesWindow<'a, 'u> {
    listing: Listing<'a>,
    legs: Legs<'u>,
    /// The walk each leg out asks a page of, in the legs' order.
    asked: Vec<usize>,
    merge: LiveMerge,
    proto: Protocol,
}

/// The asking cell's own walk among the merge's; its peers' come after it, in the cells' order.
const OWN: usize = 0;

impl PagesWindow<'_, '_> {
    /// The asking cell's next page, read in place, the names `asker`'s own `PUBLISH` alone counts
    /// it for among them: judged at each page's step, as its slot moves between two.
    fn read_own<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        &mut self,
        shared: &Shared<O, F>,
        asker: ConnKey,
    ) -> Result<(), OwnedReply> {
        #[cfg(test)]
        poll_meter::paged();
        let mut conns = shared.conns.borrow_mut();
        let alone = conns.get_mut(asker).is_some_and(|conn| conn.counts_itself_only());
        // Canary: its own names are left out of the list.
        let own = (alone && !cfg!(inf_canary_live_own_unlisted)).then_some(asker);
        let registry = shared.pubsub.borrow();
        let from = self.merge.walks[OWN].from();
        let Some(page) = registry.live_page(self.listing, from, own) else {
            return Err(error_reply(shared, self.proto, CROSS_CELL_EXECUTION_FAILED));
        };
        let spent = self.merge.land(OWN, Walk::copied(&page, shared.take_reply_buf()));
        shared.recycle_reply_buf(spent);
        Ok(())
    }

    /// A leg's page into its walk; a leg that answered none is the reply's error, never the end of
    /// a walk (ADR-0190 D2).
    fn land<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        &mut self,
        shared: &Shared<O, F>,
        outcome: OwnedOutcome,
    ) -> Result<(), OwnedReply> {
        let walk = self.asked.remove(0);
        let from = self.merge.walks[walk].from();
        let answered = match outcome {
            OwnedOutcome::Reply(reply) => {
                read_leg(shared, self.proto, reply, |view| parse_live_page(view, from))
            }
            OwnedOutcome::Ok
            | OwnedOutcome::Int(_)
            | OwnedOutcome::Nil
            | OwnedOutcome::Bool(_)
            | OwnedOutcome::Err(_)
            | OwnedOutcome::Stream { .. } => {
                Err(error_reply(shared, self.proto, CROSS_CELL_EXECUTION_FAILED))
            }
        };
        // Canary: a leg that answered no page ends its walk.
        #[cfg(inf_canary_live_failed_page_ends)]
        if answered.is_err() {
            self.merge.land(walk, Walk::copied(&LivePage::default(), Vec::new()));
            return Ok(());
        }
        let (reply, spans) = answered?;
        shared.recycle_reply_buf(self.merge.land(walk, Walk::landed(reply, spans)));
        Ok(())
    }

    /// Whether a walk of a peer owes a page.
    fn asks_a_peer(&self) -> bool {
        self.merge.walks.iter().skip(OWN + 1).any(Walk::owes_a_page)
    }
}

impl LegWindow for PagesWindow<'_, '_> {
    /// A leg that answered no page: the reply.
    type Stop = OwnedReply;

    fn receivers(&self) -> &LegReceivers {
        self.legs.receivers()
    }

    async fn settle_oldest<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        &mut self,
        shared: &Shared<O, F>,
    ) -> Result<bool, OwnedReply> {
        let Some(outcome) = self.legs.oldest().await else { return Ok(false) };
        self.land(shared, outcome)?;
        Ok(true)
    }
}

/// Reads or asks every page owed, and waits for those asked.
async fn fill<'u, O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &'u Rc<Shared<O, F>>,
    units: &'u GateUnits,
    asker: ConnKey,
    peers: &[CellId],
    window: &mut PagesWindow<'_, 'u>,
) -> Result<(), OwnedReply> {
    if window.merge.owes_a_page(OWN) {
        window.read_own(shared, asker)?;
    }
    let Listing { kind, pattern } = window.listing;
    let mut from = Vec::new();
    for (walk, &cell) in (OWN + 1..).zip(peers) {
        if !window.merge.owes_a_page(walk) {
            continue;
        }
        from.clear();
        match window.merge.walks[walk].from() {
            // reply-outcome-allow: a leg's argument, not a reply
            None => from.push(b'-'),
            Some(name) => {
                from.push(b'(');
                from.extend_from_slice(name);
            }
        }
        let leg: [&[u8]; 5] =
            [b"INF.PUBSUB", b"LIVE", kind.wire_tag(), &from, pattern.unwrap_or_default()];
        let leg = &leg[..if pattern.is_some() { 5 } else { 4 }];
        let sent = send_windowed(window, shared, async |_| {
            let to = cell.into();
            send_apply(shared, units, to, ApplyOrigin::Program, Protocol::Resp2, 0, leg).await
        });
        match sent.await? {
            Ok(waiter) => {
                window.legs.push(waiter);
                window.asked.push(walk);
            }
            Err(refused) => return Err(refused.into_reply(shared, window.proto)),
        }
    }
    while window.settle_oldest(shared).await? {}
    Ok(())
}

/// The wait before the asking cell's next page where no leg is out (ADR-0248 D14): the cell's
/// MAINTAIN ends it, for one list a turn. A yield would resume in the same iteration, which would
/// then read every page of the cell.
async fn next_page_turn<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
) {
    // Canary: a page yields in place of its wait for a turn.
    if cfg!(inf_canary_live_page_yields) {
        YieldOnce::default().await;
    } else {
        shared.page_waiters.wait(()).await;
    }
}

/// The names `listing` asks that some cell counts a receiver for, each once (ADR-0248 D4, D5): for
/// `CHANNELS` the array of them in the order of their bytes, for `NUMPAT` their number. A page of a
/// cell is asked once its last one is spent, and a turn takes at most a page's names and reads one
/// page of its own. A page that fails is the reply; the legs out are dropped, as every read's are.
pub(super) async fn program_live<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    units: &GateUnits,
    asker: ConnKey,
    proto: Protocol,
    listing: Listing<'_>,
    receivers: LegReceivers,
) -> OwnedReply {
    let peers = if shared.route_local_only { Vec::new() } else { peer_cells(shared) };
    let merge = LiveMerge::of(OWN + 1 + peers.len());
    // A pattern longer than the names a page may carry stays here: each page's leg would carry it.
    let kept = listing.pattern.filter(|pattern| pattern.len() > LIVE_LEG_PATTERN_BYTES);
    let listing = Listing { pattern: listing.pattern.filter(|_| kept.is_none()), ..listing };
    let legs = Legs::over(receivers);
    let mut window = PagesWindow { listing, legs, asked: Vec::new(), merge, proto };
    let mut listed: usize = 0;
    let mut body = match listing.kind {
        SubKind::Channel => Some(OpenReply::new(shared.take_reply_buf())),
        SubKind::Pattern => None,
    };
    loop {
        if let Err(answer) = fill(shared, units, asker, &peers, &mut window).await {
            return answer;
        }
        let mut taken = 0;
        let next = loop {
            if taken == LIVE_PAGE_NAMES {
                break Next::Waits;
            }
            match window.merge.next() {
                Next::Name(name) => {
                    taken += 1;
                    if kept.is_some_and(|pattern| !glob_match(pattern, name, false)) {
                        continue;
                    }
                    listed += 1;
                    if let Some(body) = &mut body {
                        RespWriter::new(body.reply(), proto).bulk(name);
                    }
                }
                stop @ (Next::Waits | Next::Ended) => break stop,
            }
        };
        #[cfg(test)]
        poll_meter::merged(taken);
        if next == Next::Ended {
            break;
        }
        // With no leg to wait for, the next names are the cell's next turn's.
        if !window.asks_a_peer() {
            next_page_turn(shared).await;
        }
    }
    window.merge.walks.into_iter().for_each(|walk| shared.recycle_reply_buf(walk.bytes));
    let Some(body) = body else { return int_reply(shared, proto, listed as i64) };
    let body = body.finish();
    let mut reply = OpenReply::new(shared.take_reply_buf());
    let mut w = RespWriter::new(reply.reply(), proto);
    w.array_header(listed);
    w.encoded(body.bytes());
    shared.recycle_reply_buf(body.into_bytes());
    reply.finish()
}

/// A `LIVE` leg's answer, `<kind> <from> [<pattern>]` (ADR-0248 D14): the name the page stopped at,
/// or null at the walk's end, then its live names. A refusal where a list's number is past its
/// members, never a shorter page.
pub(super) fn answer_live_leg<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    asked: &[&[u8]],
    scratch: &mut ReplyStream,
) -> StagedReply {
    let (kind, from, pattern) = match *asked {
        [kind, from] => (kind, from, None),
        [kind, from, pattern] => (kind, from, Some(pattern)),
        _ => return StagedReply::Refused,
    };
    let from = match from.split_first() {
        Some((b'-', [])) => None,
        Some((b'(', name)) => Some(name),
        Some(_) | None => return StagedReply::Refused,
    };
    let registry = shared.pubsub.borrow();
    let page = SubKind::from_wire_tag(kind)
        .and_then(|kind| registry.live_page(Listing { kind, pattern }, from, None));
    let Some(page) = page else { return StagedReply::Refused };
    let start = scratch.len();
    let reply = scratch.open();
    let mut w = RespWriter::new(reply, Protocol::Resp2);
    w.array_header(1 + page.names.len());
    match page.stopped_at {
        Some(name) => w.bulk(name),
        None => w.null(),
    }
    for name in page.names {
        w.bulk(name);
    }
    let outcome = reply.outcome();
    StagedReply::Bytes(start, scratch.len(), outcome)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::{LiveMerge, LivePage, Next, Walk};

    type Names = BTreeSet<Vec<u8>>;

    /// A page of `bound` names of `held` after `from`, the last visited its stop.
    fn page(held: &Names, from: Option<&[u8]>, bound: usize) -> Walk {
        let mut after = held.iter().filter(|name| from.is_none_or(|from| name.as_slice() > from));
        let names: Vec<&[u8]> = after.by_ref().take(bound).map(Vec::as_slice).collect();
        let stopped_at = after.next().and(names.last().copied());
        Walk::copied(&LivePage { names, stopped_at }, Vec::new())
    }

    /// Random sets on 1 to 8 walks, pages of 1 to 4 names, and between two pages a name gained or
    /// ended on some walk: what stood on one walk throughout is listed exactly once, what never
    /// stood is not, and the names ascend. Control: with no change, exactly the union.
    #[test]
    fn a_merge_lists_each_name_that_stands_once() {
        let mut state = 0x57_u64;
        let mut below = move |limit: usize| {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_889);
            (state >> 33) as usize % limit
        };
        let (mut twins, mut moved) = (0, 0);
        for round in 0..4_000 {
            let changes = round % 2 == 1;
            let mut held: Vec<Names> = vec![Names::new(); 1 + below(8)];
            for names in &mut held {
                for _ in 0..below(12) {
                    names.insert(vec![b'a' + below(24) as u8; below(3)]);
                }
            }
            let mut stood = held.clone();
            let mut ever: Names = held.iter().flatten().cloned().collect();
            twins += held.iter().map(Names::len).sum::<usize>() - ever.len();
            let mut merge = LiveMerge::of(held.len());
            let mut listed: Vec<Vec<u8>> = Vec::new();
            loop {
                match merge.next() {
                    Next::Name(name) => listed.push(name.to_vec()),
                    Next::Ended => break,
                    Next::Waits => {
                        for (at, held) in held.iter_mut().enumerate() {
                            if merge.owes_a_page(at) {
                                let landed = page(held, merge.walks[at].from(), 1 + below(4));
                                merge.land(at, landed);
                            }
                            if changes && below(3) == 0 {
                                let name = vec![b'a' + below(24) as u8; below(3)];
                                moved += 1;
                                if held.remove(&name) {
                                    stood[at].remove(&name);
                                } else {
                                    held.insert(name.clone());
                                    ever.insert(name);
                                }
                            }
                        }
                    }
                }
            }
            assert!(listed.is_sorted_by(|a, b| a < b), "live-listed-twice: {round}: {listed:?}");
            let listed: Names = listed.into_iter().collect();
            let stood: Names = stood.into_iter().flatten().collect();
            assert!(listed.is_superset(&stood), "live-missed: {round}: {stood:?} {listed:?}");
            assert!(listed.is_subset(&ever), "live-window-listed: {round}: {ever:?} {listed:?}");
            assert!(changes || listed == ever, "the union: {round}");
        }
        assert!(twins > 1_000 && moved > 1_000, "engagement: {twins} twins, {moved} moves");
    }
}
