//! The suffix heap of an ordered map: a boundary-tag allocator over dense
//! chunks. A block is a run of 8 B units with a tag at each end, its size
//! and whether it is live. A draw takes a free block of its size or splits a
//! larger one; a free merges with each free neighbour, so freed space serves
//! any request it is large enough for. Free blocks are linked through their
//! own bytes: a free makes no allocator call. A chunk whose last block is
//! freed is a spare, and a draw that needs one activates the lowest, so live
//! blocks gather at the heap's start and its end drains: the one place a
//! heap that moves nothing can give back. Nothing here walks but the checks.

use super::pool::{Short, lowered};
use super::table::{Refused, Table, reserve};
use super::{NONE, ORDERED_KEY_MAX, OrderedMapError};
use crate::instance::{InstanceId, InstanceStamp};
use crate::limits::{
    HEAP_BLOCK_BYTES_MAX, HEAP_BLOCK_BYTES_MIN, HEAP_CHUNK_BYTES_MAX, HEAP_CHUNK_BYTES_MIN,
    HEAP_CHUNKS_A_SIZE, HEAP_CHUNKS_MAX,
};

const UNIT_BYTES: u32 = 8;
const TAG_BYTES: u32 = 2;
const BLOCK_UNITS_MIN: u32 = HEAP_BLOCK_BYTES_MIN / UNIT_BYTES;

/// A free block's links, after its first tag, and beside them the size no
/// tag holds; at its other end that size sits before the last tag.
const PREV_AT: u32 = TAG_BYTES;
const NEXT_AT: u32 = PREV_AT + 4;
const SIZE_AT: u32 = NEXT_AT + 4;
const FOOT_SIZE_BYTES: u32 = 4 + TAG_BYTES;

/// The live bit of a tag; the rest is the block's units. A zero tag is no
/// block's.
const LIVE: u16 = 1 << 15;
/// The tag of a free block whose units pass a tag: one unit is no block's.
const LARGE: u16 = 1;

const OFFSET_BITS: u32 = HEAP_CHUNK_BYTES_MAX.ilog2();

/// A list a block size from 16 B to 1,024 B, and one for every larger block.
const LISTS: usize = 128;
const LARGER: usize = LISTS - 1;
const SPARE_WORDS: usize = HEAP_CHUNKS_MAX as usize / 64;

const _: () = {
    assert!(SIZE_AT + 4 <= HEAP_BLOCK_BYTES_MIN, "a free block's start fits the smallest block");
    let largest = ORDERED_KEY_MAX - 8 + 2 * TAG_BYTES as usize;
    assert!(largest <= HEAP_BLOCK_BYTES_MAX as usize, "the longest suffix fits the largest block");
    let exact = HEAP_BLOCK_BYTES_MAX / UNIT_BYTES - BLOCK_UNITS_MIN + 1;
    assert!(exact as usize <= LARGER, "every exact list and the larger one have a head");
    assert!(HEAP_CHUNKS_MAX as u64 <= 1 << (u32::BITS - OFFSET_BITS), "an address names them all");
    assert!(size_of::<Heads>() == 1024, "the heads and the spare map are one kilobyte");
};

/// The sizes a heap is built of. Only tests narrow them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Geometry {
    pub(super) block_units_max: u32,
    pub(super) chunk_bytes_min: u32,
    pub(super) chunk_bytes_max: u32,
    pub(super) chunks_a_size: u32,
    pub(super) chunks_max: u32,
}

impl Geometry {
    pub(super) const SHIPPED: Geometry = Geometry {
        block_units_max: HEAP_BLOCK_BYTES_MAX / UNIT_BYTES,
        chunk_bytes_min: HEAP_CHUNK_BYTES_MIN,
        chunk_bytes_max: HEAP_CHUNK_BYTES_MAX,
        chunks_a_size: HEAP_CHUNKS_A_SIZE,
        chunks_max: HEAP_CHUNKS_MAX,
    };

    /// How often the first chunk's size has doubled at `chunk`.
    fn doublings(self, chunk: u32) -> u32 {
        (chunk / self.chunks_a_size).min((self.chunk_bytes_max / self.chunk_bytes_min).ilog2())
    }

    fn chunk_bytes(self, chunk: u32) -> u32 {
        self.chunk_bytes_min << self.doublings(chunk)
    }

    /// Bytes of chunks `0..chunks`, from their count alone.
    fn capacity(self, chunks: u32) -> u64 {
        let doublings = self.doublings(chunks);
        let smaller = u64::from(self.chunks_a_size)
            * u64::from(self.chunk_bytes_min)
            * ((1 << doublings) - 1);
        let rest = chunks - doublings * self.chunks_a_size;
        smaller + u64::from(rest) * u64::from(self.chunk_bytes_min << doublings)
    }

    /// Largest blocks `bytes` of free space is sure to serve.
    fn regions(self, bytes: u64) -> u32 {
        (bytes / u64::from(self.block_units_max * UNIT_BYTES)) as u32
    }

    fn list_of(self, units: u32) -> usize {
        if units > self.block_units_max { LARGER } else { (units - BLOCK_UNITS_MIN) as usize }
    }
}

/// The units a suffix of `len` bytes takes: its tags, a whole unit, never
/// under the smallest block.
fn block_units(len: usize) -> u32 {
    let units = (len as u32 + 2 * TAG_BYTES).max(HEAP_BLOCK_BYTES_MIN).div_ceil(UNIT_BYTES);
    if cfg!(inf_canary_heap_blocks_power_of_two) { units.next_power_of_two() } else { units }
}

#[inline]
fn locate(addr: u32) -> (u32, u32) {
    (addr >> OFFSET_BITS, addr & ((1 << OFFSET_BITS) - 1))
}

#[inline]
fn address(chunk: u32, offset: u32) -> u32 {
    chunk << OFFSET_BITS | offset
}

/// A free named no live block of that length. Nothing changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct NotLive;

/// One chunk: reserved whole, never regrown. `bytes` is as long as its
/// blocks have reached, so a tail no block reached is never touched; only
/// the chunk's last block, free, ends past it, and its last tag is the one
/// tag nothing reads, so it has none there.
struct HeapChunk {
    bytes: Vec<u8>,
    /// The heap's stamp when this chunk was activated; under any other, or
    /// none, it is a spare.
    stamp: Option<InstanceId>,
    live: u32,
}

impl HeapChunk {
    fn span(at: u32, bytes: u32) -> core::ops::Range<usize> {
        at as usize..(at + bytes) as usize
    }

    /// Zero, no block's tag, where no block has reached.
    #[inline]
    fn tag(&self, at: u32) -> u16 {
        match self.bytes.get(Self::span(at, TAG_BYTES)) {
            Some(&[low, high]) => u16::from_le_bytes([low, high]),
            Some(_) | None => 0,
        }
    }

    #[inline]
    fn word(&self, at: u32) -> u32 {
        match self.bytes.get(Self::span(at, 4)) {
            Some(&[a, b, c, d]) => u32::from_le_bytes([a, b, c, d]),
            Some(_) | None => NONE,
        }
    }

    #[inline]
    fn put_tag(&mut self, at: u32, tag: u16) {
        self.bytes[Self::span(at, TAG_BYTES)].copy_from_slice(&tag.to_le_bytes());
    }

    #[inline]
    fn put_word(&mut self, at: u32, word: u32) {
        self.bytes[Self::span(at, 4)].copy_from_slice(&word.to_le_bytes());
    }

    /// Extends what the blocks have reached to `end`, inside the chunk.
    fn reach(&mut self, end: u32) {
        let end = end as usize;
        if end > self.bytes.len() {
            assert!(end <= self.bytes.capacity(), "a heap chunk is never regrown");
            self.bytes.resize(end, 0);
        }
    }

    /// The units of the live block at `offset`.
    #[inline]
    fn live_units(&self, offset: u32) -> Option<u32> {
        let tag = self.tag(offset);
        (tag & LIVE != 0).then_some(u32::from(tag & !LIVE))
    }

    /// The units of the free block at `offset`.
    #[inline]
    fn free_units(&self, offset: u32) -> Option<u32> {
        match self.tag(offset) {
            0 => None,
            LARGE => Some(self.word(offset + SIZE_AT)),
            tag => (tag & LIVE == 0).then_some(u32::from(tag)),
        }
    }

    /// The units of the block that ends at `offset`, and whether it is live.
    #[inline]
    fn units_before(&self, offset: u32) -> Option<(u32, bool)> {
        match self.tag(offset.checked_sub(TAG_BYTES)?) {
            0 => None,
            LARGE => Some((self.word(offset.checked_sub(FOOT_SIZE_BYTES)?), false)),
            tag => Some((u32::from(tag & !LIVE), tag & LIVE != 0)),
        }
    }

    fn write_live(&mut self, offset: u32, units: u32, suffix: &[u8]) {
        let end = offset + units * UNIT_BYTES;
        self.reach(end);
        let tag = LIVE | units as u16;
        self.put_tag(offset, tag);
        self.put_tag(end - TAG_BYTES, tag);
        self.bytes[Self::span(offset + TAG_BYTES, suffix.len() as u32)].copy_from_slice(suffix);
    }

    /// A free block at the head of its list, `next` after it.
    fn write_free(&mut self, offset: u32, units: u32, next: u32) {
        self.reach(offset + HEAP_BLOCK_BYTES_MIN);
        let (tag, large) = match u16::try_from(units) {
            Ok(tag) if tag & LIVE == 0 => (tag, false),
            Ok(_) | Err(_) => (LARGE, true),
        };
        self.put_tag(offset, tag);
        self.put_word(offset + PREV_AT, NONE);
        self.put_word(offset + NEXT_AT, next);
        let end = offset + units * UNIT_BYTES;
        let reached = end as usize <= self.bytes.len();
        if large {
            self.put_word(offset + SIZE_AT, units);
        }
        if large && reached {
            self.put_word(end - FOOT_SIZE_BYTES, units);
        }
        if reached {
            self.put_tag(end - TAG_BYTES, tag);
        }
    }

    /// Overwrites what a freed block held, between its tags: what still reads
    /// it then misroutes against a test's shadow. No tag is live in it.
    fn poison(&mut self, offset: u32, units: u32) {
        let held = Self::span(offset + TAG_BYTES, units * UNIT_BYTES - 2 * TAG_BYTES);
        self.bytes[held].fill(0x5A);
    }

    /// Whether a block of `units` starts at `offset`, by its other tag and
    /// the block before it: a tag alone may be a key's bytes.
    fn starts_block(&self, offset: u32, units: u32) -> bool {
        let tag = self.tag(offset);
        if self.tag(offset + units * UNIT_BYTES - TAG_BYTES) != tag {
            return false;
        }
        let Some((before, _)) = self.units_before(offset) else { return offset == 0 };
        let start = before.checked_mul(UNIT_BYTES).and_then(|bytes| offset.checked_sub(bytes));
        start.is_some_and(|start| self.tag(start) == self.tag(offset - TAG_BYTES))
    }
}

/// The free lists' first blocks and the map of spares below the frontier:
/// one allocation, owned before the first chunk, so no draw after an
/// `acquire` makes it.
#[derive(Clone, Copy)]
struct Heads {
    lists: [u32; LISTS],
    spares: [u64; SPARE_WORDS],
}

impl Heads {
    const EMPTY: Heads = Heads { lists: [NONE; LISTS], spares: [0; SPARE_WORDS] };
}

/// Suffixes of a tree's keys. An address is `chunk << 20 | offset` of a
/// block's start; its suffix follows the block's first tag. When every chunk
/// the 12 bits name is owned and none has room, a draw is `HeapFull`.
pub(super) struct KeyHeap {
    chunks: Table<HeapChunk>,
    heads: Option<Box<[Heads; 1]>>,
    /// The lists that hold a block.
    mask: u128,
    /// The words of the spare map that are not zero.
    spare_words: u64,
    /// The bits of the spare map: spares below `used`.
    spares_below: u32,
    /// Chunks below this were activated since the last truncate; the rest
    /// are spares nothing touched.
    used: u32,
    /// Largest blocks the free blocks and the spares are sure to serve.
    regions: u32,
    live: u32,
    /// Suffixes and tags of the live blocks: what is not slack.
    held_bytes: u64,
    /// Units of the live blocks: what no free block and no spare holds.
    live_units: u64,
    /// Owned-only draws that found nothing owned.
    shorts: u64,
    /// The tree's: its one copy, so a truncate makes the tree and its heap
    /// new in one step.
    stamp: InstanceId,
    #[cfg(test)]
    pub(super) geometry: Geometry,
}

impl KeyHeap {
    pub(super) fn new(stamp: InstanceStamp) -> Self {
        KeyHeap {
            chunks: Table::new(),
            heads: None,
            mask: 0,
            spare_words: 0,
            spares_below: 0,
            used: 0,
            regions: 0,
            live: 0,
            held_bytes: 0,
            live_units: 0,
            shorts: 0,
            stamp: stamp.into_id(),
            #[cfg(test)]
            geometry: Geometry::SHIPPED,
        }
    }

    /// The instance of the tree the heap is of.
    #[inline]
    pub(super) fn instance(&self) -> InstanceId {
        self.stamp
    }

    fn geometry(&self) -> Geometry {
        #[cfg(test)]
        {
            self.geometry
        }
        #[cfg(not(test))]
        {
            Geometry::SHIPPED
        }
    }

    fn heads_mut(&mut self) -> &mut Heads {
        let heads = self.heads.as_mut().expect("the heads are owned before the first chunk");
        &mut heads[0]
    }

    fn chunk(&self, chunk: u32) -> &HeapChunk {
        self.chunks.get(chunk).expect("a block and a spare are in a held chunk")
    }

    fn chunk_mut(&mut self, chunk: u32) -> &mut HeapChunk {
        self.chunks.get_mut(chunk).expect("a block and a spare are in a held chunk")
    }

    fn is_spare(&self, chunk: u32) -> bool {
        self.chunks.get(chunk).is_some_and(|held| held.stamp != Some(self.stamp))
    }

    /// Spare chunks, from two maintained counts.
    fn spares(&self) -> u32 {
        self.spares_below + lowered(self.chunks.chunks(), self.used)
    }

    /// Draws of any size that cannot fail and make no allocator call: a draw
    /// takes at most one largest block's bytes of one free block or spare,
    /// and a free takes none.
    pub(super) fn owned_blocks(&self) -> u32 {
        self.regions
    }

    pub(super) fn reserved_bytes(&self) -> u64 {
        let heads = if self.heads.is_some() { size_of::<Heads>() as u64 } else { 0 };
        self.geometry().capacity(self.chunks.chunks()) + self.chunks.bytes() + heads
    }

    pub(super) fn slack_bytes(&self) -> u64 {
        self.geometry().capacity(self.chunks.chunks()).saturating_sub(self.held_bytes)
    }

    /// The first `len` bytes of the suffix in the live block at `addr`. A
    /// chunk that is not held reads as an empty one.
    #[inline]
    pub(super) fn get(&self, addr: u32, len: usize) -> &[u8] {
        let (chunk, offset) = locate(addr);
        let bytes: &[u8] = match self.chunks.get(chunk) {
            Some(held) => {
                debug_assert_eq!(held.stamp, Some(self.stamp), "a suffix is in an active chunk");
                debug_assert!(
                    held.live_units(offset).is_some_and(|units| units >= block_units(len)),
                    "a suffix is in a live block that holds it"
                );
                &held.bytes
            }
            None => &[],
        };
        &bytes[HeapChunk::span(offset + TAG_BYTES, len as u32)]
    }

    // -- free blocks --------------------------------------------------------

    fn push_free(&mut self, addr: u32, units: u32) {
        let geometry = self.geometry();
        let list = geometry.list_of(units);
        self.regions += geometry.regions(u64::from(units * UNIT_BYTES));
        self.mask |= 1 << list;
        let next = core::mem::replace(&mut self.heads_mut().lists[list], addr);
        let (chunk, offset) = locate(addr);
        self.chunk_mut(chunk).write_free(offset, units, next);
        self.set_link(next, PREV_AT, addr);
    }

    fn unlink(&mut self, addr: u32, units: u32) {
        let geometry = self.geometry();
        self.regions = lowered(self.regions, geometry.regions(u64::from(units * UNIT_BYTES)));
        let (chunk, offset) = locate(addr);
        let held = self.chunk(chunk);
        let (prev, next) = (held.word(offset + PREV_AT), held.word(offset + NEXT_AT));
        self.set_link(next, PREV_AT, prev);
        if prev != NONE {
            self.set_link(prev, NEXT_AT, next);
            return;
        }
        let list = geometry.list_of(units);
        self.heads_mut().lists[list] = next;
        if next == NONE {
            self.mask &= !(1 << list);
        }
    }

    /// Writes one link of the free block at `addr`, when there is one.
    fn set_link(&mut self, addr: u32, link_at: u32, to: u32) {
        if addr != NONE {
            let (chunk, offset) = locate(addr);
            self.chunk_mut(chunk).put_word(offset + link_at, to);
        }
    }

    /// The list a request of `block` units is served from: its own size; a
    /// size that leaves a whole block behind, or the larger blocks, which
    /// leave one or are one unit over the largest request; last the size one
    /// unit over, which is taken whole.
    fn pick(&self, block: u32) -> Option<usize> {
        let exact = (block - BLOCK_UNITS_MIN) as usize;
        let held = |list: usize| self.mask & (1 << list) != 0;
        if held(exact) {
            return Some(exact);
        }
        let splits = self.mask & (u128::MAX << (exact + BLOCK_UNITS_MIN as usize).min(LARGER));
        if splits != 0 {
            return Some(splits.trailing_zeros() as usize);
        }
        (block < self.geometry().block_units_max && held(exact + 1)).then_some(exact + 1)
    }

    // -- chunks -------------------------------------------------------------

    /// Owns the heads. `Ok(true)`: this call took them.
    fn take_heads(&mut self) -> Result<bool, OrderedMapError> {
        if self.heads.is_some() {
            return Ok(false);
        }
        let mut heads = reserve(1).map_err(|Refused| OrderedMapError::NoMemory)?;
        heads.push(Heads::EMPTY);
        let heads = Box::try_from(heads.into_boxed_slice());
        self.heads = Some(heads.map_err(|_| OrderedMapError::NoMemory)?);
        Ok(true)
    }

    /// The chunks past the held ones that bring the largest blocks owned to
    /// `need`: arithmetic alone, so a need past what an address names is
    /// refused before the allocator is asked.
    fn chunks_short(&self, need: u32) -> Result<u32, OrderedMapError> {
        let (geometry, held) = (self.geometry(), self.chunks.chunks());
        let (mut owned, mut chunks) = (self.regions, held);
        while owned < need {
            if chunks >= geometry.chunks_max {
                return Err(OrderedMapError::HeapFull);
            }
            owned += geometry.regions(u64::from(geometry.chunk_bytes(chunks)));
            chunks += 1;
        }
        Ok(chunks - held)
    }

    /// Takes the next `count` chunks, each a spare, and at most once a larger
    /// table for them. A refusal leaves the heap as it was.
    fn grow(&mut self, count: u32) -> Result<(), OrderedMapError> {
        let (geometry, held) = (self.geometry(), self.chunks.chunks());
        let chunk = |chunk| {
            let bytes = reserve(geometry.chunk_bytes(chunk) as usize)?;
            Ok(HeapChunk { bytes, stamp: None, live: 0 })
        };
        self.chunks.grow(count, chunk).map_err(|Refused| OrderedMapError::NoMemory)?;
        for chunk in held..held + count {
            self.regions += geometry.regions(u64::from(geometry.chunk_bytes(chunk)));
        }
        Ok(())
    }

    /// Frees the last chunk, which is a spare.
    fn pop_spare(&mut self) {
        let Some(chunk) = self.chunks.chunks().checked_sub(1) else { return };
        debug_assert!(self.is_spare(chunk), "a chunk that goes back is a spare");
        let geometry = self.geometry();
        if chunk < self.used {
            let (word, bit) = ((chunk / 64) as usize, 1 << (chunk % 64));
            let words = &mut self.heads_mut().spares[word];
            *words &= !bit;
            if *words == 0 {
                self.spare_words &= !(1 << word);
            }
            self.spares_below = lowered(self.spares_below, 1);
            self.used = chunk;
        }
        let bytes = u64::from(geometry.chunk_bytes(chunk));
        self.regions = lowered(self.regions, geometry.regions(bytes));
        self.chunks.pop();
    }

    /// The lowest spare: the map's first bit, else the chunk at the
    /// frontier, which every spare below it precedes.
    fn take_spare(&mut self) -> Option<u32> {
        if self.spare_words != 0 {
            let word = self.spare_words.trailing_zeros();
            let bits = &mut self.heads_mut().spares[word as usize];
            let bit = bits.trailing_zeros();
            *bits &= *bits - 1;
            if *bits == 0 {
                self.spare_words &= self.spare_words - 1;
            }
            self.spares_below = lowered(self.spares_below, 1);
            return Some(word * 64 + bit);
        }
        if self.used >= self.chunks.chunks() {
            return None;
        }
        self.used += 1;
        Some(self.used - 1)
    }

    /// A spare becomes one free block: a tag, its links and a list head.
    fn activate(&mut self, chunk: u32) {
        let (geometry, stamp) = (self.geometry(), self.stamp);
        let bytes = geometry.chunk_bytes(chunk);
        self.regions = lowered(self.regions, geometry.regions(u64::from(bytes)));
        let held = self.chunk_mut(chunk);
        held.stamp = Some(stamp);
        held.live = 0;
        // What an earlier use left: no stale tag outlives an activation.
        held.bytes.clear();
        self.push_free(address(chunk, 0), bytes / UNIT_BYTES);
    }

    /// A chunk with no live block and on no list is a spare.
    fn deactivate(&mut self, chunk: u32) {
        let geometry = self.geometry();
        self.regions += geometry.regions(u64::from(geometry.chunk_bytes(chunk)));
        self.chunk_mut(chunk).stamp = None;
        let word = (chunk / 64) as usize;
        self.heads_mut().spares[word] |= 1 << (chunk % 64);
        self.spare_words |= 1 << word;
        self.spares_below += 1;
    }

    // -- draws --------------------------------------------------------------

    /// A block for `suffix`, growing when nothing owned has room: for a path
    /// with no admit. A refusal leaves every block as it was.
    pub(super) fn alloc(&mut self, suffix: &[u8]) -> Result<u32, OrderedMapError> {
        self.take_heads()?;
        if let Some(addr) = self.draw(suffix) {
            return Ok(addr);
        }
        // Every chunk serves a largest block, so one is all it can lack.
        self.grow(self.chunks_short(1)?)?;
        self.draw(suffix).ok_or(OrderedMapError::HeapFull)
    }

    /// A block for `suffix` from what the heap owns. No allocator call.
    pub(super) fn alloc_owned(&mut self, suffix: &[u8]) -> Result<u32, Short> {
        #[cfg(inf_canary_heap_heads_late)]
        let _ = self.take_heads();
        let drawn = self.draw(suffix);
        self.shorts += u64::from(drawn.is_none());
        drawn.ok_or(Short)
    }

    /// A block for `suffix` while a share is open: from what the heap owns. A
    /// draw that finds nothing owned is the counted shortfall of ADR-0227 D5,
    /// and the heap then grows: the backstop's fallback, never the design.
    pub(super) fn alloc_reserved(&mut self, suffix: &[u8]) -> Result<u32, OrderedMapError> {
        match self.alloc_owned(suffix) {
            Ok(addr) => Ok(addr),
            Err(Short) => self.alloc(suffix),
        }
    }

    /// Takes a free block of the suffix's size, or splits a larger one.
    fn draw(&mut self, suffix: &[u8]) -> Option<u32> {
        let block = block_units(suffix.len());
        debug_assert!(!suffix.is_empty(), "an empty suffix takes no block");
        debug_assert!(block <= self.geometry().block_units_max, "no suffix passes the largest");
        let list = match self.pick(block) {
            Some(list) => list,
            None => {
                let spare = self.take_spare()?;
                self.activate(spare);
                self.pick(block)?
            }
        };
        let addr = self.heads_mut().lists[list];
        let (chunk, offset) = locate(addr);
        let units = self.chunk(chunk).free_units(offset)?;
        self.unlink(addr, units);
        let rest = units - block;
        let mut taken = units;
        if cfg!(not(inf_canary_heap_never_splits)) && rest >= BLOCK_UNITS_MIN {
            self.push_free(addr + block * UNIT_BYTES, rest);
            taken = block;
        }
        let held = self.chunk_mut(chunk);
        held.write_live(offset, taken, suffix);
        held.live += 1;
        self.live += 1;
        self.held_bytes += suffix.len() as u64 + u64::from(2 * TAG_BYTES);
        self.live_units += u64::from(taken);
        Some(addr)
    }

    /// The units of the live block at `addr`, when a suffix of `len` bytes
    /// is what it was drawn for, or one unit over.
    fn held_units(&self, addr: u32, len: usize) -> Option<u32> {
        let (chunk, offset) = locate(addr);
        let held = self.chunks.get(chunk).filter(|held| held.stamp == Some(self.stamp))?;
        // A live block's last tag reads live too, and no block starts there.
        if !offset.is_multiple_of(UNIT_BYTES) {
            return None;
        }
        #[cfg(inf_canary_heap_free_unchecked)]
        if let Some(units) = held.free_units(offset) {
            return Some(units);
        }
        let units = held.live_units(offset)?;
        let block = block_units(len);
        if cfg!(inf_canary_heap_free_ignores_length) {
            return Some(units);
        }
        let drawable = len > 0 && block <= self.geometry().block_units_max;
        (drawable && (units == block || units == block + 1)).then_some(units)
    }

    /// Frees the block a suffix of `len` bytes took at `addr`, merged with
    /// each free neighbour. No allocator call: the links go in the block.
    pub(super) fn release(&mut self, addr: u32, len: usize) -> Result<(), NotLive> {
        let units = self.held_units(addr, len).ok_or(NotLive)?;
        let (chunk, offset) = locate(addr);
        #[cfg(not(any(inf_canary_heap_free_unchecked, inf_canary_heap_merge_keeps_tag)))]
        debug_assert!(self.chunk(chunk).starts_block(offset, units), "a freed block starts here");
        let held = self.chunk_mut(chunk);
        if cfg!(test) {
            held.poison(offset, units);
        }
        held.live = lowered(held.live, 1);
        self.live = lowered(self.live, 1);
        self.held_bytes = lowered(self.held_bytes, len as u64 + u64::from(2 * TAG_BYTES));
        self.live_units = lowered(self.live_units, u64::from(units));
        let (begin, merged) = self.merge(chunk, offset, units);
        if merged * UNIT_BYTES == self.geometry().chunk_bytes(chunk) {
            debug_assert_eq!(self.chunk(chunk).live, 0, "a chunk that is one free block");
            self.deactivate(chunk);
        } else {
            self.push_free(address(chunk, begin), merged);
        }
        Ok(())
    }

    /// Takes the free neighbours of the block at `offset` off their lists.
    /// Answers the offset and the units of the block they make with it.
    fn merge(&mut self, chunk: u32, offset: u32, units: u32) -> (u32, u32) {
        if cfg!(inf_canary_heap_merge_skipped) {
            return (offset, units);
        }
        let (mut begin, mut merged) = (offset, units);
        let after = offset + units * UNIT_BYTES;
        // Past the chunk's end nothing has reached: a zero tag.
        if let Some(next) = self.chunk(chunk).free_units(after) {
            self.unlink(address(chunk, after), next);
            merged += next;
        }
        if let Some((before, false)) = self.chunk(chunk).units_before(offset) {
            begin -= before * UNIT_BYTES;
            self.unlink(address(chunk, begin), before);
            merged += before;
            // Inside the merged block now: no second free reads it as live.
            if cfg!(not(inf_canary_heap_merge_keeps_tag)) {
                self.chunk_mut(chunk).put_tag(offset, 0);
            }
        }
        (begin, merged)
    }
}

impl KeyHeap {
    /// Whether the list heads are owned: a heap without them holds no chunk.
    pub(super) fn has_heads(&self) -> bool {
        self.heads.is_some()
    }

    /// Owns `need` largest blocks, and the heads before them; `Ok` is the
    /// chunk count it started from. A refusal leaves the heap as it was, its
    /// table included, and returns the heads when this call took them.
    pub(super) fn acquire(&mut self, need: u32) -> Result<u32, OrderedMapError> {
        let snapshot = self.chunks.chunks();
        let short = self.chunks_short(need)?;
        #[cfg(not(inf_canary_heap_heads_late))]
        let took_heads = need > 0 && self.take_heads()?;
        #[cfg(inf_canary_heap_heads_late)]
        let took_heads = false;
        if let Err(refused) = self.grow(short) {
            if took_heads {
                self.heads = None;
            }
            return Err(refused);
        }
        Ok(snapshot)
    }

    /// A bracket's close: of the chunks taken since `snapshot` that are
    /// spares at the heap's end, all but `keep` go back.
    pub(super) fn settle(&mut self, snapshot: u32, keep: u32) {
        for _ in keep..self.taken_spares(snapshot) {
            self.pop_spare();
        }
    }

    /// The chunks taken since `snapshot` that are spares at the heap's end.
    pub(super) fn taken_spares(&self, snapshot: u32) -> u32 {
        let taken = (snapshot..self.chunks.chunks()).rev();
        // In range: a heap names at most 2^12 chunks.
        taken.take_while(|chunk| self.is_spare(*chunk)).count() as u32
    }

    /// A reservation's close (ADR-0227 D5's release): of the spares taken
    /// since `snapshot`, one stays when the heap could not otherwise serve
    /// `want` largest blocks, the next one-entry need; the rest go back.
    /// `want` 0 keeps none, and `heads` gives back the heads the reservation
    /// took, which no chunk needs once its chunks are gone.
    pub(super) fn close(&mut self, snapshot: u32, want: u32, heads: bool) {
        let taken = self.taken_spares(snapshot);
        let geometry = self.geometry();
        let end = self.chunks.chunks();
        let regions = (end - taken..end)
            .map(|chunk| geometry.regions(u64::from(geometry.chunk_bytes(chunk))))
            .sum::<u32>();
        let without = lowered(self.owned_blocks(), regions);
        let keep = u32::from(taken > 0 && without < want);
        #[cfg(inf_canary_reserve_kept)]
        let keep = taken;
        self.settle(snapshot, keep);
        if heads && self.chunks.chunks() == 0 {
            debug_assert_eq!(self.live, 0, "a heap with no chunk holds no block");
            self.heads = None;
        }
    }
}

impl KeyHeap {
    /// Chunks the heap holds.
    pub(super) fn chunks(&self) -> u32 {
        self.chunks.chunks()
    }

    /// Owned-only draws that found nothing owned.
    pub(super) fn shorts(&self) -> u64 {
        self.shorts
    }

    /// Bytes of the free blocks and the spares.
    pub(super) fn free_bytes(&self) -> u64 {
        let live = self.live_units * u64::from(UNIT_BYTES);
        self.geometry().capacity(self.chunks.chunks()).saturating_sub(live)
    }

    /// Bytes of the spares under a live chunk, which a trim cannot free
    /// before that chunk drains. Read from the spare map, at most
    /// `SPARE_WORDS` words of it and no chunk: `INFO`'s rate, a tree.
    pub(super) fn pinned_bytes(&self) -> u64 {
        let Some(heads) = &self.heads else { return 0 };
        let (spares, geometry) = (&heads[0].spares, self.geometry());
        // Chunks of `word` below `end`, as bits.
        let below = |word: u32, end: u32| match end.saturating_sub(word * 64) {
            64.. => u64::MAX,
            bits => (1 << bits) - 1,
        };
        // A spare at or past the frontier is under no live chunk.
        let top = (0..self.used.div_ceil(64)).rev().find_map(|word| {
            let live = !spares[word as usize] & below(word, self.used);
            live.checked_ilog2().map(|bit| word * 64 + bit)
        });
        let top = top.unwrap_or(0);
        let words = (0..top.div_ceil(64)).map(|word| {
            let pinned = spares[word as usize] & below(word, top);
            let (least, most) = (geometry.chunk_bytes(word * 64), word * 64 + 63);
            if least == geometry.chunk_bytes(most) {
                return u64::from(pinned.count_ones()) * u64::from(least);
            }
            let bits = (0..64).filter(|bit| pinned & (1 << bit) != 0);
            bits.map(|bit| u64::from(geometry.chunk_bytes(word * 64 + bit))).sum()
        });
        words.sum()
    }

    /// Empties the heap in O(1): under a new stamp every chunk is a spare
    /// nothing touched.
    pub(super) fn truncate(&mut self, stamp: InstanceStamp) {
        let stamp = stamp.into_id();
        debug_assert_ne!(stamp, self.stamp, "a truncate takes a new stamp");
        self.stamp = stamp;
        self.used = 0;
        self.spares_below = 0;
        self.spare_words = 0;
        self.mask = 0;
        self.live = 0;
        self.held_bytes = 0;
        self.live_units = 0;
        let geometry = self.geometry();
        self.regions = geometry.regions(geometry.capacity(self.chunks.chunks()));
        if let Some(heads) = &mut self.heads {
            heads[0] = Heads::EMPTY;
        }
    }

    /// Whether a trim step can free something: the last chunk is a spare
    /// beyond `keep`. A spare under a live last chunk is pinned, and reused
    /// first.
    pub(super) fn trim_marked(&self, keep: u32) -> bool {
        let last = self.chunks.chunks().checked_sub(1);
        let drains = last.is_some_and(|last| self.is_spare(last));
        (drains || cfg!(inf_canary_heap_mark_counts_pinned)) && self.spares() > keep
    }

    /// Frees spares from the end, down to `keep` in all, while `budget`
    /// covers a chunk and the table it leaves too large. Answers the
    /// allocations freed.
    pub(super) fn trim_step(&mut self, budget: u32, keep: u32) -> u32 {
        let mut freed = 0;
        while self.spares() > keep && self.is_spare(self.chunks.chunks() - 1) {
            if 1 + u32::from(self.chunks.cuts_at_pop()) > budget - freed {
                break;
            }
            self.pop_spare();
            freed += 1 + self.chunks.cut();
        }
        debug_assert!(freed <= budget);
        freed
    }
}

/// What a walk of the heap found wrong, and where: an address, or a chunk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Unsound {
    /// No whole block starts here, or its two tags differ.
    Block(u32),
    /// Two free blocks touch here.
    Touching(u32),
    /// A free block its list does not hold, or a list that holds another.
    Listed(u32),
    /// A chunk counts other blocks than it holds, or is active with none.
    Live(u32),
    /// The counts are not what the walk read.
    Counted(Walked),
}

/// What a walk read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Walked {
    owned: u32,
    spares: u32,
    pub(super) live: u32,
    live_units: u64,
    free: u32,
}

impl KeyHeap {
    /// Whether the block at `addr` is live and one a suffix of `len` bytes
    /// takes.
    pub(super) fn holds(&self, addr: u32, len: usize) -> bool {
        self.held_units(addr, len).is_some()
    }

    /// Whether the live blocks are `blocks`, for suffixes of `suffix_bytes`.
    pub(super) fn accounts_for(&self, blocks: u32, suffix_bytes: u64) -> bool {
        let tag_bytes = u64::from(blocks) * u64::from(2 * TAG_BYTES);
        self.live == blocks && self.held_bytes == suffix_bytes + tag_bytes
    }

    /// Reads every active chunk by its tags and every list: each byte is in
    /// one block, no two free blocks touch, the lists hold the free blocks
    /// and no other, and the counts are what is there. O(blocks), allocates
    /// nothing.
    pub(super) fn walk(&self) -> Result<Walked, Unsound> {
        let geometry = self.geometry();
        let mut read = Walked::default();
        let (mut pinned_bytes, mut spares_since_live) = (0, 0);
        for chunk in 0..self.chunks.chunks() {
            let bytes = u64::from(geometry.chunk_bytes(chunk));
            if self.is_spare(chunk) {
                read.spares += 1;
                read.owned += geometry.regions(bytes);
                spares_since_live += bytes;
            } else {
                pinned_bytes += core::mem::take(&mut spares_since_live);
                self.walk_chunk(chunk, &mut read)?;
            }
        }
        self.walk_lists(read.free)?;
        let counted = (self.regions, self.spares(), self.live, self.live_units);
        if (read.owned, read.spares, read.live, read.live_units) != counted
            || pinned_bytes != self.pinned_bytes()
        {
            return Err(Unsound::Counted(read));
        }
        Ok(read)
    }

    fn walk_chunk(&self, chunk: u32, read: &mut Walked) -> Result<(), Unsound> {
        let (held, bytes) = (self.chunk(chunk), self.geometry().chunk_bytes(chunk));
        let (mut at, mut live, mut after_free) = (0, 0, false);
        while at < bytes {
            let addr = address(chunk, at);
            let block = held.live_units(at).or_else(|| held.free_units(at));
            let is_live = held.tag(at) & LIVE != 0;
            let Some(units) =
                block.filter(|units| (BLOCK_UNITS_MIN..=(bytes - at) / UNIT_BYTES).contains(units))
            else {
                return Err(Unsound::Block(addr));
            };
            let end = at + units * UNIT_BYTES;
            // The one block with no last tag is the chunk's last, free.
            let closed = match end as usize <= held.bytes.len() {
                true => held.units_before(end) == Some((units, is_live)),
                false => !is_live && end == bytes,
            };
            if !closed {
                return Err(Unsound::Block(addr));
            }
            if is_live {
                live += 1;
                read.live_units += u64::from(units);
            } else {
                read.free += 1;
                read.owned += self.geometry().regions(u64::from(units * UNIT_BYTES));
                if after_free {
                    return Err(Unsound::Touching(addr));
                }
                if !self.is_listed(addr, units) {
                    return Err(Unsound::Listed(addr));
                }
            }
            (at, after_free) = (end, !is_live);
        }
        read.live += live;
        if live == 0 || live != held.live {
            return Err(Unsound::Live(chunk));
        }
        Ok(())
    }

    fn link(&self, addr: u32, link_at: u32) -> u32 {
        let (chunk, offset) = locate(addr);
        self.chunks.get(chunk).map_or(NONE, |held| held.word(offset + link_at))
    }

    /// Whether the list of `units` reaches the free block at `addr`, from
    /// its neighbours on it.
    fn is_listed(&self, addr: u32, units: u32) -> bool {
        let Some(heads) = &self.heads else { return false };
        let list = self.geometry().list_of(units);
        let (prev, next) = (self.link(addr, PREV_AT), self.link(addr, NEXT_AT));
        let before = if prev == NONE { heads[0].lists[list] } else { self.link(prev, NEXT_AT) };
        before == addr && (next == NONE || self.link(next, PREV_AT) == addr)
    }

    /// The lists hold `free` blocks in all, and the mask names those that
    /// hold one.
    fn walk_lists(&self, free: u32) -> Result<(), Unsound> {
        let Some(heads) = &self.heads else { return Ok(()) };
        let mut listed = 0;
        for (list, &head) in heads[0].lists.iter().enumerate() {
            if (self.mask & (1 << list) != 0) != (head != NONE) {
                return Err(Unsound::Listed(head));
            }
            let mut at = head;
            while at != NONE {
                listed += 1;
                if listed > free {
                    return Err(Unsound::Listed(at));
                }
                at = self.link(at, NEXT_AT);
            }
        }
        if listed == free { Ok(()) } else { Err(Unsound::Listed(NONE)) }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use inf_foundation::fault::{self, FaultSpec};

    use super::*;
    use crate::instance::InstanceIssuer;
    use crate::instance::tests::stamp;
    use crate::limits::POOL_SPARE_CHUNKS_KEEP;
    use crate::ordered::tests::ALLOC;

    /// Blocks of 2 to 4 units in two chunks of 8.
    const TINY: Geometry = Geometry {
        block_units_max: 4,
        chunk_bytes_min: 64,
        chunk_bytes_max: 64,
        chunks_a_size: 1,
        chunks_max: 2,
    };
    /// Chunks of 8, 16 and 16 units.
    const SMALL: Geometry = Geometry { chunk_bytes_max: 128, chunks_max: 3, ..TINY };
    /// Chunks of 8 units, as many as an address names.
    const MANY: Geometry = Geometry { chunks_max: 4096, ..TINY };

    /// The oracle: the heap's state machine over maps and sets, with no tag
    /// and no link. Its table is the table's own oracle. It shares the
    /// geometry's numbers with the heap, no code.
    mod model {
        use std::collections::BTreeMap;

        use super::Geometry;
        use super::table_model::Table;

        #[derive(Clone, Copy, PartialEq, Eq, Debug)]
        pub enum Refusal {
            HeapFull,
            NoMemory,
            Short,
        }

        /// The allocator as one operation sees it.
        pub struct Faults {
            pub calls: u64,
            pub fail_at: Option<u64>,
        }

        impl Faults {
            fn try_alloc(&mut self) -> Result<(), Refusal> {
                self.calls += 1;
                if self.fail_at == Some(self.calls) { Err(Refusal::NoMemory) } else { Ok(()) }
            }
        }

        /// What the operations reached.
        #[derive(Clone, PartialEq, Eq, Debug, Default)]
        pub struct Hits {
            pub split: u64,
            pub whole: u64,
            pub merged_next: u64,
            pub merged_before: u64,
            pub emptied: u64,
            pub reused_spare: u64,
        }

        /// A block's first unit, its units, and whether it is live.
        type Blocks = BTreeMap<u32, (u32, bool)>;

        #[derive(Clone, PartialEq, Eq, Debug)]
        pub struct Heap {
            pub geo: Geometry,
            /// A spare holds no blocks.
            pub chunks: Vec<Option<Blocks>>,
            pub table: Table,
            /// Free addresses a size, the last one first served.
            pub lists: BTreeMap<u32, Vec<u32>>,
            pub heads: bool,
            pub hits: Hits,
        }

        impl Heap {
            pub fn new(geo: Geometry) -> Heap {
                let (chunks, lists) = (Vec::new(), BTreeMap::new());
                let (table, hits) = (Table::default(), Hits::default());
                Heap { geo, chunks, table, lists, heads: false, hits }
            }

            pub fn block(len: usize) -> u32 {
                let units = (len as u32 + 4).div_ceil(8);
                if units < 2 { 2 } else { units }
            }

            pub fn chunk_units(&self, chunk: u32) -> u32 {
                let mut bytes = self.geo.chunk_bytes_min;
                for before in 1..=chunk {
                    if before.is_multiple_of(self.geo.chunks_a_size) {
                        bytes = (bytes * 2).min(self.geo.chunk_bytes_max);
                    }
                }
                bytes / 8
            }

            fn list_of(&self, units: u32) -> u32 {
                units.min(self.geo.block_units_max + 1)
            }

            pub fn spares(&self) -> u32 {
                self.chunks.iter().filter(|blocks| blocks.is_none()).count() as u32
            }

            pub fn owned(&self) -> u32 {
                let max = self.geo.block_units_max;
                let each = |(chunk, blocks): (usize, &Option<Blocks>)| match blocks {
                    None => self.chunk_units(chunk as u32) / max,
                    Some(blocks) => {
                        blocks.values().filter(|block| !block.1).map(|block| block.0 / max).sum()
                    }
                };
                self.chunks.iter().enumerate().map(each).sum()
            }

            pub fn live(&self) -> u32 {
                let blocks = self.chunks.iter().flatten().flat_map(BTreeMap::values);
                blocks.filter(|block| block.1).count() as u32
            }

            pub fn memory_bytes(&self) -> u64 {
                let count = self.chunks.len() as u32;
                let chunks: u64 = (0..count).map(|at| u64::from(self.chunk_units(at)) * 8).sum();
                chunks + 40 * u64::from(self.table.room) + if self.heads { 1_024 } else { 0 }
            }

            /// Every chunk that `need` largest blocks lack, or none past what
            /// an address names.
            fn short(&self, need: u32) -> Result<u32, Refusal> {
                let (held, mut count) = (self.chunks.len() as u32, 0);
                let regions = |chunk| self.chunk_units(chunk) / self.geo.block_units_max;
                while self.owned() + (held..held + count).map(regions).sum::<u32>() < need {
                    if held + count == self.geo.chunks_max {
                        return Err(Refusal::HeapFull);
                    }
                    count += 1;
                }
                Ok(count)
            }

            fn grow(&mut self, count: u32, faults: &mut Faults) -> Result<(), Refusal> {
                // Past the calls made, or one of them had been refused.
                let fail_at = faults.fail_at.map(|at| at - faults.calls);
                faults.calls += self.table.grow(count, fail_at).map_err(|_| Refusal::NoMemory)?;
                self.chunks.resize(self.table.chunks as usize, None);
                Ok(())
            }

            fn take_heads(&mut self, faults: &mut Faults) -> Result<bool, Refusal> {
                if self.heads {
                    return Ok(false);
                }
                faults.try_alloc()?;
                self.heads = true;
                Ok(true)
            }

            fn pick(&self, block: u32) -> Option<u32> {
                if self.lists.contains_key(&block) {
                    return Some(block);
                }
                let max = self.geo.block_units_max;
                let splits = self.lists.range((block + 2).min(max + 1)..).next();
                let over = self.lists.get_key_value(&(block + 1));
                splits.or(over).map(|(list, _)| *list)
            }

            fn list(&mut self, chunk: u32, unit: u32, units: u32) {
                let list = self.list_of(units);
                self.lists.entry(list).or_default().push((chunk << 20) | (unit * 8));
            }

            fn unlist(&mut self, chunk: u32, unit: u32, units: u32) {
                let list = self.list_of(units);
                let held = self.lists.get_mut(&list).expect("a free block is listed");
                let addr = (chunk << 20) | (unit * 8);
                held.remove(held.iter().position(|at| *at == addr).expect("on its list"));
                if held.is_empty() {
                    self.lists.remove(&list);
                }
            }

            pub fn alloc(
                &mut self,
                len: usize,
                growing: bool,
                faults: &mut Faults,
            ) -> Result<u32, Refusal> {
                let block = Heap::block(len);
                if growing {
                    self.take_heads(faults)?;
                }
                loop {
                    if let Some(list) = self.pick(block) {
                        return Ok(self.take(list, block));
                    }
                    if let Some(spare) = self.chunks.iter().position(Option::is_none) {
                        self.hits.reused_spare +=
                            u64::from(self.chunks[spare + 1..].iter().any(Option::is_some));
                        let units = self.chunk_units(spare as u32);
                        self.chunks[spare] = Some(BTreeMap::from([(0, (units, false))]));
                        self.list(spare as u32, 0, units);
                        continue;
                    }
                    if !growing {
                        return Err(Refusal::Short);
                    }
                    self.grow(self.short(1)?, faults)?;
                }
            }

            fn take(&mut self, list: u32, block: u32) -> u32 {
                let addr = *self.lists[&list].last().expect("a list that is held has one");
                let (chunk, unit) = (addr >> 20, (addr & 0xF_FFFF) / 8);
                let blocks = self.chunks[chunk as usize].as_mut().expect("an active chunk");
                let units = blocks[&unit].0;
                let rest = units - block;
                let taken = if rest >= 2 { block } else { units };
                blocks.insert(unit, (taken, true));
                if rest >= 2 {
                    blocks.insert(unit + block, (rest, false));
                }
                self.unlist(chunk, unit, units);
                self.hits.whole += u64::from(rest == 1);
                if rest >= 2 {
                    self.hits.split += 1;
                    self.list(chunk, unit + block, rest);
                }
                addr
            }

            /// `false`: no live block of that length is there.
            pub fn free(&mut self, addr: u32, len: usize) -> bool {
                let (chunk, unit) = (addr >> 20, (addr & 0xF_FFFF) / 8);
                let block = Heap::block(len);
                let Some(Some(blocks)) = self.chunks.get_mut(chunk as usize) else { return false };
                let Some(&(units, true)) = blocks.get(&unit) else { return false };
                if units != block && units != block + 1 {
                    return false;
                }
                blocks.remove(&unit);
                let (mut begin, mut merged) = (unit, units);
                let next = blocks.get(&(unit + units)).copied();
                let before = blocks.range(..unit).next_back().map(|(at, block)| (*at, *block));
                if let Some((next, false)) = next {
                    blocks.remove(&(unit + units));
                    merged += next;
                }
                if let Some((at, (before, false))) = before {
                    blocks.remove(&at);
                    (begin, merged) = (at, merged + before);
                }
                let emptied = blocks.is_empty();
                if let Some((next, false)) = next {
                    self.hits.merged_next += 1;
                    self.unlist(chunk, unit + units, next);
                }
                if let Some((at, (before, false))) = before {
                    self.hits.merged_before += 1;
                    self.unlist(chunk, at, before);
                }
                if emptied {
                    self.hits.emptied += 1;
                    self.chunks[chunk as usize] = None;
                } else {
                    let blocks = self.chunks[chunk as usize].as_mut().expect("an active chunk");
                    blocks.insert(begin, (merged, false));
                    self.list(chunk, begin, merged);
                }
                true
            }

            pub fn acquire(&mut self, need: u32, faults: &mut Faults) -> Result<u32, Refusal> {
                let before = self.clone();
                let short = self.short(need)?;
                let mut owned = || {
                    if need > 0 {
                        self.take_heads(faults)?;
                    }
                    self.grow(short, faults)
                };
                if let Err(refusal) = owned() {
                    *self = before;
                    return Err(refusal);
                }
                Ok(before.chunks.len() as u32)
            }

            /// Chunks go and the table's room stays.
            pub fn settle(&mut self, snapshot: u32, keep: u32) {
                let taken = &self.chunks[(snapshot as usize).min(self.chunks.len())..];
                let spares = taken.iter().rev().take_while(|blocks| blocks.is_none()).count();
                self.table.chunks -= (spares as u32).saturating_sub(keep);
                self.chunks.truncate(self.table.chunks as usize);
            }

            pub fn truncate(&mut self) {
                self.chunks.fill(None);
                self.lists.clear();
            }

            pub fn marked(&self, keep: u32) -> bool {
                self.chunks.last().is_some_and(Option::is_none) && self.spares() > keep
            }

            /// `refused`: no smaller table is had.
            pub fn trim_step(&mut self, budget: u32, keep: u32, refused: bool) -> u32 {
                let mut freed = 0;
                while self.marked(keep)
                    && let Some(cost) = self.table.trim(budget - freed, refused)
                {
                    freed += cost;
                    self.chunks.pop();
                }
                freed
            }
        }
    }

    use crate::ordered::table::tests::model as table_model;
    use model::Refusal;

    fn refusal(error: OrderedMapError) -> Refusal {
        match error {
            OrderedMapError::HeapFull => Refusal::HeapFull,
            OrderedMapError::NoMemory => Refusal::NoMemory,
            OrderedMapError::NodeLimit => panic!("a heap has no nodes"),
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum Op {
        Alloc {
            len: usize,
            fail_at: Option<u64>,
        },
        Owned {
            len: usize,
        },
        Free(u32),
        /// The last freed block again.
        Again,
        /// A live block, at a length that is not its request's.
        Wrong(u32, usize),
        Acquire {
            need: u32,
            fail_at: Option<u64>,
        },
        End {
            keep: u32,
        },
        Truncate,
        Trim {
            budget: u32,
            keep: u32,
            refused: bool,
        },
    }

    /// What the walks reached; a count that reads zero is vacuous.
    #[derive(Default, Debug)]
    struct Reached {
        /// Chunks the frontier entered, at most.
        entered: u32,
        refused: u64,
        full: u64,
        owned: u64,
        again: u64,
        wrong: u64,
        settled: u64,
        trimmed: u64,
        pinned: u64,
        cut: u64,
        cut_refused: u64,
        truncated: u64,
        moved: u64,
        room_kept: u64,
    }

    /// The heap beside the model, every answer compared, its own walk after
    /// each operation, and the allocator's account of what it holds.
    struct Pair {
        heap: KeyHeap,
        model: model::Heap,
        live: BTreeMap<u32, (usize, u64)>,
        drawn: u64,
        issuer: InstanceIssuer,
        last_freed: Option<(u32, usize)>,
        held_bytes: i64,
        bracket: Option<(u32, u32)>,
        reached: Reached,
    }

    /// The bytes of the `nth` suffix drawn; every fourth reads as live tags.
    fn bytes(nth: u64, len: usize) -> Vec<u8> {
        let byte = |at: usize| match nth % 4 {
            0 => [0x02, 0x80][at % 2],
            _ => (nth as usize * 31 + at * 7) as u8,
        };
        (0..len).map(byte).collect()
    }

    impl Pair {
        fn new(geometry: Geometry) -> Pair {
            let mut issuer = InstanceIssuer::new();
            let mut heap = KeyHeap::new(issuer.mint());
            heap.geometry = geometry;
            Pair {
                heap,
                model: model::Heap::new(geometry),
                live: BTreeMap::new(),
                drawn: 0,
                issuer,
                last_freed: None,
                held_bytes: 0,
                bracket: None,
                reached: Reached::default(),
            }
        }

        /// Runs `op` on the heap with the `fail_at`-th `try` refused.
        /// Answers with it how many allocator calls it made.
        fn on_heap<R>(
            &mut self,
            fail_at: Option<u64>,
            op: impl FnOnce(&mut KeyHeap) -> R,
        ) -> (R, u64) {
            if let Some(nth) = fail_at {
                fault::arm(crate::fault::IDX_BACKING_REFUSE, FaultSpec::Nth(nth));
            }
            let (calls, bytes, freed) =
                (ALLOC.thread_allocations(), ALLOC.thread_bytes(), ALLOC.thread_freed_bytes());
            let answer = op(&mut self.heap);
            let calls = ALLOC.thread_allocations() - calls;
            let took = (ALLOC.thread_bytes() - bytes) as i64;
            let gave = (ALLOC.thread_freed_bytes() - freed) as i64;
            self.held_bytes += took - gave;
            if fail_at.is_some() {
                fault::disarm(crate::fault::IDX_BACKING_REFUSE);
            }
            (answer, calls)
        }

        fn issued(&mut self, addr: u32, len: usize) {
            let was = self.live.insert(addr, (len, self.drawn));
            assert!(was.is_none(), "address {addr:#x} issued while live");
            if self.last_freed.is_some_and(|(freed, _)| freed == addr) {
                self.last_freed = None;
            }
        }

        fn draw(&mut self, len: usize) -> u32 {
            let held: Vec<u32> = self.live.keys().copied().collect();
            self.apply(Op::Alloc { len, fail_at: None });
            let mut issued = self.live.keys().filter(|addr| !held.contains(addr));
            *issued.next().expect("a draw no refusal was armed for")
        }

        fn free(&mut self, addr: u32) {
            self.apply(Op::Free(addr));
        }

        fn refused(&mut self, refusal: Refusal, before: u64) {
            match refusal {
                Refusal::HeapFull => self.reached.full += 1,
                Refusal::NoMemory | Refusal::Short => self.reached.refused += 1,
            }
            // Of a refused growth only the heads may stay.
            let kept = self.heap.reserved_bytes() - before;
            assert!(kept == 0 || kept == 1_024, "a refused draw kept {kept} B");
        }

        fn apply(&mut self, op: Op) {
            let table = self.model.table;
            match op {
                Op::Alloc { len, fail_at } => {
                    self.drawn += 1;
                    let (suffix, before) = (bytes(self.drawn, len), self.heap.reserved_bytes());
                    let (got, _) = self.on_heap(fail_at, |heap| heap.alloc(&suffix));
                    let mut faults = model::Faults { calls: 0, fail_at };
                    let want = self.model.alloc(len, true, &mut faults);
                    assert_eq!(got.map_err(refusal), want, "{op:?}");
                    match want {
                        Ok(addr) => self.issued(addr, len),
                        Err(refusal) => self.refused(refusal, before),
                    }
                }
                Op::Owned { len } => {
                    self.drawn += 1;
                    let suffix = bytes(self.drawn, len);
                    let (got, calls) = self.on_heap(None, |heap| heap.alloc_owned(&suffix));
                    assert_eq!(calls, 0, "an owned draw called the allocator");
                    let mut faults = model::Faults { calls: 0, fail_at: None };
                    let want = self.model.alloc(len, false, &mut faults);
                    assert_eq!(got.map_err(|Short| Refusal::Short), want, "{op:?}");
                    if let Some((_, owed)) = &mut self.bracket {
                        assert!(want.is_ok() || *owed == 0, "an owed block was refused");
                        *owed = owed.saturating_sub(1);
                    }
                    if let Ok(addr) = want {
                        self.reached.owned += 1;
                        self.issued(addr, len);
                    }
                }
                Op::Free(addr) => {
                    let (len, _) = self.live.remove(&addr).expect("a live block");
                    let (got, calls) = self.on_heap(None, |heap| heap.release(addr, len));
                    assert_eq!(calls, 0, "a free called the allocator");
                    assert_eq!(got, Ok(()), "{op:?}");
                    assert!(self.model.free(addr, len));
                    self.last_freed = Some((addr, len));
                }
                Op::Again => {
                    let Some((addr, len)) = self.last_freed else { return };
                    self.reached.again += 1;
                    let (got, _) = self.on_heap(None, |heap| heap.release(addr, len));
                    assert_eq!(got, Err(NotLive), "block {addr:#x} was freed twice");
                }
                Op::Wrong(addr, len) => {
                    self.reached.wrong += 1;
                    let (got, _) = self.on_heap(None, |heap| heap.release(addr, len));
                    assert_eq!(got, Err(NotLive), "a block was freed at another length");
                }
                Op::Acquire { need, fail_at } => {
                    let before = self.model.clone();
                    let (got, _) = self.on_heap(fail_at, |heap| heap.acquire(need));
                    let mut faults = model::Faults { calls: 0, fail_at };
                    let want = self.model.acquire(need, &mut faults);
                    assert_eq!(got.map_err(refusal), want, "{op:?}");
                    match want {
                        Ok(snapshot) => self.bracket = Some((snapshot, self.model.owned())),
                        Err(_) => {
                            self.reached.refused += 1;
                            assert_eq!(self.model, before, "a refused acquire");
                        }
                    }
                }
                Op::End { keep } => {
                    if let Some((snapshot, _)) = self.bracket.take() {
                        let ((), _) = self.on_heap(None, |heap| heap.settle(snapshot, keep));
                        self.model.settle(snapshot, keep);
                        let left = self.model.table;
                        self.reached.settled += u64::from(left.chunks < table.chunks);
                        self.reached.room_kept += u64::from(left.room > 2 * left.chunks.max(4));
                    }
                }
                Op::Truncate => {
                    let stamp = self.issuer.mint();
                    let ((), calls) = self.on_heap(None, |heap| heap.truncate(stamp));
                    assert_eq!(calls, 0, "a truncate called the allocator");
                    self.model.truncate();
                    self.live.clear();
                    self.last_freed = None;
                    self.reached.truncated += 1;
                }
                Op::Trim { budget, keep, refused } => self.trim(budget, keep, refused),
            }
            self.reached.moved += u64::from(table.chunks > 0 && self.model.table.room > table.room);
            self.check(op);
        }

        fn trim(&mut self, budget: u32, keep: u32, refused: bool) {
            let (marked, spares) = (self.heap.trim_marked(keep), self.model.spares());
            assert_eq!(marked, self.model.marked(keep), "marked with a live last chunk");
            let table = self.model.table;
            let covered = marked && table.clone().trim(budget, refused).is_some();
            let step = |heap: &mut KeyHeap| heap.trim_step(budget, keep);
            // Every smaller table refused, or none.
            let (freed, _) = if refused {
                fault::arm(crate::fault::IDX_BACKING_REFUSE, FaultSpec::Always);
                let answer = self.on_heap(None, step);
                fault::disarm(crate::fault::IDX_BACKING_REFUSE);
                answer
            } else {
                self.on_heap(None, step)
            };
            assert!(freed <= budget, "freed {freed} on a budget of {budget}");
            let want = self.model.trim_step(budget, keep, refused);
            assert_eq!(freed, want, "a trim of {budget}, {keep}");
            assert_eq!(freed > 0, covered, "a mark, and what a step frees");
            let left = self.model.table;
            let popped = table.chunks - left.chunks;
            self.reached.trimmed += u64::from(popped > 0);
            self.reached.cut += u64::from(freed > popped);
            let over = left.chunks > 0 && left.room > 4 * left.chunks;
            self.reached.cut_refused += u64::from(refused && popped > 0 && over);
            self.reached.pinned += u64::from(!marked && spares > keep);
        }

        fn check(&mut self, op: Op) {
            let (heap, model) = (&self.heap, &self.model);
            assert_eq!(heap.chunks.chunks(), model.chunks.len() as u32, "chunks after {op:?}");
            assert_eq!(heap.spares(), model.spares(), "spares after {op:?}");
            assert_eq!(heap.owned_blocks(), model.owned(), "owned blocks after {op:?}");
            assert_eq!(heap.reserved_bytes(), model.memory_bytes(), "memory after {op:?}");
            let held = i64::try_from(heap.reserved_bytes()).expect("test sizes");
            assert_eq!(held, self.held_bytes, "the allocator's account after {op:?}");
            let walked = heap.walk().unwrap_or_else(|found| panic!("{found:?} after {op:?}"));
            assert_eq!(walked.live as usize, self.live.len(), "live blocks after {op:?}");
            assert_eq!(model.live() as usize, self.live.len());
        }

        fn check_bytes(&self) {
            for (&addr, &(len, nth)) in &self.live {
                assert_eq!(self.heap.get(addr, len), bytes(nth, len), "block {addr:#x}");
            }
        }

        fn units(&self, addr: u32) -> u32 {
            let (chunk, offset) = locate(addr);
            self.heap.chunk(chunk).live_units(offset).expect("a live block")
        }

        /// A length whose block is neither this block's nor one unit under.
        fn wrong_length(&self, addr: u32) -> usize {
            let units = self.units(addr);
            let max = self.heap.geometry.block_units_max;
            let other = if units < max { units + 1 } else { units.saturating_sub(2).max(2) };
            (other * UNIT_BYTES - 2 * TAG_BYTES) as usize
        }
    }

    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n
        }

        fn shuffle<T>(&mut self, items: &mut [T]) {
            for at in (1..items.len()).rev() {
                items.swap(at, self.below(at as u64 + 1) as usize);
            }
        }
    }

    /// The operations the model's walks offer in a state, one drawn. A
    /// bracket is open between an acquire and its end.
    fn offered(pair: &Pair, rng: &mut Rng) -> Op {
        let geometry = pair.heap.geometry;
        let longest = u64::from(geometry.block_units_max * UNIT_BYTES - 2 * TAG_BYTES).min(1_016);
        let len = match rng.below(4) {
            0 => 1 + rng.below(longest.min(20)),
            // The edges of a block's size: full, and one byte over.
            1 => (4 + 8 * rng.below(longest / 8) + rng.below(2)).min(longest),
            _ => 1 + rng.below(longest),
        } as usize;
        let fail_at = [None, None, Some(1), Some(2), Some(3)][rng.below(5) as usize];
        if let Some(addr) = pair.live.keys().nth(rng.below(pair.live.len() as u64 + 1) as usize) {
            match rng.below(20) {
                0..=7 => return Op::Free(*addr),
                8 => return Op::Wrong(*addr, pair.wrong_length(*addr)),
                _ => {}
            }
        }
        // A live block over the freed one may hold a key that reads as a tag.
        let covered = pair.last_freed.is_some_and(|(addr, _)| {
            let under = pair.live.range(..addr).next_back();
            under.is_some_and(|(at, (len, _))| at + (block_units(*len) + 1) * UNIT_BYTES > addr)
        });
        if !covered && pair.last_freed.is_some() && rng.below(8) == 0 {
            return Op::Again;
        }
        if let Some((_, owed)) = pair.bracket {
            return match rng.below(4) {
                1..=3 if owed > 0 => Op::Owned { len },
                0 => Op::End { keep: POOL_SPARE_CHUNKS_KEEP },
                _ => Op::End { keep: 0 },
            };
        }
        let regions = u64::from(geometry.chunk_bytes_min / (geometry.block_units_max * UNIT_BYTES));
        match rng.below(16) {
            0..=8 => Op::Alloc { len, fail_at },
            9..=11 => {
                let need = [0, regions, 2 * regions + 1][rng.below(3) as usize] as u32;
                Op::Acquire { need, fail_at }
            }
            12 => Op::Owned { len },
            13 if rng.below(8) == 0 => Op::Truncate,
            _ => Op::Trim {
                budget: [0, 1, 2, 5, 16][rng.below(5) as usize],
                keep: rng.below(2) as u32,
                refused: rng.below(4) == 0,
            },
        }
    }

    /// Seeded walks, every answer the model's. Each reach of the shape must
    /// be above zero.
    fn walks(geometry: Geometry, walks: u64, steps: u32, filled: u32) -> (Reached, model::Hits) {
        let (mut total, mut hits) = (Reached::default(), model::Hits::default());
        for walk in 1..=walks {
            let mut rng = Rng(0x9E37_79B9_7F4A_7C15 ^ walk.wrapping_mul(0xD1B5_4A32_D192_ED03));
            let mut pair = Pair::new(geometry);
            // Every other walk starts past the first chunk size: the ops
            // below free as often as they draw.
            for _ in 0..filled * (walk as u32 % 2) {
                let len = (geometry.block_units_max * UNIT_BYTES - 2 * TAG_BYTES) as usize;
                pair.apply(Op::Alloc { len, fail_at: None });
            }
            for step in 0..steps {
                let op = offered(&pair, &mut rng);
                pair.apply(op);
                total.entered = total.entered.max(pair.heap.used);
                if step % 32 == 31 {
                    pair.check_bytes();
                }
            }
            pair.check_bytes();
            let reached = pair.reached;
            total.refused += reached.refused;
            total.full += reached.full;
            total.owned += reached.owned;
            total.again += reached.again;
            total.wrong += reached.wrong;
            total.settled += reached.settled;
            total.trimmed += reached.trimmed;
            total.pinned += reached.pinned;
            total.cut += reached.cut;
            total.cut_refused += reached.cut_refused;
            total.truncated += reached.truncated;
            total.moved += reached.moved;
            total.room_kept += reached.room_kept;
            hits.split += pair.model.hits.split;
            hits.whole += pair.model.hits.whole;
            hits.merged_next += pair.model.hits.merged_next;
            hits.merged_before += pair.model.hits.merged_before;
            hits.emptied += pair.model.hits.emptied;
            hits.reused_spare += pair.model.hits.reused_spare;
        }
        let reach = [
            ("refused", total.refused),
            ("owned draw", total.owned),
            ("second free", total.again),
            ("wrong length", total.wrong),
            ("close", total.settled),
            ("trim", total.trimmed),
            ("truncate", total.truncated),
            ("split", hits.split),
            ("block taken whole", hits.whole),
            ("merge with the next", hits.merged_next),
            ("merge with the one before", hits.merged_before),
            ("chunk emptied", hits.emptied),
        ];
        for (what, count) in reach {
            assert!(count > 0, "VACUOUS: no {what} at {geometry:?}");
        }
        (total, hits)
    }

    #[test]
    fn two_small_chunks_answer_as_the_model_up_to_the_address_space() {
        let (reached, _) = walks(TINY, 256, 384, 0);
        assert!(reached.full > 0, "VACUOUS: the address space was not met");
        assert!(reached.pinned > 0, "VACUOUS: no spare sat under a live last chunk");
    }

    #[test]
    fn chunks_of_two_sizes_answer_as_the_model() {
        let (reached, hits) = walks(SMALL, 256, 384, 0);
        assert!(reached.full > 0, "VACUOUS: the address space was not met");
        assert!(hits.reused_spare > 0, "VACUOUS: no spare under a live chunk was drawn");
        assert!(reached.cut > 0, "VACUOUS: no trim cut the table");
    }

    /// Chunks past a doubling of the table: every other walk starts at sixty.
    #[test]
    fn many_chunks_answer_as_the_model() {
        let (reached, _) = walks(MANY, 64, 512, 120);
        assert_eq!(reached.full, 0);
        assert!(reached.moved > 0, "VACUOUS: no growth moved the headers");
        assert!(reached.cut > 0, "VACUOUS: no trim cut the table");
        assert!(reached.cut_refused > 0, "VACUOUS: no cut was refused");
        assert!(reached.room_kept > 0, "VACUOUS: no bracket's end kept a larger table");
    }

    #[test]
    fn the_shipped_chunks_answer_as_the_model() {
        let (reached, hits) = walks(Geometry::SHIPPED, 32, 512, 40);
        assert_eq!(reached.full, 0);
        let sizes = reached.entered.div_ceil(HEAP_CHUNKS_A_SIZE);
        assert!(sizes > 1, "VACUOUS: {} chunks, all of one size", reached.entered);
        assert!(hits.reused_spare > 0, "VACUOUS: no spare under a live chunk was drawn");
    }

    /// Every sequence of five of the smallest heap's operations.
    #[test]
    fn every_short_sequence_answers_as_the_model() {
        let sequences = 7u32.pow(5);
        for sequence in 0..sequences {
            let (mut pair, mut left) = (Pair::new(TINY), sequence);
            for _ in 0..5 {
                let (op, at) = (left % 7, left / 7);
                left = at;
                match op {
                    0..=2 => {
                        let len = [12, 20, 28][op as usize];
                        pair.apply(Op::Alloc { len, fail_at: None });
                    }
                    3 | 4 => {
                        let mut live = pair.live.keys().copied();
                        let addr = if op == 3 { live.next() } else { live.next_back() };
                        match addr {
                            Some(addr) => pair.free(addr),
                            None => break,
                        }
                    }
                    5 => pair.apply(Op::Trim { budget: 4, keep: 0, refused: false }),
                    _ => pair.apply(Op::Owned { len: 20 }),
                }
            }
        }
    }

    /// The longest suffix a block of `units` holds.
    fn fills(units: u32) -> usize {
        (units * UNIT_BYTES - 2 * TAG_BYTES) as usize
    }

    /// Frees with live neighbours, with one free on either side and with
    /// both, a second free and a wrong length, at every suffix length.
    #[test]
    fn every_suffix_length_answers_as_the_model() {
        let mut pair = Pair::new(Geometry::SHIPPED);
        for len in 1..=ORDERED_KEY_MAX - 8 {
            let [a, b, c, d, last] = [0; 5].map(|_| pair.draw(len));
            // A unit over, and two under: a request one under may hold it.
            pair.apply(Op::Wrong(b, pair.wrong_length(b)));
            if pair.units(b) >= BLOCK_UNITS_MIN + 2 {
                pair.apply(Op::Wrong(b, fills(pair.units(b) - 2)));
            }
            pair.free(b);
            pair.apply(Op::Again);
            pair.free(d);
            pair.free(c);
            pair.apply(Op::Again);
            pair.free(a);
            pair.check_bytes();
            let again = pair.draw(len);
            pair.free(last);
            pair.free(again);
        }
        assert!(pair.reached.wrong > 1_000, "VACUOUS: {} wrong lengths", pair.reached.wrong);
    }

    /// A hole of each size, the one free block of a full heap, filled with
    /// nothing over, with 8 B over and with 16 B over.
    #[test]
    fn a_hole_is_taken_whole_or_split() {
        let one_chunk = Geometry { chunks_max: 1, ..Geometry::SHIPPED };
        for units in BLOCK_UNITS_MIN..=Geometry::SHIPPED.block_units_max {
            let mut pair = Pair::new(one_chunk);
            let hole = pair.draw(fills(units));
            let mut left = HEAP_CHUNK_BYTES_MIN / UNIT_BYTES - units;
            while left > 0 {
                // Never one unit left, which no block is.
                let wall = if left > 129 { 127 } else { left.div_ceil(2).max(left % 2 + 2) };
                let wall = wall.min(left);
                pair.draw(fills(wall));
                left -= wall;
            }
            for over in 0..=2 {
                let block = units.saturating_sub(over).max(BLOCK_UNITS_MIN);
                pair.free(hole);
                assert_eq!(pair.draw(fills(block)), hole, "{units} units, {over} over");
                let rest = units - block;
                let chunk = pair.heap.chunk(0);
                let taken = if rest == 1 { units } else { block };
                assert_eq!(chunk.live_units(hole), Some(taken), "{units} units, {over} over");
                if rest > 1 {
                    assert_eq!(chunk.free_units(hole + block * UNIT_BYTES), Some(rest));
                }
            }
        }
    }

    #[test]
    fn a_draw_is_its_requests_size() {
        let mut heap = KeyHeap::new(stamp());
        let [first, second] = [0; 2].map(|_| heap.alloc(&[1; 12]).expect("no refusal is armed"));
        assert_eq!(second, first + 16, "a draw leaves the rest of the block it was cut from");
    }

    #[test]
    fn a_freed_block_is_poisoned() {
        let mut heap = KeyHeap::new(stamp());
        let addr = heap.alloc(&[1; 100]).expect("a block");
        let kept = heap.alloc(&[2; 100]).expect("a block");
        assert_eq!(heap.release(addr, 100), Ok(()));
        let (chunk, offset) = locate(addr);
        let freed = &heap.chunk(chunk).bytes[HeapChunk::span(offset + TAG_BYTES, 100)];
        assert_eq!(freed[8..], [0x5A; 92], "past its links nothing of the key is left");
        assert_eq!(heap.get(kept, 100), [2; 100]);
    }

    #[test]
    fn freed_neighbours_are_one_block() {
        let mut heap = KeyHeap::new(stamp());
        let [a, b, _wall] = [0; 3].map(|_| heap.alloc(&[1; 12]).expect("no refusal is armed"));
        for addr in [a, b] {
            assert_eq!(heap.release(addr, 12), Ok(()));
        }
        let both = heap.alloc(&[1; 28]).expect("no refusal is armed");
        assert_eq!(both, a, "two freed neighbours serve a request of their sum");
    }

    #[test]
    fn a_second_free_is_refused() {
        let mut heap = KeyHeap::new(stamp());
        let [a, _wall] = [0; 2].map(|_| heap.alloc(&[1; 12]).expect("no refusal is armed"));
        assert_eq!(heap.release(a, 12), Ok(()));
        assert_eq!(heap.release(a, 12), Err(NotLive), "a free block was freed again");
        assert!(heap.walk().is_ok(), "a refused free changes nothing");
    }

    /// Three largest blocks, the first two freed: the second's first tag is
    /// inside the merged block, where a later free would read it.
    #[test]
    fn a_block_that_merged_backward_is_not_freed_again() {
        let mut heap = KeyHeap::new(stamp());
        let len = fills(Geometry::SHIPPED.block_units_max);
        let suffix = vec![1; len];
        let [a, b, _wall] = [0; 3].map(|_| heap.alloc(&suffix).expect("no refusal is armed"));
        for addr in [a, b] {
            assert_eq!(heap.release(addr, len), Ok(()));
        }
        assert_eq!(heap.release(b, len), Err(NotLive), "a merged block was freed again");
        assert!(heap.walk().is_ok(), "a refused free changes nothing");
    }

    #[test]
    fn a_free_of_another_length_is_refused() {
        let mut heap = KeyHeap::new(stamp());
        let [addr, _wall] = [0; 2].map(|_| heap.alloc(&[1; 28]).expect("no refusal is armed"));
        let before = heap.walk();
        for len in [0, 1, 12, 29, 60, 1_020, 1_021, usize::from(u16::MAX)] {
            assert_eq!(heap.release(addr, len), Err(NotLive), "32 B were freed as {len}");
            assert_eq!(heap.walk(), before, "a refused free changes nothing");
        }
        // A request one unit under may have been given the whole block.
        assert_eq!(heap.release(addr, 20), Ok(()));
    }

    /// An address in a chunk nobody holds, in a spare, past what the blocks
    /// reached, and off a block's start.
    #[test]
    fn a_free_of_what_is_no_block_is_refused() {
        let mut issuer = InstanceIssuer::new();
        let mut heap = KeyHeap::new(issuer.mint());
        assert_eq!(heap.release(0, 12), Err(NotLive), "an empty heap");
        let addr = heap.alloc(&[0; 28]).expect("no refusal is armed");
        for at in [addr + 8, addr + 32, addr + 4_096, 1 << OFFSET_BITS, u32::MAX] {
            assert_eq!(heap.release(at, 28), Err(NotLive), "{at:#x}");
        }
        let [first, next] = [12, 12].map(|len| heap.alloc(&vec![0; len]).expect("none is armed"));
        assert_eq!(next, first + 16, "VACUOUS: no block follows the one freed");
        for at in (addr..next + 16).filter(|at| at % UNIT_BYTES != 0) {
            for len in [12, 28] {
                assert_eq!(heap.release(at, len), Err(NotLive), "{len} bytes at {at:#x}");
            }
        }
        heap.walk().expect("nothing changed");
        heap.truncate(issuer.mint());
        assert_eq!(heap.release(addr, 28), Err(NotLive), "a block of before the truncate");
        // Activated again: past what its blocks reach, no tag an earlier
        // instance left is read.
        let draw = |heap: &mut KeyHeap, len| heap.alloc(&vec![0; len]).expect("none is armed");
        let [first, _second, stale] = [12, 12, 1_016].map(|len| draw(&mut heap, len));
        heap.truncate(issuer.mint());
        assert_eq!(draw(&mut heap, 12), first);
        assert_eq!(heap.release(stale, 1_016), Err(NotLive), "a block of before the truncate");
    }

    /// A count of the live blocks that would pass below zero ends the
    /// process, in every build.
    #[test]
    fn a_live_count_never_passes_below_zero() {
        type Fault = fn(&mut KeyHeap);
        let faults: [(&str, Fault); 2] = [
            ("the bytes held", |heap| heap.held_bytes = 0),
            ("the units live", |heap| heap.live_units = 0),
        ];
        for (what, fault) in faults {
            let mut heap = KeyHeap::new(stamp());
            let addr = heap.alloc(&[0; 28]).expect("no refusal is armed");
            fault(&mut heap);
            let free = std::panic::AssertUnwindSafe(|| heap.release(addr, 28));
            let caught = std::panic::catch_unwind(free).expect_err(what);
            let said = caught.downcast_ref::<String>().map_or("", String::as_str);
            assert!(said.contains("count all that they hold"), "{what}: {said}");
        }
    }

    /// A key's bytes that read as a live tag: a debug build sees that no
    /// block starts there.
    #[cfg(debug_assertions)]
    #[test]
    fn a_key_that_reads_as_a_tag_is_no_block() {
        let mut heap = KeyHeap::new(stamp());
        let tag = (LIVE | 2).to_le_bytes();
        let suffix: Vec<u8> = tag.into_iter().cycle().take(60).collect();
        let addr = heap.alloc(&suffix).expect("no refusal is armed");
        let inside = std::panic::AssertUnwindSafe(|| heap.release(addr + 8, 12));
        assert!(std::panic::catch_unwind(inside).is_err(), "key bytes were freed as a block");
    }

    /// Every `try` of an acquire and of a growing draw refused in turn, at
    /// the first table and at a doubling; then a trim to its cut.
    #[test]
    fn a_refused_try_returns_what_the_call_took() {
        let mut pair = Pair::new(MANY);
        // The heads, the table and two chunks.
        for nth in 1..=4 {
            pair.apply(Op::Acquire { need: 3, fail_at: Some(nth) });
            assert!(pair.bracket.is_none(), "try {nth} was not refused");
            assert_eq!(pair.held_bytes, 0, "a refusal of try {nth} kept something");
        }
        pair.apply(Op::Alloc { len: 12, fail_at: Some(1) });
        assert_eq!(pair.held_bytes, 0, "the heads' refusal kept something");
        pair.apply(Op::Alloc { len: 12, fail_at: Some(2) });
        assert_eq!(pair.held_bytes, 1_024, "the table's refusal kept the heads alone");
        pair.apply(Op::Alloc { len: 12, fail_at: Some(2) });
        assert_eq!(pair.held_bytes, 1_024, "the first chunk's refusal kept the heads alone");
        // Chunks 256 and 257: a table of twice the room on the way.
        pair.apply(Op::Acquire { need: 2 * 254 + 1, fail_at: None });
        pair.apply(Op::End { keep: 300 });
        assert_eq!(pair.model.chunks.len(), 255);
        for nth in 1..=3 {
            let before = pair.held_bytes;
            pair.apply(Op::Acquire { need: 2 * 257, fail_at: Some(nth) });
            assert!(pair.bracket.is_none(), "try {nth} was not refused");
            assert_eq!(pair.held_bytes, before, "a refusal of try {nth} kept something");
        }
        assert_eq!(pair.reached.refused, 10, "VACUOUS: the plant did not engage");
        pair.apply(Op::Acquire { need: 2 * 257, fail_at: Some(4) });
        assert!(pair.bracket.is_some(), "that acquire makes three allocations");
        assert_eq!(pair.reached.moved, 1, "VACUOUS: the headers did not move");
        pair.apply(Op::End { keep: 0 });
        assert_eq!(pair.model.chunks.len(), 255);
        // The room of the undone growth is there: one allocation fewer, and
        // each of the two chunks refused in the table's own room.
        for nth in 1..=2 {
            let before = pair.held_bytes;
            pair.apply(Op::Acquire { need: 2 * 257, fail_at: Some(nth) });
            assert!(pair.bracket.is_none(), "chunk {nth} was not refused");
            assert_eq!(pair.held_bytes, before, "a refusal of chunk {nth} kept something");
        }
        pair.apply(Op::Acquire { need: 2 * 257, fail_at: Some(3) });
        pair.apply(Op::End { keep: 300 });
        assert_eq!((pair.model.chunks.len(), pair.reached.moved), (257, 1));
        // A budget short of the table that a chunk leaves too large frees
        // nothing.
        let trim = |budget| Op::Trim { budget, keep: 0, refused: false };
        while pair.model.chunks.len() > 128 {
            pair.apply(trim(1));
        }
        pair.apply(trim(1));
        assert_eq!(pair.model.chunks.len(), 128, "a chunk and its table's cut are two");
        pair.apply(trim(2));
        assert_eq!((pair.model.chunks.len(), pair.reached.cut), (127, 1));
    }

    #[test]
    fn an_owned_draw_makes_no_allocator_call() {
        let mut heap = KeyHeap::new(stamp());
        assert_eq!(heap.acquire(1), Ok(0));
        let suffix = [7; 1_016];
        let calls = ALLOC.thread_allocations();
        assert!(heap.alloc_owned(&suffix).is_ok(), "an owed block was refused");
        assert_eq!(ALLOC.thread_allocations(), calls, "an owned draw called the allocator");
    }

    /// Largest draws, as many as are owned, whatever is free beside them.
    #[test]
    fn what_is_owned_is_drawn_at_any_size() {
        let mut pair = Pair::new(Geometry::SHIPPED);
        let held: Vec<u32> = (0..600).map(|at| pair.draw(1 + at * 7 % 1_016)).collect();
        for addr in held.iter().skip(1).step_by(2) {
            pair.free(*addr);
        }
        pair.apply(Op::Acquire { need: 400, fail_at: None });
        let owed = pair.model.owned();
        assert!(owed >= 400);
        for _ in 0..owed {
            pair.apply(Op::Owned { len: 1_016 });
        }
        assert_eq!(pair.heap.alloc_owned(&[0; 1_016]), Err(Short), "VACUOUS: more was owned");
    }

    /// One live block in the last chunk over spares: no mark, nothing
    /// freed, and the next draws take the lowest spare.
    #[test]
    fn a_spare_under_a_live_last_chunk_is_pinned() {
        let mut pair = Pair::new(Geometry::SHIPPED);
        let held: Vec<u32> = (0..33).map(|_| pair.draw(1_016)).collect();
        assert_eq!(pair.model.chunks.len(), 9, "four blocks a 4 KiB chunk, one in the ninth");
        for addr in &held[..32] {
            pair.free(*addr);
        }
        assert_eq!(pair.model.spares(), 8, "VACUOUS: nothing is spare");
        let marked = pair.heap.trim_marked(POOL_SPARE_CHUNKS_KEEP);
        assert!(!marked, "a heap no step can trim is marked");
        pair.apply(Op::Trim { budget: 16, keep: POOL_SPARE_CHUNKS_KEEP, refused: false });
        assert_eq!(pair.model.chunks.len(), 9, "a spare under a live last chunk went back");
        assert_eq!(pair.reached.pinned, 1, "VACUOUS: nothing was pinned");
        for at in 0..8 {
            // The ninth chunk is 8 KiB: its rest is drawn first.
            let drawn: Vec<u32> =
                (0..if at == 0 { 8 } else { 4 }).map(|_| pair.draw(1_016)).collect();
            assert_eq!(locate(drawn[drawn.len() - 1]).0, at.min(7), "the lowest spare is drawn");
        }
        assert_eq!(pair.model.spares(), 0);
    }

    /// Pinned bytes over three words of the spare map, the first of which
    /// holds chunks of two sizes: what a walk of the chunks adds up, at every
    /// live chunk a spare can be under.
    #[test]
    fn pinned_bytes_are_the_spares_under_the_last_live_chunk() {
        let mut heap = KeyHeap::new(stamp());
        heap.geometry = Geometry {
            block_units_max: 4,
            chunk_bytes_min: 64,
            chunk_bytes_max: 128,
            chunks_a_size: 1,
            chunks_max: 256,
        };
        let draws = 2 + 4 * 140;
        let held: Vec<u32> =
            (0..draws).map(|_| heap.alloc(&[0; 28]).expect("none is armed")).collect();
        assert_eq!(heap.used, 141, "VACUOUS: the map's third word is not reached");
        let (top, under) = held.split_last().expect("blocks");
        for addr in under {
            heap.release(*addr, 28).expect("live");
            heap.walk().expect("what is pinned is what a walk adds up");
        }
        assert_eq!(heap.pinned_bytes(), 64 + 139 * 128, "all but the last chunk");
        heap.release(*top, 28).expect("live");
        assert_eq!(heap.pinned_bytes(), 0, "under no live chunk");
        heap.walk().expect("an empty heap");
    }

    /// A chunk emptied is the next one drawn, under the live ones after it.
    #[test]
    fn a_chunk_emptied_is_refilled() {
        let mut pair = Pair::new(Geometry::SHIPPED);
        let held: Vec<u32> = (0..64).map(|_| pair.draw(1_016)).collect();
        for chunk in [5, 2] {
            for addr in held.iter().filter(|addr| locate(**addr).0 == chunk) {
                pair.free(*addr);
            }
        }
        assert_eq!(pair.model.spares(), 2);
        for chunk in [2, 5] {
            for _ in 0..4 {
                assert_eq!(locate(pair.draw(1_016)).0, chunk, "the lowest spare");
            }
        }
        pair.check_bytes();
    }

    /// Spares in each word of the map, emptied from the highest down.
    #[test]
    fn spares_of_every_word_are_drawn_lowest_first() {
        let mut pair = Pair::new(MANY);
        let held: Vec<u32> = (0..400).map(|_| pair.draw(28)).collect();
        assert_eq!(pair.model.chunks.len(), 200, "two such blocks a chunk");
        for chunk in [199, 130, 70, 64, 5] {
            for addr in held.iter().filter(|addr| locate(**addr).0 == chunk) {
                pair.free(*addr);
            }
        }
        pair.apply(Op::Trim { budget: 1, keep: 0, refused: false });
        assert_eq!(pair.model.chunks.len(), 199, "VACUOUS: no spare below the frontier went back");
        for chunk in [5, 64, 70, 130] {
            for _ in 0..2 {
                assert_eq!(locate(pair.draw(28)).0, chunk, "the lowest spare");
            }
        }
        assert_eq!(pair.model.spares(), 0);
    }

    /// A free block of 256 KiB or more, which no tag holds, between live
    /// blocks: it is merged with by either, at its whole size.
    #[test]
    fn a_free_block_past_a_tag_is_merged_whole() {
        let one = Geometry { chunk_bytes_min: 1 << 20, chunks_max: 1, ..Geometry::SHIPPED };
        let mut pair = Pair::new(one);
        let held: Vec<u32> = (0..700).map(|_| pair.draw(1_016)).collect();
        for addr in &held[1..300] {
            pair.free(*addr);
        }
        assert_eq!(pair.heap.chunk(0).tag(locate(held[1]).1), LARGE, "VACUOUS: a tag holds it");
        for addr in [held[300], held[0]] {
            pair.free(addr);
        }
        assert_eq!(pair.heap.chunk(0).free_units(0), Some(301 * 128));
        assert_eq!(pair.draw(12), held[0], "the last freed is at its list's head");
        pair.check_bytes();
    }

    /// Bytes of the chunks in use, and of the last one owned.
    fn in_use(heap: &KeyHeap) -> (u64, u64) {
        let bytes = |chunk| u64::from(heap.geometry.chunk_bytes(chunk));
        let count = heap.chunks.chunks();
        let active = (0..count).filter(|chunk| !heap.is_spare(*chunk)).map(bytes).sum();
        (active, count.checked_sub(1).map_or(0, bytes))
    }

    /// A key set moved through every block size, one key at a time in a
    /// shuffled order.
    #[test]
    fn a_drift_of_key_lengths_keeps_to_twice_the_live_peak() {
        let (mut heap, mut rng) = (KeyHeap::new(stamp()), Rng(0xD1F7_5EED));
        let mut held: Vec<Option<(u32, usize)>> = vec![None; 2_048];
        let (mut live, mut peak, mut worst) = (0u64, 0u64, 0u64);
        for units in BLOCK_UNITS_MIN..=Geometry::SHIPPED.block_units_max {
            let mut order: Vec<usize> = (0..held.len()).collect();
            rng.shuffle(&mut order);
            for key in order {
                if let Some((addr, len)) = held[key].take() {
                    assert_eq!(heap.release(addr, len), Ok(()));
                    live -= u64::from(block_units(len) * UNIT_BYTES);
                }
                let suffix = vec![key as u8; fills(units).min(1_016)];
                let addr = heap.alloc(&suffix).expect("no refusal is armed");
                held[key] = Some((addr, suffix.len()));
                live += u64::from(units * UNIT_BYTES);
                peak = peak.max(live);
                let (used, slack) = in_use(&heap);
                worst = worst.max(used * 100 / peak);
                assert!(used <= 2 * peak + slack, "{used} bytes in use, live peak {peak}");
            }
            assert!(heap.walk().is_ok(), "{units} units: {:?}", heap.walk());
        }
        println!("drift: worst {worst} % of the live peak, peak {peak}");
        assert_eq!(peak, 2_048 * 1_024, "VACUOUS: the drift did not reach the largest block");
    }

    /// Fill with the smallest block, free every other, refill with blocks
    /// twice the size, and so on up: no hole of a level fits the next.
    #[test]
    fn a_ladder_of_sizes_keeps_to_twice_the_live_peak() {
        let mut heap = KeyHeap::new(stamp());
        let peak = 32_768 * u64::from(HEAP_BLOCK_BYTES_MIN);
        let (mut held, mut units, mut worst) = (Vec::<(u32, u32)>::new(), BLOCK_UNITS_MIN, 0u64);
        while units <= Geometry::SHIPPED.block_units_max {
            let mut live: u64 = held.iter().map(|(_, held)| u64::from(held * UNIT_BYTES)).sum();
            while live + u64::from(units * UNIT_BYTES) <= peak {
                let addr = heap.alloc(&vec![7; fills(units)]).expect("no refusal is armed");
                held.push((addr, units));
                live += u64::from(units * UNIT_BYTES);
                let (used, slack) = in_use(&heap);
                worst = worst.max(used * 100 / peak);
                assert!(used <= 2 * peak + slack, "{used} bytes in use, live peak {peak}");
            }
            let mut level = 0;
            held.retain(|(addr, size)| {
                level += u32::from(*size == units);
                let freed = *size == units && level.is_multiple_of(2);
                if freed {
                    assert_eq!(heap.release(*addr, fills(units)), Ok(()));
                }
                !freed
            });
            assert!(heap.walk().is_ok(), "{units} units: {:?}", heap.walk());
            units *= 2;
        }
        println!("ladder: worst {worst} % of the live peak");
        assert!(worst > 100, "VACUOUS: the ladder left no hole");
    }

    #[test]
    fn a_chunks_bytes_are_its_ordinals() {
        let geometry = Geometry::SHIPPED;
        let mut bytes = 0u64;
        for chunk in 0..HEAP_CHUNKS_MAX {
            assert_eq!(geometry.capacity(chunk), bytes, "{chunk} chunks");
            let doublings = (chunk / 8).min(8);
            assert_eq!(geometry.chunk_bytes(chunk), 4_096 << doublings, "chunk {chunk}");
            bytes += u64::from(geometry.chunk_bytes(chunk));
        }
        assert_eq!(geometry.capacity(64), 255 * 8 * 4_096, "eight of each smaller size");
        assert_eq!(geometry.capacity(HEAP_CHUNKS_MAX), bytes);
        // inf-bench's index memory reader holds this figure: a capacity row's.
        assert_eq!(bytes, 4_236_214_272, "the heap's addresses");
    }
}
