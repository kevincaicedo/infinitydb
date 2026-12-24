//! Where the sends of a cell's pairs park (ADR-0249 D7, ADR-0255 D3): the heads
//! of every [`Line`] of every pair in one list, those behind them in another,
//! and a send's place in its line.

use super::pair::{Asks, Line, PairHead, PairWake};
use super::*;
use crate::limits::LINES_PER_PAIR;

/// One line of one pair, as its lists key it.
#[derive(Clone, Copy)]
struct LineKey(u32);

impl LineKey {
    fn new(to: CellId, line: Line) -> LineKey {
        LineKey(u32::from(to.0) * LINES_PER_PAIR + line as u32)
    }
}

/// The parked sends of every pair of one cell.
pub(super) struct PairLists {
    /// Each line's head, woken where it may go: at most one waiter a line.
    heads: WaitList<u32>,
    /// Those behind it: the oldest is woken when the head's leaving promotes
    /// it.
    behind: WaitList<u32>,
}

impl PairLists {
    /// The lists of `cell` on a node of `cells`, each line's key held before
    /// the cell serves.
    pub(super) fn build(
        nodes: &WaitNodes,
        census: &Rc<CapCensus>,
        cell: CellId,
        cells: u16,
    ) -> Result<PairLists, inf_runtime::KeysRefused> {
        let cap = inf_runtime::KeysRefused::Cap;
        let behind_keys = crate::limits::credit_waiter_keys(cells).map_err(cap)?;
        let head_keys = crate::limits::pair_head_keys(cells).map_err(cap)?;
        let lines = |peer: u16| Line::ALL.map(|line| LineKey::new(CellId(peer), line).0);
        let peers = (0..cells).filter(|&peer| peer != cell.0);
        let heads = WaitList::keyed(nodes, head_keys, census, peers.clone().flat_map(lines))?;
        // Canary: the credit list's build also holds the cell's own id.
        #[cfg(inf_canary_credit_waiter_key_extra)]
        let peers = peers.chain([cell.0]);
        let behind = WaitList::keyed(nodes, behind_keys, census, peers.flat_map(lines))?;
        Ok(PairLists { heads, behind })
    }

    /// Wakes the one waiter toward `to` that its pair named.
    pub(super) fn wake(&self, to: CellId, wake: Option<PairWake>) {
        match wake {
            None => {}
            // Canary: a settled charge wakes no head, which then waits for ever.
            Some(PairWake::Head(_)) if cfg!(inf_canary_pair_wake_dropped) => {}
            Some(PairWake::Head(line)) => {
                self.heads.wake_one(LineKey::new(to, line).0);
            }
            Some(PairWake::Promote(line)) => {
                self.behind.wake_one(LineKey::new(to, line).0);
            }
        }
    }

    /// The sends parked, over every pair.
    pub(super) fn waiting(&self) -> usize {
        self.heads.waiting() + self.behind.waiting()
    }

    /// Wakes every send parked in one line, its head and those behind it:
    /// how many each.
    #[cfg(test)]
    pub(super) fn wake_line_for_test(&self, to: CellId, line: Line) -> (usize, usize) {
        let key = LineKey::new(to, line).0;
        (self.heads.wake_all(key), self.behind.wake_all(key))
    }
}

/// A send's place in a line of its pair, from its first paced stage to its
/// stage, refusal or drop. Its drop leaves the line and wakes the waiter that
/// may go next.
pub(super) struct PairWait<'u, O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static> {
    shared: &'u Rc<Shared<O, F>>,
    to: CellId,
    asks: Asks,
    /// Its place among the pair's waiters.
    ticket: u64,
    /// The line's head token, held from its grant to the drop.
    head: Option<PairHead>,
}

impl<'u, O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static> PairWait<'u, O, F> {
    /// Joins the line of `asks` toward `to`: its head, with the token, when no
    /// waiter holds it, else behind.
    pub(super) fn join(shared: &'u Rc<Shared<O, F>>, to: CellId, asks: Asks) -> PairWait<'u, O, F> {
        let (ticket, head) = shared.fabric.borrow_mut().join(to, asks);
        PairWait { shared, to, asks, ticket, head }
    }

    pub(super) fn head(&self) -> Option<&PairHead> {
        self.head.as_ref()
    }

    /// The head was refused again: the waiter that may go in its place is
    /// woken before it parks.
    pub(super) fn stays(&self) {
        let next = self.shared.fabric.borrow().stays(self.to, self.asks.pace.line());
        self.shared.pair_lists.wake(self.to, next);
    }

    /// Where a head waits for its next wake.
    pub(super) fn park_head(&self) -> impl Future<Output = ()> + use<O, F> {
        self.shared.pair_lists.heads.wait(LineKey::new(self.to, self.asks.pace.line()).0)
    }

    /// Where a waiter behind the head waits for its promotion.
    pub(super) fn park_behind(&self) -> impl Future<Output = ()> + use<O, F> {
        self.shared.pair_lists.behind.wait(LineKey::new(self.to, self.asks.pace.line()).0)
    }

    /// Claims the head a promotion woke this place to, writing its token into
    /// the place, the one holder whose drop gives it back; false for a wake
    /// with no promotion.
    pub(super) fn claim(&mut self) -> bool {
        debug_assert!(self.head.is_none(), "a place behind the head claims it once");
        self.head = self.shared.fabric.borrow_mut().claim(self.to, self.ticket, self.asks);
        self.head.is_some()
    }
}

impl<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static> Drop for PairWait<'_, O, F> {
    fn drop(&mut self) {
        let next = {
            let mut fabric = self.shared.fabric.borrow_mut();
            match self.head.take() {
                Some(head) => fabric.leave_head(head),
                None => fabric.leave_behind(self.to, self.asks.pace.line()),
            }
        };
        self.shared.pair_lists.wake(self.to, next);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two lines under one key would share a wake, and the waiter it was meant
    /// for would sleep on.
    #[test]
    fn each_line_of_each_pair_has_a_key_of_its_own() {
        let keys = (0..64).flat_map(|to| Line::ALL.map(|line| LineKey::new(CellId(to), line).0));
        let keys: Vec<u32> = keys.collect();
        assert!(keys.windows(2).all(|two| two[0] < two[1]), "line-keys-collide: {keys:?}");
    }
}
