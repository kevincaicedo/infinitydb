//! The flat table of a pool's chunks, a node pool's or the suffix heap's:
//! one header a chunk, inline, in one allocation whose room is a power of
//! two. It alone says how a tree's backing grows, is refused and is cut. A
//! growth past the room makes the larger allocation aside, takes the chunks
//! into it, and moves the old headers when every chunk is held: a refusal
//! leaves the table as it was and has moved none. What moves is a header, so
//! a chunk stays where it is, and what names it, an id or an address, holds.
//!
//! A node's id is `chunk << 10 | slot`, so a lookup is one load from the
//! table and one from the chunk, both indexes checked. A chunk under 1,024
//! nodes leaves a hole in the ids past its last slot, which no draw issues.

use inf_foundation::fault;

use super::NONE;
use crate::limits::{
    HEAP_CHUNKS_MAX, POOL_CHUNK_NODES_MAX, POOL_CHUNK_NODES_MIN, POOL_CHUNKS_A_SIZE,
    POOL_CHUNKS_MAX, POOL_FIRST_CHUNK_NODES, TABLE_HEADERS_MIN,
};

/// The allocator refused a chunk or a table, and nothing changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Refused;

/// Capacity for exactly `count` items, untouched: the one place a tree's
/// backing asks the allocator.
pub(super) fn reserve<T>(count: usize) -> Result<Vec<T>, Refused> {
    if fault::fire(crate::fault::IDX_BACKING_REFUSE) {
        return Err(Refused);
    }
    let mut items = Vec::new();
    items.try_reserve_exact(count).map_err(|_| Refused)?;
    Ok(items)
}

/// The bits of an id that name a slot; the rest name its chunk.
const SLOT_BITS: u32 = POOL_CHUNK_NODES_MAX.ilog2();
/// How often the second chunk's nodes double before the largest chunk's.
const DOUBLINGS: u32 = (POOL_CHUNK_NODES_MAX / POOL_CHUNK_NODES_MIN).ilog2();

const _: () = {
    // Only the last table before its limit has all its room, a power of two,
    // so no growth finds more headers held than half the limit.
    assert!(POOL_CHUNKS_MAX.is_power_of_two(), "a pool's limit is a table's room");
    assert!(HEAP_CHUNKS_MAX.is_power_of_two(), "the heap's limit is a table's room");
    assert!(HEAP_CHUNKS_MAX <= POOL_CHUNKS_MAX, "no table is longer than a pool's");
    assert!(TABLE_HEADERS_MIN.is_power_of_two(), "the least room is a power of two");
    assert!(POOL_CHUNK_NODES_MAX.is_power_of_two(), "an id's low bits name every slot");
    assert!(POOL_CHUNK_NODES_MIN.is_power_of_two(), "a doubling ends at the largest chunk");
    assert!(POOL_FIRST_CHUNK_NODES <= POOL_CHUNK_NODES_MIN, "the first chunk is the least");
    assert!(POOL_CHUNK_NODES_MIN <= POOL_CHUNK_NODES_MAX, "the ladder goes up");
    assert!((POOL_CHUNKS_MAX as u64) << SLOT_BITS <= NONE as u64, "every id is below the null one");
};

/// The chunk and the slot an id names.
#[inline]
pub(super) fn locate(id: u32) -> (u32, usize) {
    (id >> SLOT_BITS, (id & (POOL_CHUNK_NODES_MAX - 1)) as usize)
}

/// The id issued after `id`: the next slot of its chunk, or the first of the
/// next chunk, past the hole a smaller chunk leaves.
#[inline]
pub(super) fn next_id(id: u32) -> u32 {
    let (chunk, slot) = locate(id);
    if slot as u32 + 1 == chunk_nodes(chunk) { (chunk + 1) << SLOT_BITS } else { id + 1 }
}

/// How often the second chunk's nodes have doubled `past` chunks after it.
#[inline]
const fn doublings(past: u32) -> u32 {
    let sizes = past / POOL_CHUNKS_A_SIZE;
    if sizes < DOUBLINGS { sizes } else { DOUBLINGS }
}

/// The nodes of a pool's chunk `chunk`.
#[inline]
pub(super) fn chunk_nodes(chunk: u32) -> u32 {
    match chunk.checked_sub(1) {
        None => POOL_FIRST_CHUNK_NODES,
        Some(past) => POOL_CHUNK_NODES_MIN << doublings(past),
    }
}

/// The nodes of a pool's chunks `0..chunks`, from their count alone.
#[inline]
pub(super) const fn capacity(chunks: u32) -> u64 {
    let Some(past) = chunks.checked_sub(1) else { return 0 };
    let doublings = doublings(past);
    let (first, least) = (POOL_FIRST_CHUNK_NODES as u64, POOL_CHUNK_NODES_MIN as u64);
    let smaller = POOL_CHUNKS_A_SIZE as u64 * least * ((1 << doublings) - 1);
    let rest = (past - doublings * POOL_CHUNKS_A_SIZE) as u64;
    first + smaller + rest * (least << doublings)
}

/// The nodes of the most chunks a pool's table holds: the ids it can issue.
pub(super) const POOL_NODES_MAX: u32 = capacity(POOL_CHUNKS_MAX) as u32;

/// Room for `count` headers more at the end of a table's allocation. Its one
/// constructor finds them there and its one use spends them, so no push
/// regrows an allocation.
struct Room<'a, C> {
    headers: &'a mut Vec<C>,
    count: usize,
}

impl<'a, C> Room<'a, C> {
    fn of(headers: &'a mut Vec<C>, count: usize) -> Option<Self> {
        (count <= headers.capacity() - headers.len()).then_some(Room { headers, count })
    }

    /// Asks for the chunks from `first` on, one by one, each header into its
    /// room. A refusal gives back the chunks this call took.
    fn fill(
        self,
        first: usize,
        mut chunk: impl FnMut(u32) -> Result<C, Refused>,
    ) -> Result<(), Refused> {
        let found = self.headers.len();
        for index in first..first + self.count {
            match chunk(index as u32) {
                Ok(header) => self.headers.push(header),
                Err(refused) => {
                    let kept = usize::from(cfg!(inf_canary_pool_refusal_keeps_chunk));
                    self.headers.truncate(found + kept);
                    return Err(refused);
                }
            }
        }
        Ok(())
    }
}

/// The least room a table has for `headers`, one at least.
fn room_for(headers: usize) -> usize {
    headers.max(TABLE_HEADERS_MIN as usize).next_power_of_two()
}

/// Chunk headers `0..chunks`, taken and given back at the end.
pub(super) struct Table<C> {
    /// Its capacity is the table's room: none, or a power of two.
    headers: Vec<C>,
}

impl<C> Table<C> {
    pub(super) const fn new() -> Self {
        Table { headers: Vec::new() }
    }

    #[inline]
    pub(super) fn chunks(&self) -> u32 {
        self.headers.len() as u32
    }

    #[inline]
    pub(super) fn get(&self, chunk: u32) -> Option<&C> {
        self.headers.get(chunk as usize)
    }

    #[inline]
    pub(super) fn get_mut(&mut self, chunk: u32) -> Option<&mut C> {
        self.headers.get_mut(chunk as usize)
    }

    /// Two chunks at once; `None` for one chunk twice or one not held.
    pub(super) fn pair_mut(&mut self, first: u32, second: u32) -> Option<[&mut C; 2]> {
        self.headers.get_disjoint_mut([first as usize, second as usize]).ok()
    }

    /// Takes the next `count` chunks, `chunk` making the one of each index.
    /// At most one allocation past theirs. The headers held move after the
    /// last chunk or not at all, each by the append and by the turn. A refusal
    /// gives back what this call took.
    pub(super) fn grow(
        &mut self,
        count: u32,
        chunk: impl FnMut(u32) -> Result<C, Refused>,
    ) -> Result<(), Refused> {
        let (held, count) = (self.headers.len(), count as usize);
        if let Some(room) = Room::of(&mut self.headers, count) {
            return room.fill(held, chunk);
        }
        let mut larger = reserve(room_for(held + count))?;
        Room::of(&mut larger, count).ok_or(Refused)?.fill(held, chunk)?;
        // Every chunk is held: the old headers go in after the new ones, in
        // room that is there, and a turn puts them first.
        larger.append(&mut self.headers);
        larger.rotate_left(count);
        self.headers = larger;
        Ok(())
    }

    /// Takes the last chunk out. The room stays: cut here, a bracket refused
    /// at a doubling would move the headers at each try. A trim cuts it.
    pub(super) fn pop(&mut self) -> Option<C> {
        self.headers.pop()
    }

    /// The room a trim leaves a table of `chunks`: none for none; room for
    /// twice them when they fill under a quarter; else what it has.
    fn trimmed_room(&self, chunks: usize) -> usize {
        let room = self.headers.capacity();
        match chunks {
            _ if cfg!(inf_canary_table_never_cut) => room,
            0 => 0,
            _ if 4 * chunks < room => room_for(2 * chunks),
            _ => room,
        }
    }

    /// Whether a trim that pops the last chunk also cuts the table: one more
    /// allocation freed.
    pub(super) fn cuts_at_pop(&self) -> bool {
        let left = self.headers.len().saturating_sub(1);
        self.trimmed_room(left) < self.headers.capacity()
    }

    /// The end of a trim's pop: the headers move to the smaller allocation
    /// their count leaves. Answers the allocations freed, one or none. When
    /// the smaller one is refused the larger stays, and the next pop asks.
    pub(super) fn cut(&mut self) -> u32 {
        let room = self.trimmed_room(self.headers.len());
        if room >= self.headers.capacity() {
            return 0;
        }
        let mut smaller = Vec::new();
        if room > 0 {
            let Ok(reserved) = reserve(room) else { return 0 };
            smaller = reserved;
            smaller.append(&mut self.headers);
        }
        self.headers = smaller;
        1
    }

    /// Bytes of the table, its unused room included.
    pub(super) fn bytes(&self) -> u64 {
        self.headers.capacity() as u64 * size_of::<C>() as u64
    }
}

#[cfg(test)]
pub(super) mod tests {
    use inf_foundation::fault::FaultSpec;

    use super::*;
    use crate::ordered::tests::ALLOC;

    /// A chunk as a pool holds one: reserved whole, never regrown.
    type Chunk = Vec<u64>;

    /// The oracle: the table's state machine, by counts and a loop that
    /// doubles. It shares no code with the table. The pool's and the heap's
    /// oracles stand on it.
    pub(in crate::ordered) mod model {
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        pub struct Table {
            pub chunks: u32,
            pub room: u32,
        }

        impl Table {
            fn room_of(headers: u32) -> u32 {
                let mut room = 4;
                while room < headers {
                    room *= 2;
                }
                room
            }

            /// Its allocator calls, the last one refused under `Err`.
            pub fn grow(&mut self, count: u32, fail_at: Option<u64>) -> Result<u64, u64> {
                let larger = self.chunks + count > self.room;
                let calls = u64::from(count) + u64::from(larger);
                if let Some(at) = fail_at
                    && at <= calls
                {
                    return Err(at);
                }
                self.chunks += count;
                if larger {
                    self.room = Table::room_of(self.chunks);
                }
                Ok(calls)
            }

            /// The room a trim's pop leaves.
            fn trimmed(&self) -> u32 {
                match self.chunks - 1 {
                    0 => 0,
                    left if self.room > 4 * left => Table::room_of(2 * left),
                    _ => self.room,
                }
            }

            /// One pop of a trim; `None` where `budget` does not cover it. A
            /// refused smaller table leaves the room.
            pub fn trim(&mut self, budget: u32, refused: bool) -> Option<u32> {
                let room = self.trimmed();
                if 1 + u32::from(room < self.room) > budget {
                    return None;
                }
                self.chunks -= 1;
                if room == self.room || (refused && room > 0) {
                    return Some(1);
                }
                self.room = room;
                Some(2)
            }
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum Op {
        Grow {
            count: u32,
            fail_at: Option<u64>,
        },
        /// What the last growth took goes back, as a bracket's undo does it.
        Undo,
        Trim {
            budget: u32,
            refused: bool,
        },
    }

    /// What a walk reached; a count that reads zero is vacuous.
    #[derive(Default, Debug)]
    struct Reached {
        moved: u64,
        refused_table: u64,
        refused_aside: u64,
        refused_in_place: u64,
        undone_room: u64,
        cut: u64,
        cut_refused: u64,
        short_budget: u64,
        emptied: u64,
        longest_move: u32,
    }

    /// The table beside the model, with where each chunk is and what the
    /// allocator holds for both.
    struct Pair {
        table: Table<Chunk>,
        model: model::Table,
        /// Each chunk's address and what was written in it when it was made.
        placed: Vec<(*const u64, u64)>,
        tags: u64,
        held_bytes: i64,
        last: u32,
        reached: Reached,
    }

    const CHUNK_BYTES: u64 = 16;

    impl Pair {
        fn new() -> Self {
            Pair {
                table: Table::new(),
                model: model::Table::default(),
                placed: Vec::new(),
                tags: 0,
                held_bytes: 0,
                last: 0,
                reached: Reached::default(),
            }
        }

        fn room(&self) -> u32 {
            (self.table.bytes() / size_of::<Chunk>() as u64) as u32
        }

        /// Runs `op` on the table with the `fail_at`-th allocation refused.
        /// Answers with it the allocator calls that were made.
        fn on_table<R>(
            &mut self,
            fail_at: Option<u64>,
            op: impl FnOnce(&mut Table<Chunk>) -> R,
        ) -> (R, u64) {
            if let Some(nth) = fail_at {
                fault::arm(crate::fault::IDX_BACKING_REFUSE, FaultSpec::Nth(nth));
            }
            let (calls, bytes, freed) =
                (ALLOC.thread_allocations(), ALLOC.thread_bytes(), ALLOC.thread_freed_bytes());
            let answer = op(&mut self.table);
            let calls = ALLOC.thread_allocations() - calls;
            let took = (ALLOC.thread_bytes() - bytes) as i64;
            self.held_bytes += took - (ALLOC.thread_freed_bytes() - freed) as i64;
            fault::disarm(crate::fault::IDX_BACKING_REFUSE);
            (answer, calls)
        }

        fn grow(&mut self, count: u32, fail_at: Option<u64>) -> bool {
            let (tags, found) = (self.tags, self.model);
            let headers = self.table.headers.as_ptr();
            let (got, calls) = self.on_table(fail_at, |table| {
                table.grow(count, |chunk| {
                    let mut made = reserve(2)?;
                    made.push(tags + u64::from(chunk));
                    Ok(made)
                })
            });
            let want = self.model.grow(count, fail_at);
            assert_eq!(got.is_ok(), want.is_ok());
            match want {
                Ok(want) => {
                    assert_eq!(calls, want, "allocator calls of a growth by {count}");
                    for chunk in found.chunks..self.model.chunks {
                        let made = self.table.get(chunk).expect("a chunk the growth took");
                        assert_eq!(made[..], [tags + u64::from(chunk)]);
                        self.placed.push((made.as_ptr(), made[0]));
                    }
                    self.last = count;
                    if self.model.room > found.room {
                        assert!(2 * found.chunks <= self.model.room, "over half the new room held");
                        self.reached.moved += u64::from(found.chunks > 0);
                        self.reached.longest_move = self.reached.longest_move.max(found.chunks);
                    }
                }
                Err(at) => {
                    assert_eq!(calls, at - 1, "allocator calls before the refusal");
                    assert_eq!(self.table.headers.as_ptr(), headers, "a refused growth moved it");
                    let larger = found.chunks + count > found.room;
                    self.reached.refused_table += u64::from(larger && at == 1);
                    self.reached.refused_aside += u64::from(larger && at > 1);
                    self.reached.refused_in_place += u64::from(!larger && at > 1);
                }
            }
            self.tags += 100_000;
            want.is_ok()
        }

        fn undo(&mut self) {
            let count = core::mem::take(&mut self.last);
            let ((), calls) = self.on_table(None, |table| {
                for _ in 0..count {
                    assert!(table.pop().is_some());
                }
            });
            assert_eq!(calls, 0, "a give-back called the allocator");
            self.model.chunks -= count;
            self.placed.truncate(self.model.chunks as usize);
            self.reached.undone_room += u64::from(self.model.room > 2 * self.model.chunks.max(4));
        }

        /// A pool's trim step, down to no chunk.
        fn trim(&mut self, budget: u32, refused: bool) {
            self.last = 0;
            let (mut freed, mut wanted) = (0, 0);
            while self.model.chunks > 0 {
                let left = budget - wanted;
                let nth = refused.then_some(1);
                let (step, _) = self.on_table(nth, |table| {
                    (u32::from(table.cuts_at_pop()) < left).then(|| {
                        table.pop().expect("a chunk is held");
                        1 + table.cut()
                    })
                });
                let room = self.model.room;
                let want = self.model.trim(left, refused);
                assert_eq!(step, want, "a trim's pop on a budget of {left}");
                let Some(want) = want else {
                    self.reached.short_budget += u64::from(left > 0);
                    break;
                };
                freed += step.unwrap_or(0);
                wanted += want;
                self.placed.truncate(self.model.chunks as usize);
                self.reached.cut += u64::from(self.model.room < room);
                self.reached.emptied += u64::from(self.model.chunks == 0);
                self.reached.cut_refused += u64::from(refused && want == 1);
                self.check();
                if !refused {
                    let most = if self.model.chunks == 0 { 0 } else { 4 * self.model.chunks };
                    assert!(self.room() <= most.max(4 * u32::from(most > 0)), "over 4 a chunk");
                }
            }
            assert!(freed <= budget);
        }

        fn apply(&mut self, op: Op) {
            match op {
                Op::Grow { count, fail_at } => _ = self.grow(count, fail_at),
                Op::Undo => self.undo(),
                Op::Trim { budget, refused } => self.trim(budget, refused),
            }
            self.check();
        }

        fn check(&self) {
            assert_eq!(self.table.chunks(), self.model.chunks, "the chunks the table holds");
            assert_eq!(self.room(), self.model.room, "room for {} chunks", self.model.chunks);
            assert_eq!(self.table.headers.capacity() as u32, self.model.room);
            let held = self.table.bytes() + u64::from(self.model.chunks) * CHUNK_BYTES;
            assert_eq!(held as i64, self.held_bytes, "the allocator's account");
            for (chunk, (at, tag)) in self.placed.iter().enumerate() {
                let header = self.table.get(chunk as u32).expect("a held chunk");
                assert_eq!((header.as_ptr(), header[..].first()), (*at, Some(tag)), "it moved");
            }
            assert!(self.table.get(self.model.chunks).is_none(), "a chunk not held");
        }
    }

    /// An id names the slot it was issued for and no other, over a chunk of
    /// every size, and none is issued in the hole past a smaller chunk.
    #[test]
    fn an_id_names_its_slot_and_no_other() {
        let sizes = [16].into_iter().chain([64, 128, 256, 512].into_iter().flat_map(|n| [n; 8]));
        let sizes: Vec<u32> = sizes.chain([1_024; 3]).collect();
        let mut table: Table<Vec<u32>> = Table::new();
        let mut id = 0;
        for (chunk, &size) in (0..).zip(&sizes) {
            assert_eq!(chunk_nodes(chunk), size, "chunk {chunk}");
            table.grow(1, |chunk| reserve(chunk_nodes(chunk) as usize)).expect("no refusal");
            for slot in 0..size {
                assert_eq!(id, chunk * 1_024 + slot, "the id issued next");
                assert_eq!(locate(id), (chunk, slot as usize));
                table.get_mut(chunk).expect("held").push(id);
                id = next_id(id);
            }
        }
        for (chunk, &size) in (0..).zip(&sizes) {
            let nodes = table.get(chunk).expect("held");
            let ids: Vec<u32> = (0..size).map(|slot| chunk * 1_024 + slot).collect();
            assert_eq!(nodes[..], ids, "chunk {chunk}");
            assert_eq!(nodes.capacity(), nodes.len(), "a full chunk");
            // The hole, up to the next chunk's first id.
            for hole in chunk * 1_024 + size..(chunk + 1) * 1_024 {
                let (at, slot) = locate(hole);
                assert_eq!((at, nodes.get(slot)), (chunk, None), "{hole}");
            }
        }
    }

    /// The nodes of any count of chunks are the sum of theirs, and the last
    /// chunk's last id is below the null one.
    #[test]
    fn the_capacity_is_the_sum_of_the_chunks() {
        let mut sum = 0;
        for chunk in 0..POOL_CHUNKS_MAX {
            assert_eq!(capacity(chunk), sum, "{chunk} chunks");
            sum += u64::from(chunk_nodes(chunk));
        }
        assert_eq!(capacity(POOL_CHUNKS_MAX), sum);
        assert_eq!(sum, 67_082_768, "the nodes a pool can hold");
        let last = (POOL_CHUNKS_MAX - 1) * 1_024 + 1_023;
        assert_eq!(locate(last), (POOL_CHUNKS_MAX - 1, 1_023));
        assert!(next_id(last) < NONE);
    }

    /// No chunk is under the one a pool of 16 and then 64 nodes a chunk has
    /// at its index, so a bracket meets a chunk's edge no more often.
    #[test]
    fn no_chunk_is_under_sixty_four_nodes_but_the_first() {
        assert_eq!(chunk_nodes(0), 16);
        for chunk in 1..2_000 {
            assert!((64..=1_024).contains(&chunk_nodes(chunk)));
            assert!(chunk_nodes(chunk) <= chunk_nodes(chunk + 1));
        }
    }

    #[test]
    fn two_chunks_at_once_are_two_or_none() {
        let mut table = Table::new();
        table.grow(9, |chunk| Ok(chunk * 3)).expect("no refusal");
        for (first, second) in [(0, 8), (8, 0), (3, 4)] {
            let pair = table.pair_mut(first, second).expect("two held chunks");
            assert_eq!(pair.map(|header| *header), [first * 3, second * 3]);
        }
        assert!(table.pair_mut(7, 7).is_none(), "one chunk is not two");
        assert!(table.pair_mut(7, 9).is_none(), "a chunk not held");
    }

    /// Each allocation of a growth refused in turn, in the room and past it:
    /// the table, its room, its headers and every chunk are as they were, and
    /// the growth asked again is granted.
    #[test]
    fn a_growth_refused_at_any_call_changes_nothing() {
        let mut reached = Reached::default();
        for held in [0, 1, 3, 4, 5, 7, 8, 9, 31, 32] {
            for count in [1, 2, 4, 5, 9, 40] {
                let mut pair = Pair::new();
                assert!(held == 0 || pair.grow(held, None));
                let calls = pair.model.clone().grow(count, None).expect("none is refused");
                for fail_at in 1..=calls {
                    let before = pair.model;
                    pair.apply(Op::Grow { count, fail_at: Some(fail_at) });
                    assert_eq!(pair.model, before, "refused at {fail_at} of {calls}");
                }
                pair.apply(Op::Grow { count, fail_at: Some(calls + 1) });
                assert_eq!(pair.model.chunks, held + count, "the control: none was refused");
                reached.refused_table += pair.reached.refused_table;
                reached.refused_aside += pair.reached.refused_aside;
                reached.refused_in_place += pair.reached.refused_in_place;
            }
        }
        assert!(reached.refused_table > 0, "VACUOUS: {reached:?}");
        assert!(reached.refused_aside > 0, "VACUOUS: {reached:?}");
        assert!(reached.refused_in_place > 0, "VACUOUS: {reached:?}");
    }

    /// A bracket refused by a later pool gives its chunks back and keeps the
    /// room of one growth for its need. Refused again a hundred times, it
    /// makes no table and moves no header; and refused in the table's own
    /// growth a hundred times, it moves none either.
    #[test]
    fn a_bracket_refused_a_hundred_times_moves_the_headers_once() {
        for (held, count, room) in [(4, 1, 8), (8, 1, 16), (8, 25, 64), (0, 3, 4)] {
            let mut pair = Pair::new();
            assert!(held == 0 || pair.grow(held, None));
            let found = pair.table.headers.as_ptr();
            for _ in 0..100 {
                pair.apply(Op::Grow { count, fail_at: Some(u64::from(count) + 1) });
                assert_eq!(pair.table.headers.as_ptr(), found, "a refused growth moved the table");
            }
            pair.apply(Op::Grow { count, fail_at: None });
            pair.apply(Op::Undo);
            assert_eq!(pair.room(), room, "one growth's room for {held} and {count}");
            let grown = pair.table.headers.as_ptr();
            for _ in 0..100 {
                // `grow` holds the calls to the chunks' alone.
                pair.apply(Op::Grow { count, fail_at: None });
                pair.apply(Op::Undo);
                assert_eq!(pair.table.headers.as_ptr(), grown, "an undone bracket moved the table");
                assert_eq!(pair.room(), room);
            }
        }
    }

    /// A trim cuts a table that fills under a quarter to twice its chunks,
    /// and not one at a quarter; to none for none. A refused cut leaves the
    /// larger table, and the next chunk freed asks again.
    #[test]
    fn a_trim_cuts_a_table_under_a_quarter_full() {
        let mut pair = Pair::new();
        assert!(pair.grow(64, None));
        for (budget, chunks, room) in [
            (0, 64, 64),
            (47, 17, 64),
            (1, 16, 64), // a quarter: whole
            (1, 16, 64), // under it: a chunk and a table, and one is allowed
            (2, 15, 32),
            (7, 8, 32),
            (2, 7, 16),
            (3, 4, 16),
            (2, 3, 8),
            (1, 2, 8),
            (2, 1, 4),
            (1, 1, 4),
            (2, 0, 0),
        ] {
            pair.apply(Op::Trim { budget, refused: false });
            assert_eq!((pair.table.chunks(), pair.room()), (chunks, room), "budget {budget}");
        }
        assert!(pair.grow(64, None));
        // 48 chunks to the quarter, then one and the table it asks to cut.
        pair.apply(Op::Trim { budget: 50, refused: true });
        assert_eq!((pair.table.chunks(), pair.room()), (15, 64), "the smaller one was refused");
        pair.apply(Op::Trim { budget: 2, refused: false });
        assert_eq!((pair.table.chunks(), pair.room()), (14, 32), "the next pop asks again");
        assert!(pair.reached.cut_refused > 0, "VACUOUS");
    }

    /// A growth that makes a larger table finds at most half the limit's
    /// headers held, whatever the growths' sizes: 32,768, 786 KB, which its
    /// append and its turn each move.
    #[test]
    fn no_growth_finds_over_half_the_limit_held() {
        let mut longest = 0;
        for stride in [1, 7, 4_095] {
            let mut table: Table<Vec<u8>> = Table::new();
            while table.chunks() < POOL_CHUNKS_MAX {
                let (held, room) = (table.chunks(), table.bytes());
                let count = stride.min(POOL_CHUNKS_MAX - held);
                table.grow(count, |_| Ok(Vec::new())).expect("no refusal");
                if table.bytes() > room {
                    longest = longest.max(held);
                    assert!(u64::from(2 * held) * 24 <= table.bytes(), "{held} at {stride}");
                }
            }
            assert_eq!(table.bytes(), 65_536 * 24, "the limit's room and no more");
        }
        assert_eq!(longest, 32_768, "the most headers a growth found held");
        assert_eq!(u64::from(longest) * 24, 786_432);
    }

    const SHORT: [Op; 9] = [
        Op::Grow { count: 1, fail_at: None },
        Op::Grow { count: 1, fail_at: Some(1) },
        Op::Grow { count: 1, fail_at: Some(2) },
        Op::Grow { count: 4, fail_at: None },
        Op::Grow { count: 4, fail_at: Some(3) },
        Op::Undo,
        Op::Trim { budget: 1, refused: false },
        Op::Trim { budget: 5, refused: false },
        Op::Trim { budget: 2, refused: true },
    ];

    /// The model's breadth-first run: every sequence of five operations from
    /// none and from a table at its doubling.
    #[test]
    fn every_short_sequence_answers_as_the_model() {
        for base in [0, 4, 9] {
            for sequence in 0..SHORT.len().pow(5) {
                let mut pair = Pair::new();
                assert!(base == 0 || pair.grow(base, None));
                let mut rest = sequence;
                for _ in 0..5 {
                    pair.apply(SHORT[rest % SHORT.len()]);
                    rest /= SHORT.len();
                }
            }
        }
    }

    /// The model's seeded walks: growths by one chunk to forty, refused at
    /// any call, undone or kept, between trims of every budget.
    #[test]
    fn a_walk_answers_as_the_model() {
        let mut rng = 0x9E37_79B9_7F4A_7C15_u64;
        let mut below = |bound: u64| {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng % bound
        };
        let mut pair = Pair::new();
        for _ in 0..20_000 {
            let count = [1, 1, 1, 2, 5, 40][below(6) as usize];
            let op = match below(8) {
                0..=2 => Op::Grow { count, fail_at: None },
                3 | 4 => Op::Grow { count, fail_at: Some(1 + below(u64::from(count) + 1)) },
                5 => Op::Undo,
                // A long trim now and then: the walk stays among the first
                // doublings, where a table moves, is cut and is emptied.
                _ => {
                    let most = if below(4) == 0 { 400 } else { 17 };
                    Op::Trim { budget: below(most) as u32, refused: below(4) == 0 }
                }
            };
            pair.apply(op);
        }
        let reached = &pair.reached;
        for (what, times) in [
            ("a move", reached.moved),
            ("a table refused", reached.refused_table),
            ("a chunk refused past the room", reached.refused_aside),
            ("a chunk refused in the room", reached.refused_in_place),
            ("room kept by an undo", reached.undone_room),
            ("a cut", reached.cut),
            ("a cut refused", reached.cut_refused),
            ("a budget short of a cut", reached.short_budget),
            ("a table emptied", reached.emptied),
        ] {
            assert!(times > 20, "VACUOUS: {what} {times} times");
        }
        assert!(reached.longest_move >= 32, "VACUOUS: {}", reached.longest_move);
    }
}
