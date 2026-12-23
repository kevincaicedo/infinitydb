use core::num::NonZeroU64;

use inf_fabric::limits::REPLY_CHUNK_BYTES_MAX;
use inf_fabric::{Chunk, FabricToken, ReleaseCause, StreamId, StreamResult};

use inf_fabric::StreamAction;
use inf_foundation::CellId;

use super::{Landed, OpenEntry, Stands, StreamBudget};

/// The producer of every stream here.
const PRODUCER: CellId = CellId(1);

fn stream(generation: u64) -> StreamId {
    StreamId {
        request_token: FabricToken(7),
        owner_generation: NonZeroU64::new(generation).expect("nonzero"),
    }
}

fn chunk(last: bool, bytes: &[u8]) -> StreamResult<'_> {
    StreamResult::Chunk(Chunk::new(last, bytes).expect("a chunk's shape"))
}

/// Opens a stream on a budget's next entry, its slot able to send.
fn opened(streams: &mut StreamBudget, generation: u64) -> OpenEntry {
    let taken = streams.take().expect("an entry is free");
    streams.open(taken, stream(generation), PRODUCER, true)
}

/// The step the entry owes at a slot that sends, staged.
fn stage(streams: &mut StreamBudget, entry: &OpenEntry) -> (u64, StreamAction) {
    let step = streams.owed_step(entry.index(), true).expect("a step is owed");
    streams.staged(entry.index());
    (step.sequence, step.action)
}

/// N entries a connection: each op takes its own, the op past them finds none
/// until one returns, and a first outcome that is no stream gives its entry
/// back with nothing allocated.
#[test]
fn an_op_past_the_budget_finds_no_entry_until_one_returns() {
    let mut streams = StreamBudget::new(3);
    let empty = streams.bytes();
    let mut taken: Vec<_> = (0..3).map(|_| streams.take().expect("free")).collect();
    assert!(streams.is_full());
    assert!(streams.take().is_none(), "a fourth op of three entries");
    let mut indices: Vec<_> = taken.iter().map(|taken| taken.index.at()).collect();
    indices.sort_unstable();
    assert_eq!(indices, [0, 1, 2], "no two ops share an entry");
    let middle = taken.remove(1);
    let index = middle.index;
    streams.give_back(middle);
    assert_eq!((streams.out(), streams.is_full()), (2, false));
    let again = streams.take().expect("the entry returned");
    assert_eq!(again.index, index, "the entry returned last is taken first");
    taken.push(again);
    taken.into_iter().for_each(|taken| streams.give_back(taken));
    assert_eq!(streams.out(), 0);
    assert_eq!(streams.bytes(), empty, "an inline outcome allocates no receiver");
}

/// The receiver is reserved to one chunk before sequence 0 and counted in
/// the connection's bytes; a chunk lands in it without growing it, beside
/// another entry's; it is freed when the entry returns.
#[test]
fn the_receiver_is_one_chunk_reserved_at_the_open_and_freed_at_the_return() {
    let mut streams = StreamBudget::new(2);
    let empty = streams.bytes();
    let (one, other) = (opened(&mut streams, 1 << 16), opened(&mut streams, 2 << 16));
    let open = streams.bytes();
    assert!(open >= empty + 2 * REPLY_CHUNK_BYTES_MAX, "the receiver is counted from the open");
    assert_eq!(stage(&mut streams, &one), (0, StreamAction::Next));
    assert_eq!(streams.stands(&one), Some(Stands::Out));
    let bytes = vec![b'x'; REPLY_CHUNK_BYTES_MAX];
    assert!(streams.deliver(one.index(), (stream(1 << 16), 0), chunk(false, &bytes)));
    assert_eq!(streams.bytes(), open, "a whole chunk lands with no growth");
    assert_eq!(streams.receiver(&one), &bytes[..]);
    assert_eq!(streams.receiver(&other), b"", "it landed at its own entry");
    streams.copied(&one, false);
    assert_eq!(streams.bytes(), open - REPLY_CHUNK_BYTES_MAX, "freed as its charge moved");
    streams.sent(&one, true);
    assert_eq!(streams.bytes(), open, "allocated again before the next step");
    assert_eq!(stage(&mut streams, &one), (1, StreamAction::Next), "the next sequence");
    assert!(streams.deliver(one.index(), (stream(1 << 16), 1), chunk(true, b"end")));
    assert_eq!(streams.stands(&one), Some(Stands::Landed(Landed::Chunk { last: true })));
    streams.close(one);
    streams.close(other);
    assert_eq!(streams.bytes(), empty, "each receiver is freed with its entry");
}

/// A stream opened at a slot that cannot send reserves no receiver and owes
/// its Cancel: no chunk of it lands.
#[test]
fn a_stream_opened_at_a_closed_slot_reserves_nothing() {
    let mut streams = StreamBudget::new(1);
    let empty = streams.bytes();
    let taken = streams.take().expect("an entry is free");
    let open = streams.open(taken, stream(1 << 16), PRODUCER, false);
    assert_eq!(streams.bytes(), empty, "closed-slot-receiver: reserved for no reader");
    let step = streams.owed_step(open.index(), false).expect("a step is owed");
    assert_eq!(step.action, StreamAction::Cancel);
    streams.staged(open.index());
    assert!(streams.deliver(open.index(), (stream(1 << 16), 0), StreamResult::Cancelled));
    streams.close(open);
    assert_eq!(streams.bytes(), empty);
}

/// The entry's own test: a result whose stream or sequence is not the step
/// out, one for another entry, or one that arrives with no step out, moves
/// nothing.
#[test]
fn a_result_of_no_step_out_moves_nothing() {
    let mut streams = StreamBudget::new(2);
    let id = stream(1 << 16);
    let taken = streams.take().expect("free");
    let index = taken.index;
    assert!(!streams.deliver(index, (id, 0), StreamResult::Stale), "reserved: no step out");
    let entry = streams.open(taken, id, PRODUCER, true);
    assert!(!streams.deliver(index, (id, 0), StreamResult::Stale), "idle: no step out");
    let other = opened(&mut streams, 2 << 16);
    let _ = stage(&mut streams, &entry);
    assert!(!streams.deliver(index, (stream(2 << 16), 0), chunk(false, b"x")), "another stream");
    assert!(!streams.deliver(index, (id, 1), chunk(false, b"x")), "another sequence");
    assert!(!streams.deliver(other.index(), (id, 0), chunk(false, b"x")), "another entry");
    assert_eq!(streams.stands(&entry), Some(Stands::Out));
    assert!(streams.receiver(&entry).is_empty(), "nothing was copied");
    let released = Landed::Released(ReleaseCause::Capacity);
    assert!(streams.deliver(index, (id, 0), StreamResult::Released(ReleaseCause::Capacity)));
    assert!(!streams.deliver(index, (id, 0), StreamResult::Stale), "a duplicate");
    assert_eq!(streams.stands(&entry), Some(Stands::Landed(released)));
    streams.close(entry);
}

/// What an entry's next step asks: a Next at a slot that sends, a Cancel at
/// one that cannot and for a page that broke, read as it is staged.
#[test]
fn an_owed_step_is_a_cancel_once_its_slot_or_its_page_is_gone() {
    let mut streams = StreamBudget::new(1);
    let entry = opened(&mut streams, 1 << 16);
    let action = |streams: &StreamBudget, sends| {
        streams.owed_step(entry.index(), sends).map(|step| step.action)
    };
    assert_eq!(action(&streams, true), Some(StreamAction::Next));
    assert_eq!(action(&streams, false), Some(StreamAction::Cancel), "a closed slot");
    #[cfg(feature = "query")]
    {
        streams.cancel(&entry);
        assert_eq!(action(&streams, true), Some(StreamAction::Cancel), "a page that broke");
    }
    streams.staged(entry.index());
    assert_eq!(action(&streams, true), None, "one step out a stream");
}

/// An orphan's entry returns at its Cancel's result, with no relay
/// (ADR-0249 D5).
#[test]
fn an_orphans_entry_returns_at_its_terminal_result() {
    let mut streams = StreamBudget::new(1);
    let index = opened(&mut streams, 1 << 16).index();
    assert_eq!(streams.owed_orphan(), None, "a stream with a waiter is its relay's");
    streams.orphan(index);
    assert_eq!(streams.owed_orphan(), Some((index, PRODUCER)));
    let step = streams.owed_step(index, true).expect("a step is owed");
    assert_eq!(step.action, StreamAction::Cancel, "nothing reads an orphan");
    streams.staged(index);
    assert_eq!((streams.owed_orphan(), streams.out()), (None, 1), "its Cancel is out");
    assert!(streams.deliver(index, (stream(1 << 16), 0), StreamResult::Cancelled));
    assert_eq!(streams.out(), 0, "the budget is whole");
}
