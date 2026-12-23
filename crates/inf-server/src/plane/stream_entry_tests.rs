use core::num::NonZeroU64;

use inf_fabric::limits::REPLY_CHUNK_BYTES_MAX;
use inf_fabric::{Chunk, FabricToken, ReleaseCause, StreamId, StreamResult};

use inf_fabric::StreamAction;
use inf_foundation::CellId;

use super::{EntryIndex, Landed, OpenEntry, Owes, Stands, StreamBudget};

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
    let (entry, owes) = streams.open(taken, stream(generation), PRODUCER, true);
    assert_eq!(owes, Owes(Some(PRODUCER)), "a stream opens owing its first step");
    entry
}

/// The step the entry owes at a slot that sends, staged.
fn stage(streams: &mut StreamBudget, entry: &OpenEntry) -> (u64, StreamAction) {
    let step = streams.owed_step(entry.index(), true).expect("a step is owed");
    streams.staged(entry.index(), step);
    (step.sequence, step.action)
}

/// Whether a result, read at a slot that sends, was the entry's step out.
fn lands(
    streams: &mut StreamBudget,
    index: EntryIndex,
    step: (StreamId, u64),
    result: StreamResult<'_>,
) -> bool {
    streams.deliver(index, step, result, true).is_some()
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
    assert!(lands(&mut streams, one.index(), (stream(1 << 16), 0), chunk(false, &bytes)));
    assert_eq!(streams.bytes(), open, "a whole chunk lands with no growth");
    assert_eq!(streams.receiver(&one), &bytes[..]);
    assert_eq!(streams.receiver(&other), b"", "it landed at its own entry");
    streams.copied(&one, false);
    assert_eq!(streams.bytes(), open - REPLY_CHUNK_BYTES_MAX, "freed as its charge moved");
    assert_eq!(streams.sent(&one, true), Owes(Some(PRODUCER)), "the next step is owed");
    assert_eq!(streams.bytes(), open, "allocated again before the next step");
    assert_eq!(stage(&mut streams, &one), (1, StreamAction::Next), "the next sequence");
    assert!(lands(&mut streams, one.index(), (stream(1 << 16), 1), chunk(true, b"end")));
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
    let (open, _) = streams.open(taken, stream(1 << 16), PRODUCER, false);
    assert_eq!(streams.bytes(), empty, "closed-slot-receiver: reserved for no reader");
    let step = streams.owed_step(open.index(), false).expect("a step is owed");
    assert_eq!(step.action, StreamAction::Cancel);
    streams.staged(open.index(), step);
    assert!(lands(&mut streams, open.index(), (stream(1 << 16), 0), StreamResult::Cancelled));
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
    assert!(!lands(&mut streams, index, (id, 0), StreamResult::Stale), "reserved: no step out");
    let (entry, _) = streams.open(taken, id, PRODUCER, true);
    assert!(!lands(&mut streams, index, (id, 0), StreamResult::Stale), "idle: no step out");
    let other = opened(&mut streams, 2 << 16);
    let _ = stage(&mut streams, &entry);
    assert!(
        !lands(&mut streams, index, (stream(2 << 16), 0), chunk(false, b"x")),
        "another stream"
    );
    assert!(!lands(&mut streams, index, (id, 1), chunk(false, b"x")), "another sequence");
    assert!(!lands(&mut streams, other.index(), (id, 0), chunk(false, b"x")), "another entry");
    assert_eq!(streams.stands(&entry), Some(Stands::Out));
    assert!(streams.receiver(&entry).is_empty(), "nothing was copied");
    let released = Landed::Released(ReleaseCause::Capacity);
    assert!(lands(&mut streams, index, (id, 0), StreamResult::Released(ReleaseCause::Capacity)));
    assert!(!lands(&mut streams, index, (id, 0), StreamResult::Stale), "a duplicate");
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
    let step = streams.owed_step(entry.index(), true).expect("a step is owed");
    streams.staged(entry.index(), step);
    assert_eq!(action(&streams, true), None, "one step out a stream");
    assert_eq!(action(&streams, false), None, "a close waits for the step out");
}

/// An orphan's entry returns at its Cancel's result, with no relay
/// (ADR-0249 D5).
#[test]
fn an_orphans_entry_returns_at_its_terminal_result() {
    let mut streams = StreamBudget::new(1);
    let index = opened(&mut streams, 1 << 16).index();
    streams.orphan(index);
    let step = streams.owed_step(index, true).expect("a step is owed");
    assert_eq!(step.action, StreamAction::Cancel, "nothing reads an orphan");
    streams.staged(index, step);
    assert_eq!(streams.out(), 1, "its Cancel is out");
    assert!(lands(&mut streams, index, (stream(1 << 16), 0), StreamResult::Cancelled));
    assert_eq!(streams.out(), 0, "the budget is whole");
}

/// A chunk that lands for an orphan, its Next staged before its waiter was dropped, is dropped, and
/// the entry owes its Cancel at once: nothing relays it.
#[test]
fn an_orphans_chunk_owes_its_cancel() {
    let mut streams = StreamBudget::new(1);
    let entry = opened(&mut streams, 1 << 16);
    let index = entry.index();
    streams.orphan(index);
    let step = streams.owed_step(index, true).expect("a step is owed");
    streams.staged(index, step);
    let owes = streams.deliver(index, (stream(1 << 16), 0), chunk(false, b"x"), true);
    assert_eq!(owes, Some(Owes(Some(PRODUCER))), "orphan-uncancelled");
    let step = streams.owed_step(index, true).expect("a step is owed");
    assert_eq!((step.sequence, step.action), (1, StreamAction::Cancel));
}

/// A slot that sends no more owes the Cancel of each of its streams with no step out (ADR-0249 D4,
/// D5): over a first step not yet staged, a chunk that waits its turn and one whose bytes are in
/// `out`, each under the sequence its next step carries, its receiver freed as the Cancel is
/// staged. One with its step out owes it at that step's result, and one that ended owes none.
#[test]
fn a_close_owes_a_cancel_for_each_stream_with_no_step_out() {
    let mut streams = StreamBudget::new(6);
    let producers = [2u16, 3, 4, 5, 6].map(CellId);
    let mut entries = producers.map(|producer| {
        let taken = streams.take().expect("an entry is free");
        streams.open(taken, stream(u64::from(producer.0) << 16), producer, true).0
    });
    let id = |at: usize| stream(u64::from(producers[at].0) << 16);
    for entry in &entries[1..] {
        assert_eq!(stage(&mut streams, entry), (0, StreamAction::Next));
    }
    for (at, last) in [(1, false), (2, false), (4, true)] {
        assert!(lands(&mut streams, entries[at].index(), (id(at), 0), chunk(last, b"bytes")));
    }
    streams.copied(&entries[2], true);
    let owed = |streams: &StreamBudget| {
        streams.owed_at_close().filter_map(|owes| owes.producer()).collect::<Vec<_>>()
    };
    let close = owed(&streams);
    assert_eq!(close, producers[..3], "idle, waiting its turn, in `out`; not out, not ended");
    assert!(!streams.wants_step(producers[1], true), "a slot that sends owes no Cancel");
    let before = streams.bytes();
    for (at, sequence) in [(0, 0), (1, 1), (2, 1)] {
        let (index, step) = streams.next_step(producers[at], false).expect("a Cancel is owed");
        assert_eq!((index, step.sequence), (entries[at].index(), sequence));
        assert_eq!((step.stream, step.action), (id(at), StreamAction::Cancel));
        streams.staged(index, step);
        assert_eq!(streams.stands(&entries[at]), Some(Stands::Out));
    }
    assert_eq!(streams.bytes(), before - 2 * REPLY_CHUNK_BYTES_MAX, "a dropped chunk's receiver");
    let at_result = streams.deliver(entries[3].index(), (id(3), 0), chunk(false, b"x"), false);
    assert_eq!(at_result, Some(Owes(Some(producers[3]))), "owed at its step's result");
    entries.reverse();
    assert_eq!(owed(&streams), [producers[3]]);
}

/// A connection's turns go round its entries toward one producer: a stream that owes a step again
/// as its last one lands steps after every other of its connection, and none for another producer.
#[test]
fn a_connections_turns_go_round_its_streams() {
    let mut streams = StreamBudget::new(4);
    let far = streams.take().expect("an entry is free");
    let (far, _) = streams.open(far, stream(9 << 16), CellId(2), true);
    let entries = [1u64, 2, 3].map(|generation| opened(&mut streams, generation << 16));
    let mut turns = Vec::new();
    for _ in 0..6 {
        let (index, step) = streams.next_step(PRODUCER, true).expect("each owes a step");
        let at = entries.iter().position(|entry| entry.index() == index).expect("of this producer");
        turns.push(at);
        streams.staged(index, step);
        let result = chunk(false, b"x");
        assert!(lands(&mut streams, index, (step.stream, step.sequence), result));
        let _ = streams.dropped(&entries[at], false);
    }
    let lap = [turns[0], turns[1], turns[2]];
    let mut each = lap;
    each.sort_unstable();
    assert_eq!(each, [0, 1, 2], "own-stream-starved: {turns:?}");
    assert_eq!(turns[3..], lap, "the same order each lap");
    let (index, _) = streams.next_step(CellId(2), true).expect("the other producer's");
    assert_eq!(index, far.index());
}
