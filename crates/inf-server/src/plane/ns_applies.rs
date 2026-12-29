//! The namespace applies a cell parks for its peers: a queue an origin, which
//! its apply pump runs in order, and the lanes of its connections (ADR-0255
//! D3). A lane is one connection's place at this cell once a command of its
//! left the pump, for an extent or for a cold record's read (ADR-0278 D9): the
//! command and what the connection sent after it, in order. An origin's queue
//! and lanes share one pool of its data credits `d`, so neither can hold more
//! than the origin has un-replied.
//!
//! | A lane | Event | Then |
//! |---|---|---|
//! | none | a command leaves the pump | `Waiting`, at the line's back |
//! | open | the pump's next entry has its number | the entry joins its back |
//! | `Waiting` | a lane task takes the line's front | `Running` |
//! | `Running` | an answered command waited; more are left, a lane waits | `Waiting`, at the back |
//! | `Running` | its last command is answered | none, in that step |

use inf_foundation::bounded::{Cap, CapCensus, CapError, CappedLists, ListEnds, TakenSlot};

use super::shared::{Parked, ParkedFull, parked_added, parked_removed};
use super::tasks::{peer_at, peer_index};
use super::*;
use crate::limits::{BLOB_LANE_TASKS, BLOB_WRITES_JUDGED_MAX, READ_LANES_MAX};

/// A lane's place in the cell's tables: its origin's index and its slot there.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) struct LaneId {
    origin: u16,
    slot: u16,
}

impl LaneId {
    /// The end of the line of waiting lanes.
    const NONE: LaneId = LaneId { origin: u16::MAX, slot: u16::MAX };
}

/// The number of a free lane slot: a lane number has 15 bits.
const FREE: u16 = u16::MAX;

/// What the command that opened a lane left its pump for.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Opened {
    /// An extent.
    Extent,
    /// An extent, by a write that only this cell could judge.
    Judged,
    /// The cold record it displaces: until it closes, the lane is one of the
    /// cell's [`READ_LANES_MAX`].
    Read,
}

/// One open lane, but for its number, which stands in the array the pump
/// scans.
struct Lane {
    /// Its commands that wait, in the order they were sent. The one that runs
    /// is with the lane's task, its slot held.
    commands: ListEnds,
    /// The next lane of the line, while this one waits.
    next: LaneId,
    running: bool,
    opened: Opened,
}

const _: () = assert!(
    core::mem::size_of::<Lane>() + core::mem::size_of::<u16>() == 12,
    "a lane is 12 bytes, its number included"
);
const _: () = assert!(
    core::mem::size_of::<Option<NsApply>>() == crate::limits::PARKED_ENTRY_BYTES_MAX,
    "a pool's slot is its entry, no byte more"
);

/// One origin's applies.
struct OriginApplies {
    pool: CappedLists<NsApply>,
    /// What the pump has not taken yet.
    queue: ListEnds,
    /// The numbers of the open lanes, `FREE` where a slot has none.
    numbers: Vec<u16>,
    lanes: Vec<Lane>,
    open: u16,
    judged: u16,
}

impl OriginApplies {
    /// The open lane of `number`: 32 numbers a cache line, asked only while
    /// the origin has a lane open.
    fn lane_of(&self, number: LaneNumber) -> Option<usize> {
        if self.open == 0 {
            return None;
        }
        self.numbers.iter().position(|&open| open == number.get())
    }

    /// Opens a lane of `number`: the first free slot, else one never used. The
    /// vectors hold `d` lanes, and each open lane holds a slot of the pool, so
    /// neither grows.
    fn open(&mut self, number: LaneNumber, opened: Opened) -> usize {
        let lane = Lane { commands: ListEnds::EMPTY, next: LaneId::NONE, running: false, opened };
        self.open += 1;
        self.judged += u16::from(opened == Opened::Judged);
        match self.numbers.iter().position(|&open| open == FREE) {
            Some(slot) => {
                self.numbers[slot] = number.get();
                self.lanes[slot] = lane;
                slot
            }
            None => {
                let reserved = self.numbers.capacity().min(self.lanes.capacity());
                debug_assert!(self.lanes.len() < reserved, "reserved whole");
                self.numbers.push(number.get());
                self.lanes.push(lane);
                self.lanes.len() - 1
            }
        }
    }

    /// Closes a lane and says what opened it. The free slots at the end go, so
    /// the pump scans no further than the last open lane.
    fn close(&mut self, slot: usize) -> Opened {
        let opened = self.lanes[slot].opened;
        self.numbers[slot] = FREE;
        self.open -= 1;
        self.judged -= u16::from(opened == Opened::Judged);
        while self.numbers.last() == Some(&FREE) {
            self.numbers.pop();
            self.lanes.pop();
        }
        opened
    }
}

/// An apply taken to run: its slot stays its own until it is answered, so a
/// command that leaves its pump always has a place to go to.
pub(super) struct TakenApply {
    pub(super) item: NsApply,
    slot: TakenSlot,
}

/// What a lane's task does after a command of the lane was answered.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) enum LaneStep {
    /// The lane's next command.
    Next,
    /// The lane went to the back of the line, or has closed.
    Over,
}

/// The applies of every peer of a cell. See the module's header.
pub(super) struct NsApplies {
    cell: CellId,
    origins: Vec<OriginApplies>,
    /// Entries in the origins' queues: what the pumps are woken for.
    queued: usize,
    /// The lanes that wait for a task, oldest first, over every origin.
    line: (LaneId, LaneId),
    waiting: u32,
    /// Open lanes, over every origin, and those of them opened for a read.
    open: u32,
    reading: u32,
}

impl NsApplies {
    /// `cap` entries for each of the `cells − 1` peers of `cell`, each on the
    /// census (one row, `cap`'s name).
    pub(super) fn new(
        cell: CellId,
        cells: u16,
        cap: Cap,
        census: &Rc<CapCensus>,
    ) -> Result<NsApplies, CapError> {
        let peers = usize::from(cells.saturating_sub(1));
        let entries = usize::try_from(cap.entries_max()).map_err(|_| CapError::Layout)?;
        let mut origins = Vec::new();
        origins.try_reserve_exact(peers).map_err(|_| CapError::Alloc)?;
        for _ in 0..peers {
            let (mut numbers, mut lanes) = (Vec::new(), Vec::new());
            numbers.try_reserve_exact(entries).map_err(|_| CapError::Alloc)?;
            lanes.try_reserve_exact(entries).map_err(|_| CapError::Alloc)?;
            origins.push(OriginApplies {
                pool: CappedLists::new(cap, census)?,
                queue: ListEnds::EMPTY,
                numbers,
                lanes,
                open: 0,
                judged: 0,
            });
        }
        let line = (LaneId::NONE, LaneId::NONE);
        Ok(NsApplies { cell, origins, queued: 0, line, waiting: 0, open: 0, reading: 0 })
    }

    // ---- the queue ----

    /// Whether an apply of some origin waits for its pump.
    pub(super) fn waits(&self) -> bool {
        self.queued > 0
    }

    /// Whether `origin` has no apply that waits for its pump.
    pub(super) fn is_empty_for(&self, origin: CellId) -> bool {
        self.origins[peer_index(self.cell, origin)].queue.is_empty()
    }

    /// Whether `origin` has a lane of `number` open: one compare while it has
    /// none at all.
    pub(super) fn has_lane(&self, origin: CellId, number: LaneNumber) -> bool {
        self.origins[peer_index(self.cell, origin)].lane_of(number).is_some()
    }

    /// Applies of `origin` that wait for its pump or in a lane, or run.
    #[cfg(test)]
    pub(super) fn len_for(&self, origin: CellId) -> usize {
        self.origins[peer_index(self.cell, origin)].pool.len() as usize
    }

    /// Origins with an apply that waits for their pump, in id order.
    pub(super) fn origins_waiting(&self) -> impl Iterator<Item = CellId> + '_ {
        (0..self.origins.len())
            .filter(|&i| !self.origins[i].queue.is_empty())
            .map(|i| peer_at(self.cell, i))
    }

    /// Queues an apply of `origin`, built with `make` once it has a slot. A
    /// full pool changes nothing but `fabric_parked_refused` and the row's
    /// crossings.
    pub(super) fn publish_with(
        &mut self,
        origin: CellId,
        node: &NodeState,
        make: impl FnOnce() -> NsApply,
    ) -> Result<(), ParkedFull> {
        let applies = &mut self.origins[peer_index(self.cell, origin)];
        let made = || {
            let item = make();
            parked_added(node, item.parked_bytes());
            item
        };
        match applies.pool.push_with(&mut applies.queue, made) {
            Ok(()) => {
                self.queued += 1;
                Ok(())
            }
            Err(_) => {
                node.fabric_parked_refused.set(node.fabric_parked_refused.get() + 1);
                Err(ParkedFull)
            }
        }
    }

    /// `origin`'s next apply for its pump, `None` when its queue is empty. The
    /// one test of a connection's order (ADR-0255 D1): an entry whose number
    /// has a lane open joins that lane's back, and the queue's next is asked.
    pub(super) fn take(&mut self, origin: CellId, node: &NodeState) -> Option<TakenApply> {
        let applies = &mut self.origins[peer_index(self.cell, origin)];
        loop {
            let (slot, item) = applies.pool.take_front(&mut applies.queue)?;
            self.queued -= 1;
            // Canary: the pump runs a command whose connection has a lane.
            #[cfg(not(inf_canary_lane_test_skipped))]
            if let Some(lane) = applies.lane_of(item.lane) {
                applies.pool.put_back(&mut applies.lanes[lane].commands, slot, item);
                continue;
            }
            parked_removed(node, item.parked_bytes());
            return Some(TakenApply { item, slot });
        }
    }

    /// Frees the slot of an apply of `origin` that was answered, and gives its
    /// arguments' buffer back.
    pub(super) fn done(&mut self, origin: CellId, taken: TakenApply) -> OwnedCmd {
        self.origins[peer_index(self.cell, origin)].pool.free(taken.slot);
        taken.item.args
    }

    /// `taken` leaves `origin`'s pump, before any effect, as the first command
    /// of its connection's new lane, which waits for a task. `Err` gives the
    /// apply back: `judged`, and [`BLOB_WRITES_JUDGED_MAX`] lanes of the origin
    /// were opened so.
    pub(super) fn leave(
        &mut self,
        origin: CellId,
        node: &NodeState,
        taken: TakenApply,
        judged: bool,
    ) -> Result<(), TakenApply> {
        let applies = &self.origins[peer_index(self.cell, origin)];
        if judged && u32::from(applies.judged) >= BLOB_WRITES_JUDGED_MAX {
            return Err(taken);
        }
        node.blob_lanes_opened.set(node.blob_lanes_opened.get() + 1);
        self.open_lane(origin, node, taken, if judged { Opened::Judged } else { Opened::Extent });
        Ok(())
    }

    /// Whether a write that meets its key's cold record may leave its pump to
    /// read it (ADR-0278 D9): a task is free for its lane at once, and fewer
    /// lanes were opened so than [`READ_LANES_MAX`] and than `depth`, the reads
    /// the cell's cold queue has in flight at most.
    pub(super) fn read_lane_free(&self, depth: u32) -> bool {
        let tasks = BLOB_LANE_TASKS.entries_max();
        // Canary: a lane is opened to read that waits in line for its task.
        let task = self.open < tasks || cfg!(inf_canary_read_lane_waits_in_line);
        // Canaries: the reads take the extents' tasks, or fill the cold queue.
        let share = if cfg!(inf_canary_reads_take_every_task) { tasks } else { READ_LANES_MAX };
        let depth = if cfg!(inf_canary_read_lanes_past_the_queue) { tasks } else { depth };
        task && self.reading < share.min(depth)
    }

    /// `taken` leaves `origin`'s pump, before any effect, to read its cold
    /// record as the first command of its connection's new lane. Its caller
    /// asked [`NsApplies::read_lane_free`] in this same step.
    pub(super) fn leave_to_read(&mut self, origin: CellId, node: &NodeState, taken: TakenApply) {
        self.reading += 1;
        node.read_lanes_opened.set(node.read_lanes_opened.get() + 1);
        self.open_lane(origin, node, taken, Opened::Read);
    }

    fn open_lane(
        &mut self,
        origin: CellId,
        node: &NodeState,
        TakenApply { item, slot }: TakenApply,
        opened: Opened,
    ) {
        let index = peer_index(self.cell, origin);
        let applies = &mut self.origins[index];
        #[cfg(not(inf_canary_lane_test_skipped))]
        debug_assert!(applies.lane_of(item.lane).is_none(), "the pump took it past its lane");
        let lane = applies.open(item.lane, opened);
        parked_added(node, item.parked_bytes());
        applies.pool.put_back(&mut applies.lanes[lane].commands, slot, item);
        self.open += 1;
        self.join_line(LaneId { origin: index as u16, slot: lane as u16 });
    }

    /// Whether nothing of a peer's is here: no entry queued, running or in a
    /// lane, no lane open and none in line.
    pub(super) fn at_rest(&self) -> bool {
        let idle = |origin: &OriginApplies| {
            (origin.pool.len(), origin.open, origin.judged, origin.queue.is_empty())
                == (0, 0, 0, true)
        };
        (self.queued, self.waiting, self.open, self.reading) == (0, 0, 0, 0)
            && self.origins.iter().all(idle)
    }

    // ---- the lanes ----

    /// Lanes that wait for a task.
    pub(super) fn lanes_waiting(&self) -> u32 {
        self.waiting
    }

    /// The lane that has waited longest, now its caller's to run.
    pub(super) fn next_lane(&mut self) -> Option<LaneId> {
        let id = self.line.0;
        if id == LaneId::NONE {
            return None;
        }
        self.waiting -= 1;
        let lane = &mut self.origins[usize::from(id.origin)].lanes[usize::from(id.slot)];
        debug_assert!(!lane.running, "a lane of the line is with no task");
        lane.running = true;
        self.line.0 = core::mem::replace(&mut lane.next, LaneId::NONE);
        if self.line.0 == LaneId::NONE {
            self.line.1 = LaneId::NONE;
        }
        Some(id)
    }

    /// The next command of the lane its caller runs, and its origin.
    pub(super) fn lane_command(
        &mut self,
        id: LaneId,
        node: &NodeState,
    ) -> Option<(CellId, TakenApply)> {
        let applies = &mut self.origins[usize::from(id.origin)];
        let (slot, item) =
            applies.pool.take_front(&mut applies.lanes[usize::from(id.slot)].commands)?;
        parked_removed(node, item.parked_bytes());
        Some((peer_at(self.cell, usize::from(id.origin)), TakenApply { item, slot }))
    }

    /// A command of the lane was answered; `waited` when it waited for the
    /// device. The lane closes in this step when it has none left, before the
    /// pump can look for it again. Else, after a command that waited, it goes
    /// to the back of the lanes that wait, if one does, so sixteen pipelines
    /// never keep the sixteen tasks.
    pub(super) fn lane_answered(&mut self, id: LaneId, node: &NodeState, waited: bool) -> LaneStep {
        let applies = &mut self.origins[usize::from(id.origin)];
        let slot = usize::from(id.slot);
        debug_assert!(applies.lanes[slot].running, "only a running lane has a command answered");
        if applies.lanes[slot].commands.is_empty() {
            let opened = applies.close(slot);
            self.open -= 1;
            self.reading -= u32::from(opened == Opened::Read);
            return LaneStep::Over;
        }
        // Canary: a lane keeps its task until it is empty.
        if !waited || self.waiting == 0 || cfg!(inf_canary_lane_keeps_task) {
            return LaneStep::Next;
        }
        applies.lanes[slot].running = false;
        node.blob_lane_turns.set(node.blob_lane_turns.get() + 1);
        self.join_line(id);
        LaneStep::Over
    }

    fn join_line(&mut self, id: LaneId) {
        match self.line.1 {
            LaneId::NONE => self.line.0 = id,
            tail => {
                self.origins[usize::from(tail.origin)].lanes[usize::from(tail.slot)].next = id;
            }
        }
        self.line.1 = id;
        self.waiting += 1;
    }
}

#[allow(
    clippy::disallowed_types,
    reason = "test-only: the std model the lanes are checked against"
)]
#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, VecDeque};

    use inf_foundation::bounded::CapFill;
    use inf_foundation::rng::{Entropy, SplitMix64};

    use super::*;

    const ME: CellId = CellId(1);

    fn applies<const D: u32>(cells: u16) -> NsApplies {
        let (census, mark) = CapCensus::new(ME);
        mark.take();
        let cap = Cap::entries::<D>("ns-applies-test", CapFill::Serving);
        NsApplies::new(ME, cells, cap, &census).expect("the applies")
    }

    fn apply(n: u64, lane: u32) -> NsApply {
        NsApply {
            token: FabricToken(n),
            args: OwnedCmd::from_staged(vec![0; 9]),
            ns: NsId(16),
            proto: Protocol::Resp2,
            program: false,
            lane: LaneNumber::of_slot(lane),
        }
    }

    /// Two peers' pumps and three lane tasks over a pool of 24, every step
    /// drawn: each connection's commands run in the order it sent them, one at
    /// a time and once each; an origin holds at most the pool; and a lane that
    /// waits sees another finish at most one command that waited. Of the lanes
    /// that a read opened, no more are open than it allows, whatever closes.
    #[test]
    fn one_connections_commands_run_in_order_over_pumps_lanes_and_turns() {
        const D: u32 = 24;
        const CONNS: u64 = 6;
        const DEPTH: u32 = 2;
        type Conn = (u16, u32);
        type Held = Option<(CellId, TakenApply)>;
        let node = NodeState::default();
        let mut cell = applies::<D>(3);
        let mut rng = SplitMix64::new(0x1A7E);
        let mut owed: BTreeMap<Conn, VecDeque<u64>> = BTreeMap::new();
        let mut pumps: [Option<TakenApply>; 2] = [None, None];
        let mut tasks: [Option<(LaneId, Held)>; 3] = Default::default();
        // For each waiting lane, the lanes that ended a waited command since.
        let mut seen: Vec<(LaneId, Vec<LaneId>)> = Vec::new();
        let (mut sent, mut run, mut joined, mut refused) = (0u64, 0u64, 0u64, 0u64);
        let mut ran = |owed: &mut BTreeMap<Conn, VecDeque<u64>>, from: CellId, item: &NsApply| {
            let conn = (from.0, u32::from(item.lane.get()));
            let first = owed.get_mut(&conn).and_then(VecDeque::pop_front);
            assert_eq!(first, Some(item.token.0), "{conn:?} out of order");
            run += 1;
        };
        for step in 0..60_000u32 {
            let feeding = step < 50_000;
            let peer = (rng.next_u64() % 2) as usize;
            let from = CellId([0, 2][peer]);
            match rng.next_u64() % 16 {
                0..=6 if feeding => {
                    let lane = (rng.next_u64() % CONNS) as u32;
                    let held = cell.len_for(from);
                    match cell.publish_with(from, &node, || apply(sent, lane)) {
                        Ok(()) => owed.entry((from.0, lane)).or_default().push_back(sent),
                        Err(ParkedFull) => {
                            assert_eq!(held, D as usize, "refused with room");
                            refused += 1;
                        }
                    }
                    sent += 1;
                }
                0..=11 => match pumps[peer].take() {
                    // The pump's command: it runs, or it leaves for a lane.
                    Some(taken) if rng.next_u64().is_multiple_of(2) => {
                        if rng.next_u64().is_multiple_of(2) && cell.read_lane_free(DEPTH) {
                            cell.leave_to_read(from, &node, taken);
                            assert!(cell.reading <= DEPTH, "{} lanes read", cell.reading);
                            continue;
                        }
                        cell.leave(from, &node, taken, false).ok().expect("no cap for a read");
                    }
                    Some(taken) => {
                        ran(&mut owed, from, &taken.item);
                        cell.done(from, taken);
                    }
                    None => {
                        let before = cell.queued;
                        pumps[peer] = cell.take(from, &node);
                        joined += (before - cell.queued) as u64 - u64::from(pumps[peer].is_some());
                    }
                },
                _ => {
                    let at = (rng.next_u64() % 3) as usize;
                    let Some((id, held)) = tasks[at].take() else {
                        if let Some(id) = cell.next_lane() {
                            seen.retain(|(waiting, _)| *waiting != id);
                            tasks[at] = Some((id, cell.lane_command(id, &node)));
                        }
                        continue;
                    };
                    let (from, taken) = held.expect("a running lane has a command");
                    ran(&mut owed, from, &taken.item);
                    cell.done(from, taken);
                    let waited = rng.next_u64().is_multiple_of(2);
                    let others = cell.lanes_waiting();
                    if waited {
                        for (waiting, ended) in &mut seen {
                            assert!(!ended.contains(&id), "{waiting:?} passed twice by {id:?}");
                            ended.push(id);
                        }
                    }
                    match cell.lane_answered(id, &node, waited) {
                        LaneStep::Next => {
                            assert!(!waited || others == 0, "a turn was owed");
                            tasks[at] = Some((id, cell.lane_command(id, &node)));
                        }
                        // A lane that closed gave its slot up: it is no lane any more.
                        LaneStep::Over if cell.lanes_waiting() == others => {
                            seen.iter_mut().for_each(|(_, ended)| ended.retain(|e| *e != id));
                        }
                        LaneStep::Over => {}
                    }
                }
            }
            // The lanes in line now, the new ones with nothing seen yet.
            let mut at = cell.line.0;
            while at != LaneId::NONE {
                if !seen.iter().any(|(id, _)| *id == at) {
                    seen.push((at, Vec::new()));
                }
                at = cell.origins[usize::from(at.origin)].lanes[usize::from(at.slot)].next;
            }
        }
        assert!(owed.values().all(VecDeque::is_empty), "a command never ran: {owed:?}");
        assert_eq!((run + refused, node.fabric_parked_bytes.get()), (sent, 0));
        assert_eq!(node.fabric_parked_refused.get(), refused);
        assert!(cell.at_rest(), "something is held at rest");
        let turns = node.blob_lane_turns.get();
        assert!(joined > 1_000 && turns > 1_000, "VACUOUS: {joined} joined, {turns} turns");
        let reads = node.read_lanes_opened.get();
        assert!(reads > 100, "VACUOUS: {reads} lanes opened to read");
        let slots: usize = cell.origins.iter().map(|origin| origin.lanes.len()).sum();
        assert_eq!(slots, 0, "closed lanes are scanned still");
        assert!(refused > 100, "VACUOUS: the pool was never full");
    }

    /// An origin's cap counts the lanes that its writes judged here opened, and
    /// them alone: the 129th is given back whole, a read and a blob write its
    /// arguments show still open one, and a judged lane's end makes room.
    #[test]
    fn a_judged_write_past_128_lanes_is_given_back_and_no_other_command_is() {
        let node = NodeState::default();
        let mut cell = applies::<300>(3);
        let from = CellId(0);
        let leave_of = |cell: &mut NsApplies, from: CellId, lane: u32, judged: bool| {
            cell.publish_with(from, &node, || apply(u64::from(lane), lane)).expect("room");
            let taken = cell.take(from, &node).expect("no lane of this number");
            cell.leave(from, &node, taken, judged).map_err(|taken| taken.item.token.0)
        };
        let leave =
            |cell: &mut NsApplies, lane, judged: bool| leave_of(&mut *cell, from, lane, judged);
        for lane in 0..BLOB_WRITES_JUDGED_MAX {
            assert_eq!(leave(&mut cell, lane, true), Ok(()), "judged lane {lane}");
        }
        assert_eq!(leave(&mut cell, 128, true), Err(128));
        assert_eq!(leave_of(&mut cell, CellId(2), 0, true), Ok(()), "another origin's own cap");
        assert_eq!(leave(&mut cell, 129, false), Ok(()));
        let first = cell.next_lane().expect("the oldest lane");
        let (_, taken) = cell.lane_command(first, &node).expect("its command");
        assert_eq!(taken.item.token.0, 0, "lanes are taken in line");
        cell.done(from, taken);
        assert_eq!(cell.lane_answered(first, &node, true), LaneStep::Over);
        assert_eq!(leave(&mut cell, 130, true), Ok(()));
        assert_eq!(leave(&mut cell, 131, true), Err(131));
    }

    /// A write leaves to read while fewer than sixteen lanes are open and fewer
    /// than eight, or than the cold queue's depth, were opened so.
    #[test]
    fn a_read_lane_is_free_below_its_share_the_queue_and_the_tasks() {
        let node = NodeState::default();
        let mut cell = applies::<32>(2);
        let from = CellId(0);
        let take = |cell: &mut NsApplies, lane: u32| {
            cell.publish_with(from, &node, || apply(u64::from(lane), lane)).expect("room");
            cell.take(from, &node).expect("no lane of this number")
        };
        assert!(!cell.read_lane_free(0), "a cell with no cold queue");
        for lane in 0..READ_LANES_MAX {
            assert!(cell.read_lane_free(64) && !cell.read_lane_free(lane), "read lane {lane}");
            let taken = take(&mut cell, lane);
            cell.leave_to_read(from, &node, taken);
        }
        assert!(!cell.read_lane_free(64), "a ninth");
        let first = cell.next_lane().expect("the oldest");
        let (_, taken) = cell.lane_command(first, &node).expect("its command");
        cell.done(from, taken);
        assert_eq!(cell.lane_answered(first, &node, true), LaneStep::Over);
        assert!(cell.read_lane_free(64), "a lane that closed gives its place back");
        for lane in READ_LANES_MAX..BLOB_LANE_TASKS.entries_max() {
            assert!(cell.read_lane_free(64), "{lane} open");
            let taken = take(&mut cell, lane);
            assert!(cell.leave(from, &node, taken, false).is_ok());
        }
        let taken = take(&mut cell, 31);
        assert!(cell.leave(from, &node, taken, false).is_ok());
        assert!(!cell.read_lane_free(64), "no task is free for a lane more");
    }

    /// A turn is given for a wait, and to a lane that waits: after a command
    /// that did not wait, or with no other lane in line, a lane keeps its task.
    #[test]
    fn a_lane_gives_its_turn_for_a_wait_and_to_another_alone() {
        let node = NodeState::default();
        let mut cell = applies::<8>(2);
        let from = CellId(0);
        for (n, lane) in [(0, 1), (1, 1), (2, 1), (3, 1), (4, 2)] {
            cell.publish_with(from, &node, || apply(n, lane)).expect("room");
        }
        for _ in 0..2 {
            let taken = cell.take(from, &node).expect("a command with no lane");
            assert!(cell.leave(from, &node, taken, false).is_ok());
        }
        let answer = |cell: &mut NsApplies, id: LaneId, waited: bool| {
            let (_, taken) = cell.lane_command(id, &node).expect("a command");
            let token = taken.item.token.0;
            cell.done(from, taken);
            (token, cell.lane_answered(id, &node, waited), node.blob_lane_turns.get())
        };
        let first = cell.next_lane().expect("the first lane");
        assert_eq!(answer(&mut cell, first, false), (0, LaneStep::Next, 0), "it did not wait");
        assert_eq!(answer(&mut cell, first, true), (1, LaneStep::Over, 1), "a turn is owed");
        let second = cell.next_lane().expect("the lane that waited");
        assert_eq!(answer(&mut cell, second, true), (4, LaneStep::Over, 1), "it closed");
        assert_eq!(cell.next_lane(), Some(first));
        assert_eq!(answer(&mut cell, first, true), (2, LaneStep::Next, 1), "nobody waits");
        assert!(!cell.at_rest());
        assert_eq!(answer(&mut cell, first, true), (3, LaneStep::Over, 1), "it closed");
        assert!(cell.at_rest());
    }

    /// The pool at its limit while the pump holds a command: the command's own
    /// slot takes it to a lane, whatever filled the rest meanwhile.
    #[test]
    fn a_command_that_leaves_a_full_pool_has_its_place() {
        let node = NodeState::default();
        let mut cell = applies::<3>(2);
        let from = CellId(0);
        for n in 0..3 {
            cell.publish_with(from, &node, || apply(n, 7)).expect("room");
        }
        let taken = cell.take(from, &node).expect("the first");
        assert!(cell.publish_with(from, &node, || panic!("built for a full pool")).is_err());
        assert!(cell.leave(from, &node, taken, false).is_ok());
        assert!(cell.take(from, &node).is_none(), "both followers joined the lane");
        let lane = cell.next_lane().expect("the lane");
        let order: Vec<u64> = core::iter::from_fn(|| {
            let (_, taken) = cell.lane_command(lane, &node)?;
            let token = taken.item.token.0;
            cell.done(from, taken);
            Some(token)
        })
        .collect();
        assert_eq!(order, [0, 1, 2]);
    }
}
