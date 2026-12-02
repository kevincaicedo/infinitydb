//! The chunk directory of a tree's pools: chunk headers, dense from 0,
//! inline in leaf pages of 256, behind pages of 256 pages; one chunk needs
//! no page, its header sits in the root. A page is one fallible
//! allocation, taken on the path of the chunk that needs it and freed with
//! its last child: a refused push changes nothing, and a pop returns
//! exactly what its push took.

use inf_foundation::fault;
use inf_foundation::limits::{MAP_DIRECTORY_CHILDREN_MAX, directory_levels};

/// The allocator refused a chunk or a page, and nothing changed.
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

/// One child of a leaf page: a chunk's header, inline, so no access follows
/// a boxed one.
enum Entry<C> {
    Absent,
    Held(C),
}

type LeafPage<C> = [Entry<C>; MAP_DIRECTORY_CHILDREN_MAX];
type Page<L> = [Option<Box<L>>; MAP_DIRECTORY_CHILDREN_MAX];
type Two<C> = Page<LeafPage<C>>;
type Three<C> = Page<Two<C>>;
type Four<C> = Page<Three<C>>;

const PAGE_LOG2: u32 = MAP_DIRECTORY_CHILDREN_MAX.ilog2();

/// The root, by its levels of pages: an access matches it once and follows
/// exactly that many links.
enum Root<C> {
    Empty,
    Chunk(C),
    One(Box<LeafPage<C>>),
    Two(Box<Two<C>>),
    Three(Box<Three<C>>),
    Four(Box<Four<C>>),
}

// A chunk index is a `u32`, so four levels span every one.
const _: () = assert!(directory_levels(1 << 32, 1) == 4, "the root holds every level it needs");

/// A page of one level.
trait Level<C>: Sized {
    /// Chunks this page spans, as a power of two.
    const SPAN_LOG2: u32;

    fn get(&self, chunk: u32) -> Option<&C>;
    fn get_mut(&mut self, chunk: u32) -> Option<&mut C>;
    fn pair_mut(&mut self, first: u32, second: u32) -> Option<[&mut C; 2]>;
    /// A new page that holds `chunk` alone, with the pages of its path
    /// below. A refusal drops every page this call took.
    fn holding(chunk: u32, header: C) -> Result<Box<Self>, Refused>;
    /// Adds `chunk`, the next one. A refusal leaves the page as it was.
    fn push(&mut self, chunk: u32, header: C) -> Result<(), Refused>;
    /// Takes `chunk`, the last one, and frees the pages it leaves empty.
    fn pop(&mut self, chunk: u32) -> Option<C>;
}

/// The child of a page whose children span `1 << span_log2` chunks each.
#[inline]
fn child(chunk: u32, span_log2: u32) -> usize {
    (chunk >> span_log2) as usize % MAP_DIRECTORY_CHILDREN_MAX
}

/// An empty page, one allocation.
fn blank<T>(empty: impl Fn() -> T) -> Result<Box<[T; MAP_DIRECTORY_CHILDREN_MAX]>, Refused> {
    let mut children = reserve(MAP_DIRECTORY_CHILDREN_MAX)?;
    children.resize_with(MAP_DIRECTORY_CHILDREN_MAX, empty);
    Box::try_from(children.into_boxed_slice()).map_err(|_| Refused)
}

impl<C> Level<C> for LeafPage<C> {
    const SPAN_LOG2: u32 = PAGE_LOG2;

    #[inline]
    fn get(&self, chunk: u32) -> Option<&C> {
        match &self[child(chunk, 0)] {
            Entry::Held(header) => Some(header),
            Entry::Absent => None,
        }
    }

    #[inline]
    fn get_mut(&mut self, chunk: u32) -> Option<&mut C> {
        match &mut self[child(chunk, 0)] {
            Entry::Held(header) => Some(header),
            Entry::Absent => None,
        }
    }

    fn pair_mut(&mut self, first: u32, second: u32) -> Option<[&mut C; 2]> {
        match self.get_disjoint_mut([child(first, 0), child(second, 0)]).ok()? {
            [Entry::Held(first), Entry::Held(second)] => Some([first, second]),
            [Entry::Absent, _] | [Entry::Held(_), Entry::Absent] => None,
        }
    }

    fn holding(chunk: u32, header: C) -> Result<Box<Self>, Refused> {
        let mut page = blank(|| Entry::Absent)?;
        page[child(chunk, 0)] = Entry::Held(header);
        Ok(page)
    }

    fn push(&mut self, chunk: u32, header: C) -> Result<(), Refused> {
        self[child(chunk, 0)] = Entry::Held(header);
        Ok(())
    }

    fn pop(&mut self, chunk: u32) -> Option<C> {
        match core::mem::replace(&mut self[child(chunk, 0)], Entry::Absent) {
            Entry::Held(header) => Some(header),
            Entry::Absent => None,
        }
    }
}

impl<C, L: Level<C>> Level<C> for Page<L> {
    const SPAN_LOG2: u32 = L::SPAN_LOG2 + PAGE_LOG2;

    #[inline]
    fn get(&self, chunk: u32) -> Option<&C> {
        self[child(chunk, L::SPAN_LOG2)].as_deref()?.get(chunk)
    }

    #[inline]
    fn get_mut(&mut self, chunk: u32) -> Option<&mut C> {
        self[child(chunk, L::SPAN_LOG2)].as_deref_mut()?.get_mut(chunk)
    }

    fn pair_mut(&mut self, first: u32, second: u32) -> Option<[&mut C; 2]> {
        let children = [child(first, L::SPAN_LOG2), child(second, L::SPAN_LOG2)];
        if children[0] == children[1] {
            return self[children[0]].as_deref_mut()?.pair_mut(first, second);
        }
        let [one, two] = self.get_disjoint_mut(children).ok()?;
        Some([one.as_deref_mut()?.get_mut(first)?, two.as_deref_mut()?.get_mut(second)?])
    }

    fn holding(chunk: u32, header: C) -> Result<Box<Self>, Refused> {
        let mut page = blank(|| None)?;
        page[child(chunk, L::SPAN_LOG2)] = Some(L::holding(chunk, header)?);
        Ok(page)
    }

    fn push(&mut self, chunk: u32, header: C) -> Result<(), Refused> {
        match &mut self[child(chunk, L::SPAN_LOG2)] {
            Some(below) => below.push(chunk, header),
            empty @ None => {
                *empty = Some(L::holding(chunk, header)?);
                Ok(())
            }
        }
    }

    fn pop(&mut self, chunk: u32) -> Option<C> {
        let below = &mut self[child(chunk, L::SPAN_LOG2)];
        let header = below.as_deref_mut()?.pop(chunk);
        // Dense: a page's first chunk is the last one it loses.
        if chunk.is_multiple_of(1 << L::SPAN_LOG2) {
            *below = None;
        }
        header
    }
}

/// `chunk` in `page`, or beside it under a new root when `page` is full.
fn grown<C, L: Level<C>>(
    mut page: Box<L>,
    chunk: u32,
    header: C,
    same: fn(Box<L>) -> Root<C>,
    above: fn(Box<Page<L>>) -> Root<C>,
) -> (Root<C>, Result<(), Refused>) {
    if chunk >> L::SPAN_LOG2 == 0 {
        let pushed = page.push(chunk, header);
        return (same(page), pushed);
    }
    match Page::<L>::holding(chunk, header) {
        Ok(mut root) => {
            root[0] = Some(page);
            (above(root), Ok(()))
        }
        Err(refused) => (same(page), Err(refused)),
    }
}

/// `page` without its last `chunk`; the page gives way to its child 0 when
/// that is all it has left.
fn shrunk<C, L: Level<C>>(
    mut page: Box<Page<L>>,
    chunk: u32,
    same: fn(Box<Page<L>>) -> Root<C>,
    below: fn(Box<L>) -> Root<C>,
) -> (Root<C>, Option<C>) {
    let header = page.pop(chunk);
    if chunk >> L::SPAN_LOG2 == 1
        && chunk.is_multiple_of(1 << L::SPAN_LOG2)
        && let Some(child) = page[0].take()
    {
        return (below(child), header);
    }
    (same(page), header)
}

impl<C> Root<C> {
    fn push(self, chunk: u32, header: C) -> (Root<C>, Result<(), Refused>) {
        match self {
            Root::Empty => (Root::Chunk(header), Ok(())),
            Root::Chunk(first) => match LeafPage::holding(chunk, header) {
                Ok(mut page) => {
                    page[0] = Entry::Held(first);
                    (Root::One(page), Ok(()))
                }
                Err(refused) => (Root::Chunk(first), Err(refused)),
            },
            Root::One(page) => grown(page, chunk, header, Root::One, Root::Two),
            Root::Two(page) => grown(page, chunk, header, Root::Two, Root::Three),
            Root::Three(page) => grown(page, chunk, header, Root::Three, Root::Four),
            Root::Four(mut page) => {
                let pushed = page.push(chunk, header);
                (Root::Four(page), pushed)
            }
        }
    }

    fn pop(self, chunk: u32) -> (Root<C>, Option<C>) {
        match self {
            Root::Empty => (Root::Empty, None),
            Root::Chunk(header) => (Root::Empty, Some(header)),
            Root::One(mut page) => {
                let header = page.pop(chunk);
                match if chunk == 1 { page.pop(0) } else { None } {
                    Some(first) => (Root::Chunk(first), header),
                    None => (Root::One(page), header),
                }
            }
            Root::Two(page) => shrunk(page, chunk, Root::Two, Root::One),
            Root::Three(page) => shrunk(page, chunk, Root::Three, Root::Two),
            Root::Four(page) => shrunk(page, chunk, Root::Four, Root::Three),
        }
    }
}

/// Chunk headers `0..chunks`, pushed and popped at the end.
pub(super) struct Directory<C> {
    root: Root<C>,
    chunks: u32,
}

impl<C> Directory<C> {
    pub(super) const fn new() -> Self {
        Directory { root: Root::Empty, chunks: 0 }
    }

    #[inline]
    pub(super) fn chunks(&self) -> u32 {
        self.chunks
    }

    #[inline]
    pub(super) fn get(&self, chunk: u32) -> Option<&C> {
        if chunk >= self.chunks {
            return None;
        }
        match &self.root {
            Root::Empty => None,
            Root::Chunk(header) => Some(header),
            Root::One(page) => page.get(chunk),
            Root::Two(page) => page.get(chunk),
            Root::Three(page) => page.get(chunk),
            Root::Four(page) => page.get(chunk),
        }
    }

    #[inline]
    pub(super) fn get_mut(&mut self, chunk: u32) -> Option<&mut C> {
        if chunk >= self.chunks {
            return None;
        }
        match &mut self.root {
            Root::Empty => None,
            Root::Chunk(header) => Some(header),
            Root::One(page) => page.get_mut(chunk),
            Root::Two(page) => page.get_mut(chunk),
            Root::Three(page) => page.get_mut(chunk),
            Root::Four(page) => page.get_mut(chunk),
        }
    }

    /// Two chunks at once; `None` for one chunk twice or one not held.
    pub(super) fn pair_mut(&mut self, first: u32, second: u32) -> Option<[&mut C; 2]> {
        if first >= self.chunks || second >= self.chunks {
            return None;
        }
        match &mut self.root {
            Root::Empty | Root::Chunk(_) => None,
            Root::One(page) => page.pair_mut(first, second),
            Root::Two(page) => page.pair_mut(first, second),
            Root::Three(page) => page.pair_mut(first, second),
            Root::Four(page) => page.pair_mut(first, second),
        }
    }

    /// Adds the next chunk and the pages its path lacks. A refusal drops
    /// `header` and leaves the directory as it was.
    pub(super) fn push(&mut self, header: C) -> Result<(), Refused> {
        let root = core::mem::replace(&mut self.root, Root::Empty);
        let (root, pushed) = root.push(self.chunks, header);
        self.root = root;
        if pushed.is_ok() {
            self.chunks += 1;
        }
        pushed
    }

    /// Takes the last chunk and frees the pages it leaves empty.
    pub(super) fn pop(&mut self) -> Option<C> {
        let last = self.chunks.checked_sub(1)?;
        let root = core::mem::replace(&mut self.root, Root::Empty);
        let (root, header) = root.pop(last);
        self.root = root;
        self.chunks = last;
        header
    }

    /// Pages `pop` would free.
    pub(super) fn pages_freed_by_pop(&self) -> u32 {
        let Some(last) = self.chunks.checked_sub(1) else { return 0 };
        let (leaf, upper) = pages(self.chunks);
        let (leaf_left, upper_left) = pages(last);
        (leaf + upper) - (leaf_left + upper_left)
    }

    /// Bytes of the pages held.
    pub(super) fn page_bytes(&self) -> u64 {
        let (leaf, upper) = pages(self.chunks);
        u64::from(leaf) * size_of::<LeafPage<C>>() as u64
            + u64::from(upper) * size_of::<Page<LeafPage<C>>>() as u64
    }
}

/// Leaf pages and pages of pages that `chunks` dense chunks hold.
fn pages(chunks: u32) -> (u32, u32) {
    let fanout = MAP_DIRECTORY_CHILDREN_MAX as u32;
    if chunks <= 1 {
        return (0, 0);
    }
    let leaf = chunks.div_ceil(fanout);
    let (mut level, mut upper) = (leaf, 0);
    // Four levels at most: each divides a `u32` by 256.
    while level > 1 {
        level = level.div_ceil(fanout);
        upper += level;
    }
    (leaf, upper)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ordered::tests::ALLOC;

    #[test]
    fn a_page_is_the_size_the_accounting_charges() {
        assert_eq!(size_of::<LeafPage<Vec<u8>>>(), 6_144, "256 chunk headers, inline");
        assert_eq!(size_of::<Page<LeafPage<Vec<u8>>>>(), 2_048, "256 links");
        assert_eq!(size_of::<Two<Vec<u8>>>(), size_of::<Four<Vec<u8>>>());
    }

    /// Every chunk index 0..=65,537: across the first page, the first page
    /// of pages and the first page of those, up and back down; the pages
    /// counted are the pages the allocator holds.
    #[test]
    fn chunks_come_back_by_index_across_every_level() {
        let mut dir = Directory::new();
        let start = (ALLOC.thread_bytes(), ALLOC.thread_freed_bytes());
        let held = || (ALLOC.thread_bytes() - start.0) - (ALLOC.thread_freed_bytes() - start.1);
        for chunk in 0..65_538u32 {
            assert_eq!(dir.get(chunk), None::<&u64>);
            dir.push(u64::from(chunk) * 3).expect("no refusal is armed");
            assert_eq!(dir.page_bytes(), held(), "{} chunks", chunk + 1);
            for probe in [0, chunk / 2, chunk.saturating_sub(1), chunk] {
                assert_eq!(dir.get(probe), Some(&(u64::from(probe) * 3)));
            }
        }
        for (first, second) in [(0, 1), (0, 65_537), (255, 256), (65_535, 65_536), (300, 301)] {
            let pair = dir.pair_mut(first, second).expect("two held chunks");
            assert_eq!(pair.map(|header| *header), [first, second].map(|at| u64::from(at) * 3));
        }
        assert!(dir.pair_mut(7, 7).is_none(), "one chunk is not two");
        assert!(dir.pair_mut(7, 65_538).is_none());
        for chunk in (0..65_538u32).rev() {
            assert_eq!(dir.pop(), Some(u64::from(chunk) * 3));
            assert_eq!(dir.page_bytes(), held(), "{chunk} chunks");
            assert_eq!(dir.get(chunk), None);
            assert_eq!(dir.get(chunk / 2).is_some(), chunk > 0);
        }
        assert_eq!(dir.pop(), None);
        assert_eq!(dir.page_bytes(), 0);
    }

    #[test]
    fn pages_are_counted_at_each_level_edge() {
        let edges = [
            (0, (0, 0)),
            (1, (0, 0)),
            (2, (1, 0)),
            (256, (1, 0)),
            (257, (2, 1)),
            (65_536, (256, 1)),
            (65_537, (257, 3)),
            (u32::MAX, (1 << 24, (1 << 16) + (1 << 8) + 1)),
        ];
        for (chunks, want) in edges {
            assert_eq!(pages(chunks), want, "{chunks} chunks");
        }
    }
}
