//! The coordinator's merge against a naive model (ADR-0141 D4): legs over
//! simulated cells, driven page
//! by page through every step the merge asks for, must concatenate to the
//! sorted matches, each once, with `W` strictly advancing.
//!
//! The model is independent of the merge: a cell is a sorted list in T, a
//! leg takes from its resume point by T alone, and the expected answer is
//! the matching items sorted, less the stubs that reject at their fetch.
//! Oversized items ship as stubs only when first in their leg, as a leg's
//! allowance has it (ADR-0141 D4).

use inf_foundation::CellId;
use inf_query::merge::{
    LegItem, LegPage, Merge, OrderKey, PageClose, PageRoom, Shipped, Step, seek_for,
};
use inf_query::page::{PageEnd, Seek};
use inf_store::PkRef;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

#[derive(Clone)]
struct Doc {
    at: OrderKey,
    matches: bool,
    large: bool,
    /// A stub of it streams at its fetch; else it was gone by then.
    streams: bool,
    encoded_len: u64,
}

/// A count the merge takes nonzero: a zero here is the test's own bug.
fn nonzero(n: u32) -> core::num::NonZeroU32 {
    core::num::NonZeroU32::new(n).expect("a nonzero count")
}

struct World {
    cells: Vec<Vec<Doc>>,
    chunk: usize,
    room: PageRoom,
    refill_rounds: u32,
    limit: Option<u32>,
}

/// Whether a leg that seeks `seek` from `p` meets `doc`, at the tree's
/// entries as the pager does: `After` past `p`'s entry, `At` at it, and
/// `Within` at it with the group's records through `p.pk` passed.
fn met(doc: &Doc, (p, seek): (&OrderKey, Seek)) -> bool {
    let (entry, at) = ((&doc.at.key, doc.at.entry_ref), (&p.key, p.entry_ref));
    match seek {
        Seek::After => entry > at,
        Seek::At => entry >= at,
        Seek::Within => entry > at || (entry == at && doc.at.pk > p.pk),
    }
}

/// One leg on `cell` from `from`, by the seek it is sent, as a scatter leg
/// runs.
fn leg(
    world: &World,
    cell: usize,
    from: Option<(&OrderKey, Seek)>,
    limit_left: Option<u32>,
) -> LegPage {
    let mut items = Vec::new();
    let mut frontier = None;
    let mut end = PageEnd::Exhausted;
    let docs = world.cells[cell].iter().filter(|d| from.is_none_or(|from| met(d, from)));
    for (examined, doc) in docs.enumerate() {
        if examined == 2 * world.chunk || items.len() == world.chunk {
            end = PageEnd::Budget;
            break;
        }
        if limit_left.is_some_and(|l| items.len() == l as usize) {
            end = PageEnd::Limit;
            break;
        }
        if doc.matches && doc.large && !items.is_empty() {
            end = PageEnd::Budget;
            break;
        }
        frontier = Some(doc.at.clone());
        if !doc.matches {
            continue;
        }
        let shipped = if doc.large {
            Shipped::Stub { stored_len: doc.encoded_len }
        } else {
            Shipped::Inline { encoded_len: doc.encoded_len }
        };
        items.push(LegItem { at: doc.at.clone(), shipped });
        if doc.large {
            end = PageEnd::Budget;
            break;
        }
    }
    LegPage { cell: CellId(u16::try_from(cell).expect("cells")), end, items, frontier }
}

/// The seek the next page sends `cell` from `W`.
fn sent(w: &OrderKey, cell: usize) -> (&OrderKey, Seek) {
    (w, seek_for(w, CellId(u16::try_from(cell).expect("cells"))))
}

fn find<'w>(world: &'w World, at: &OrderKey) -> &'w Doc {
    let cell = &world.cells[usize::from(at.cell.0)];
    cell.iter().find(|d| d.at == *at).expect("a shipped item is a cell's")
}

/// What a run engaged: stubs fetched, refills, pages resumed.
#[derive(Default)]
struct Tally {
    stubs: u32,
    refills: u32,
    resumes: u32,
}

fn run(world: &World, tally: &mut Tally) -> Vec<OrderKey> {
    let (mut out, mut w): (Vec<OrderKey>, Option<OrderKey>) = (Vec::new(), None);
    for _page in 0..100_000 {
        let left = world.limit.map(|l| l - u32::try_from(out.len()).expect("small"));
        if left == Some(0) {
            return out;
        }
        let room = PageRoom { limit_remaining: left.map(nonzero), ..world.room };
        let legs =
            (0..world.cells.len()).map(|c| leg(world, c, w.as_ref().map(|w| sent(w, c)), left));
        let mut merge = Merge::new(legs.collect(), room, world.refill_rounds);
        let before = out.len();
        let close = loop {
            match merge.step() {
                Step::Emit(item) => out.push(item.at),
                Step::FetchStub(at) if find(world, &at).streams => {
                    tally.stubs += 1;
                    merge.stub_streamed();
                    out.push(at);
                }
                Step::FetchStub(_) => {
                    tally.stubs += 1;
                    merge.stub_rejected();
                }
                Step::Refill { cell, from } => {
                    tally.refills += 1;
                    let left = left.map(|l| l - merge.emitted());
                    let from = from.as_ref().map(|(f, seek)| (f, *seek));
                    merge.refilled(leg(world, usize::from(cell.0), from, left));
                }
                Step::Close(close) => break close,
                Step::Stuck => panic!("a world's legs never leave the merge stuck"),
            }
        };
        match close {
            PageClose::Done => return out,
            PageClose::Resume(next) => {
                tally.resumes += 1;
                assert!(w.as_ref().is_none_or(|w| next > *w), "W strictly advances");
                let progressed = out.len() > before || w.as_ref() != Some(&next);
                assert!(progressed, "a page emits or consumes one");
                w = Some(next);
            }
        }
    }
    panic!("a statement ends");
}

fn world(seed: u64) -> World {
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let cells = 1 + usize::try_from(rng.below(4)).expect("small");
    let mut all: Vec<Vec<Doc>> = vec![Vec::new(); cells];
    for n in 0..rng.below(60) {
        // Few keys, so equal keys across cells and groups are common.
        let key = vec![u8::try_from(rng.below(6)).expect("small")];
        let pk = n.to_be_bytes().to_vec();
        let cell = usize::try_from(rng.below(cells as u64)).expect("small");
        let entry_ref = PkRef::from_key_hash(rng.below(3));
        let at = OrderKey { key, entry_ref, cell: CellId(u16::try_from(cell).expect("small")), pk };
        let doc = Doc {
            at,
            matches: rng.below(4) != 0,
            large: rng.below(8) == 0,
            streams: rng.below(2) == 0,
            encoded_len: 1 + rng.below(40),
        };
        all[cell].push(doc);
    }
    for cell in &mut all {
        cell.sort_by(|a, b| a.at.cmp(&b.at));
    }
    let room = PageRoom {
        items: nonzero(1 + u32::try_from(rng.below(6)).expect("small")),
        limit_remaining: None,
        bytes: 1 + rng.below(80),
    };
    let limit = (rng.below(3) == 0).then(|| 1 + u32::try_from(rng.below(20)).expect("small"));
    let chunk = 1 + usize::try_from(rng.below(4)).expect("small");
    World {
        cells: all,
        chunk,
        room,
        refill_rounds: u32::try_from(rng.below(3)).expect("small"),
        limit,
    }
}

fn expected(world: &World) -> Vec<OrderKey> {
    let mut docs: Vec<&Doc> = world.cells.iter().flatten().collect();
    docs.sort_by(|a, b| a.at.cmp(&b.at));
    let kept = docs.into_iter().filter(|d| d.matches && (!d.large || d.streams));
    let all: Vec<OrderKey> = kept.map(|d| d.at.clone()).collect();
    match world.limit {
        Some(l) => all.into_iter().take(l as usize).collect(),
        None => all,
    }
}

/// The pages of every world concatenate to the model's answer (I7), each
/// item once, nothing emitted past a leg's frontier (I4), `W` advancing (I6).
#[test]
fn pages_concatenated_are_the_naive_answer() {
    let mut tally = Tally::default();
    for seed in 1..=2_000 {
        let world = world(seed);
        let pages = run(&world, &mut tally);
        assert_eq!(pages, expected(&world), "seed {seed}: the pages are the answer");
    }
    // Engagement: each rule the worlds are built to reach was reached.
    assert!(tally.stubs > 0 && tally.refills > 0 && tally.resumes > 0, "VACUOUS");
}

#[test]
fn a_cell_under_ws_cell_seeks_after_it_its_own_within_and_one_above_at_it() {
    let w =
        OrderKey { key: vec![1], entry_ref: PkRef::from_key_hash(0), cell: CellId(2), pk: vec![] };
    assert_eq!(seek_for(&w, CellId(1)), Seek::After);
    assert_eq!(seek_for(&w, CellId(2)), Seek::Within, "W's own cell resumes inside its group");
    assert_eq!(seek_for(&w, CellId(3)), Seek::At);
}

#[test]
fn an_item_over_b_on_an_empty_page_is_emitted_alone() {
    let at = |pk: u8| OrderKey {
        key: vec![1],
        entry_ref: PkRef::from_key_hash(0),
        cell: CellId(0),
        pk: vec![pk],
    };
    let items = vec![
        LegItem { at: at(1), shipped: Shipped::Inline { encoded_len: 100 } },
        LegItem { at: at(2), shipped: Shipped::Inline { encoded_len: 1 } },
    ];
    let legs =
        vec![LegPage { cell: CellId(0), end: PageEnd::Exhausted, items, frontier: Some(at(2)) }];
    let room = PageRoom { items: nonzero(10), limit_remaining: None, bytes: 10 };
    let mut merge = Merge::new(legs, room, 0);
    assert!(matches!(merge.step(), Step::Emit(LegItem { at: a, .. }) if a == at(1)));
    assert_eq!(merge.step(), Step::Close(PageClose::Resume(at(1))), "alone, then W");
}

/// An open leg that consumed nothing, with no refill left and nothing
/// emitted: the merge answers its typed `Stuck`, the statement's error,
/// never `Done`, which would end a range that still holds entries.
#[test]
fn an_open_bound_with_nothing_consumed_is_stuck_not_done() {
    let legs =
        vec![LegPage { cell: CellId(0), end: PageEnd::Budget, items: vec![], frontier: None }];
    let room = PageRoom { items: nonzero(10), limit_remaining: None, bytes: 10 };
    let mut merge = Merge::new(legs, room, 0);
    assert_eq!(merge.step(), Step::Stuck);
}

/// A `step` before a fetched stub's answer meets the stub again with
/// nothing consumed: the merge answers `Stuck`, whatever the bound, never
/// `Done` (with every leg `Exhausted`, no bound) or a resume at nothing.
#[test]
fn a_step_before_the_stubs_answer_is_stuck() {
    let at = |pk: u8| OrderKey {
        key: vec![1],
        entry_ref: PkRef::from_key_hash(0),
        cell: CellId(0),
        pk: vec![pk],
    };
    for end in [PageEnd::Budget, PageEnd::Exhausted] {
        let stub = LegItem { at: at(1), shipped: Shipped::Stub { stored_len: 100 } };
        let leg = LegPage { cell: CellId(0), end, items: vec![stub], frontier: Some(at(1)) };
        let room = PageRoom { items: nonzero(10), limit_remaining: None, bytes: 10 };
        let mut merge = Merge::new(vec![leg], room, 0);
        assert_eq!(merge.step(), Step::FetchStub(at(1)), "the stub, first in T");
        assert_eq!(merge.step(), Step::Stuck, "a step before its answer, {end:?}");
    }
}
