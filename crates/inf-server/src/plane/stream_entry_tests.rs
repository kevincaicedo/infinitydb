use core::num::NonZeroU64;

use inf_fabric::limits::REPLY_CHUNK_BYTES_MAX;
use inf_fabric::{Chunk, FabricToken, ReleaseCause, StreamId, StreamResult};

use inf_fabric::StreamAction;
use inf_foundation::CellId;

use super::{At, EntryIndex, Landed, OpenEntry, Owes, StallMs, Stands, StreamBudget};

/// The producer of every stream here.
const PRODUCER: CellId = CellId(1);

fn stream(generation: u64) -> StreamId {
    StreamId {
        request_token: FabricToken(7),
        owner_generation: NonZeroU64::new(generation).expect("nonzero"),
    }
}

/// A result read at a slot that sends, and at one that does not, at the stall
/// clock's start.
const SENDS: At = At { sends: true, stall: StallMs::new(0) };
const CLOSED: At = At { sends: false, stall: StallMs::new(0) };

fn chunk(last: bool, bytes: &[u8]) -> StreamResult<'_> {
    StreamResult::Chunk(Chunk::new(last, bytes).expect("a chunk's shape"))
}

/// Opens a stream on a budget's next entry, its slot able to send.
fn opened(streams: &mut StreamBudget, generation: u64) -> OpenEntry {
    let taken = streams.take().expect("an entry is free");
    let (entry, owes) = streams.open(taken, stream(generation), PRODUCER, true);
    assert_eq!(owes.told(), Some(PRODUCER), "a stream opens owing its first step");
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
    streams.deliver(index, step, result, SENDS).map(Owes::told).is_some()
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
    assert_eq!(streams.sent(&one, true).told(), Some(PRODUCER), "the next step is owed");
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
    let (open, owes) = streams.open(taken, stream(1 << 16), PRODUCER, false);
    let _ = owes.told();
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
    let (entry, owes) = streams.open(taken, id, PRODUCER, true);
    let _ = owes.told();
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
    let owes = streams.deliver(index, (stream(1 << 16), 0), chunk(false, b"x"), SENDS);
    assert_eq!(owes.map(Owes::told), Some(Some(PRODUCER)), "orphan-uncancelled");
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
        let id = stream(u64::from(producer.0) << 16);
        let (entry, owes) = streams.open(taken, id, producer, true);
        let _ = owes.told();
        entry
    });
    let id = |at: usize| stream(u64::from(producers[at].0) << 16);
    for entry in &entries[1..] {
        assert_eq!(stage(&mut streams, entry), (0, StreamAction::Next));
    }
    for (at, last) in [(1, false), (2, false), (4, true)] {
        assert!(lands(&mut streams, entries[at].index(), (id(at), 0), chunk(last, b"bytes")));
    }
    streams.copied(&entries[2], true);
    let owed =
        |streams: &StreamBudget| streams.owed_at_close().filter_map(Owes::told).collect::<Vec<_>>();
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
    let at_result = streams.deliver(entries[3].index(), (id(3), 0), chunk(false, b"x"), CLOSED);
    assert_eq!(at_result.map(Owes::told), Some(Some(producers[3])), "owed at its step's result");
    entries.reverse();
    assert_eq!(owed(&streams), [producers[3]]);
}

/// A connection's turns go round its entries toward one producer: a stream that owes a step again
/// as its last one lands steps after every other of its connection, and none for another producer.
#[test]
fn a_connections_turns_go_round_its_streams() {
    let mut streams = StreamBudget::new(4);
    let far = streams.take().expect("an entry is free");
    let (far, owes) = streams.open(far, stream(9 << 16), CellId(2), true);
    let _ = owes.told();
    let entries = [1u64, 2, 3].map(|generation| opened(&mut streams, generation << 16));
    let mut turns = Vec::new();
    for _ in 0..6 {
        let (index, step) = streams.next_step(PRODUCER, true).expect("each owes a step");
        let at = entries.iter().position(|entry| entry.index() == index).expect("of this producer");
        turns.push(at);
        streams.staged(index, step);
        let result = chunk(false, b"x");
        assert!(lands(&mut streams, index, (step.stream, step.sequence), result));
        let _ = streams.dropped(&entries[at], false).told();
    }
    let lap = [turns[0], turns[1], turns[2]];
    let mut each = lap;
    each.sort_unstable();
    assert_eq!(each, [0, 1, 2], "own-stream-starved: {turns:?}");
    assert_eq!(turns[3..], lap, "the same order each lap");
    let (index, _) = streams.next_step(CellId(2), true).expect("the other producer's");
    assert_eq!(index, far.index());
}

/// What a result is read with at a slot that sends, `ms` on the stall clock.
fn sends_at(ms: u64) -> At {
    At { sends: true, stall: StallMs::new(ms) }
}

/// The producers a walk at `ms` wants a Keep of, on a slot whose client takes.
fn keeps_wanted(streams: &mut StreamBudget, ms: u64) -> Vec<CellId> {
    let mut wanted = Vec::new();
    if streams.keep_may_be_due(StallMs::new(ms)) {
        streams.want_keeps(StallMs::new(ms), |owes| wanted.extend(owes.told()));
    }
    wanted
}

/// A stream whose first chunk landed at the stall clock's start, more behind it.
fn waiting(streams: &mut StreamBudget, generation: u64) -> OpenEntry {
    let entry = opened(streams, generation);
    assert_eq!(stage(streams, &entry), (0, StreamAction::Next));
    let landed = streams.deliver(entry.index(), (stream(generation), 0), chunk(false, b"x"), SENDS);
    assert_eq!(landed.map(Owes::told), Some(None), "a chunk in hand asks for nothing");
    entry
}

/// A stream between two steps is due a Keep a period after its last answer,
/// not a millisecond before, once a period while its answers come, each for
/// the next sequence and moving nothing (ADR-0249 D9). A Next wanted
/// meanwhile takes the place of a Keep not yet staged.
#[test]
fn a_waiting_stream_is_due_a_keep_a_period_after_its_last_answer() {
    let mut streams = StreamBudget::new(2);
    let id = stream(1 << 16);
    let entry = waiting(&mut streams, 1 << 16);
    let index = entry.index();
    assert_eq!(keeps_wanted(&mut streams, 1_999), []);
    assert_eq!(keeps_wanted(&mut streams, 2_000), [PRODUCER]);
    assert_eq!(keeps_wanted(&mut streams, 2_001), [], "wanted once");
    assert_eq!(stage(&mut streams, &entry), (1, StreamAction::Keep), "the next sequence");
    assert_eq!(streams.receiver(&entry), b"x", "the chunk in hand stands");
    assert!(streams.owed_step(index, true).is_none(), "one step is out a stream");
    assert_eq!(keeps_wanted(&mut streams, 9_000), [], "a Keep out is not due another");
    let kept = streams.deliver(index, (id, 1), StreamResult::Kept, sends_at(9_500));
    assert_eq!(kept.map(Owes::told), Some(None));
    assert_eq!(keeps_wanted(&mut streams, 11_499), [], "its answer begins the next period");
    assert_eq!(keeps_wanted(&mut streams, 11_500), [PRODUCER]);
    streams.copied(&entry, true);
    assert_eq!(streams.owed_step(index, true).map(|step| step.action), Some(StreamAction::Keep));
    assert_eq!(streams.sent(&entry, true).told(), Some(PRODUCER));
    assert_eq!(stage(&mut streams, &entry), (1, StreamAction::Next), "in the Keep's place");
    let landed = streams.deliver(index, (id, 1), chunk(false, b"y"), sends_at(12_000));
    assert_eq!(landed.map(Owes::told), Some(None), "the Keep it replaced is not sent after it");
    streams.copied(&entry, true);
    assert_eq!(streams.sent(&entry, true).told(), Some(PRODUCER));
    assert_eq!(stage(&mut streams, &entry), (2, StreamAction::Next));
    assert!(lands(&mut streams, index, (id, 2), chunk(true, b"z")));
    assert_eq!(keeps_wanted(&mut streams, 60_000), [], "an ended stream is not kept");
    streams.close(entry);
}

/// A broken page's stream owes its Cancel, so its chunk waits to be dropped with no Keep (ADR-0249
/// D9), whether the page broke before the walk asked for one or after.
#[cfg(feature = "query")]
#[test]
fn a_broken_pages_stream_is_not_kept() {
    let mut streams = StreamBudget::new(2);
    let before = waiting(&mut streams, 1 << 16);
    streams.cancel(&before);
    assert_eq!(keeps_wanted(&mut streams, 2_000), [], "broken before the walk");
    let after = waiting(&mut streams, 2 << 16);
    assert_eq!(keeps_wanted(&mut streams, 2_000), [PRODUCER]);
    streams.cancel(&after);
    assert!(streams.owed_step(after.index(), true).is_none(), "broken after it");
    for entry in [before, after] {
        assert_eq!(streams.dropped(&entry, false).told(), Some(PRODUCER));
        assert_eq!(stage(&mut streams, &entry), (1, StreamAction::Cancel));
    }
}

/// The walk finds each stream of a connection at its own time, the earliest
/// first, and one with a step out or its last chunk in hand at none.
#[test]
fn each_waiting_stream_of_a_connection_is_kept_at_its_own_time() {
    let mut streams = StreamBudget::new(4);
    let ids = [1 << 16, 2 << 16, 3 << 16];
    let entries: Vec<_> = ids.map(|id| opened(&mut streams, id)).into();
    for (at, entry) in entries.iter().enumerate().take(2) {
        let _ = stage(&mut streams, entry);
        let answer = sends_at(700 * at as u64);
        let landed =
            streams.deliver(entry.index(), (stream(ids[at]), 0), chunk(false, b"x"), answer);
        assert!(landed.is_some());
    }
    let _ = stage(&mut streams, &entries[2]);
    let mut kept = Vec::new();
    for ms in 0..=4_700 {
        for _ in keeps_wanted(&mut streams, ms) {
            let (index, step) = streams.next_step(PRODUCER, true).expect("a Keep is owed");
            assert_eq!(step.action, StreamAction::Keep);
            streams.staged(index, step);
            let id = (step.stream, step.sequence);
            let answer = streams.deliver(index, id, StreamResult::Kept, sends_at(ms));
            assert_eq!(answer.map(Owes::told), Some(None));
            kept.push((ms, index));
        }
    }
    let [first, second] = [entries[0].index(), entries[1].index()];
    assert_eq!(kept, [(2_000, first), (2_700, second), (4_000, first), (4_700, second)]);
}

/// One walk asks each producer for its own stream, once: a Keep out is not wanted again at another
/// stream's time, and no walk is due before that time (ADR-0249 D9).
#[test]
fn a_walk_asks_every_producer_once() {
    let mut streams = StreamBudget::new(3);
    let producers = [2u16, 3, 4].map(CellId);
    let entries = producers.map(|producer| {
        let id = stream(u64::from(producer.0) << 16);
        let taken = streams.take().expect("an entry is free");
        let (entry, owes) = streams.open(taken, id, producer, true);
        let _ = owes.told();
        let _ = stage(&mut streams, &entry);
        let answer = sends_at(if producer == producers[2] { 500 } else { 0 });
        let landed = streams.deliver(entry.index(), (id, 0), chunk(false, b"x"), answer);
        assert_eq!(landed.map(Owes::told), Some(None));
        entry
    });
    assert_eq!(keeps_wanted(&mut streams, 2_000), producers[..2], "both are due");
    assert!(!streams.keep_may_be_due(StallMs::new(2_499)), "walked-again: the next is due later");
    for entry in &entries[..2] {
        assert_eq!(stage(&mut streams, entry), (1, StreamAction::Keep));
    }
    assert_eq!(keeps_wanted(&mut streams, 2_500), producers[2..], "keep-out-wanted-again");
}

/// A turn or a close that finds a Keep out waits for its answer, which owes
/// the step then: one step is out a stream (ADR-0249 D9).
#[test]
fn a_next_and_a_cancel_wait_for_a_keep_that_is_out() {
    for closes in [false, true] {
        let mut streams = StreamBudget::new(1);
        let id = stream(1 << 16);
        let entry = waiting(&mut streams, 1 << 16);
        assert_eq!(keeps_wanted(&mut streams, 2_000), [PRODUCER]);
        let _ = stage(&mut streams, &entry);
        assert_eq!(streams.owed_at_close().count(), 0, "a close waits for the Keep's answer");
        streams.copied(&entry, false);
        assert_eq!(streams.sent(&entry, !closes).told(), None, "a turn waits for it too");
        assert_eq!(streams.receivers_capacity() == 0, closes, "a slot that sends reads a chunk");
        assert_eq!(streams.stands(&entry), Some(Stands::Out));
        let at = At { sends: !closes, stall: StallMs::new(2_500) };
        let kept = streams.deliver(entry.index(), (id, 1), StreamResult::Kept, at);
        assert_eq!(
            kept.map(Owes::told),
            Some(Some(PRODUCER)),
            "the answer owes the step that waited"
        );
        let step = streams.owed_step(entry.index(), !closes).expect("owed");
        let action = if closes { StreamAction::Cancel } else { StreamAction::Next };
        assert_eq!((step.sequence, step.action), (1, action));
    }
}

/// A Keep's answer owes the step of its own stream, whichever stream was answered before it, and an
/// orphan's chunk its own Cancel.
#[test]
fn an_answer_owes_the_step_of_its_own_stream() {
    let mut streams = StreamBudget::new(2);
    let ids = [1 << 16, 2 << 16];
    let [waits, turned] = ids.map(|id| waiting(&mut streams, id));
    assert_eq!(keeps_wanted(&mut streams, 2_000), [PRODUCER; 2]);
    for entry in [&waits, &turned] {
        assert_eq!(stage(&mut streams, entry), (1, StreamAction::Keep));
    }
    streams.copied(&turned, true);
    assert_eq!(streams.sent(&turned, true).told(), None, "its Next waits the Keep's answer");
    let mut kept = |entry: &OpenEntry, id| {
        let answer = streams.deliver(entry.index(), (stream(id), 1), StreamResult::Kept, SENDS);
        answer.map(Owes::told)
    };
    assert_eq!(kept(&waits, ids[0]), Some(None), "its chunk waits: nothing is owed");
    assert_eq!(kept(&turned, ids[1]), Some(Some(PRODUCER)), "next-untold: its turn came");

    let mut streams = StreamBudget::new(2);
    let orphans = ids.map(|id| (id, opened(&mut streams, id).index()));
    for (id, index) in orphans {
        streams.orphan(index);
        let step = streams.owed_step(index, true).expect("a step is owed");
        streams.staged(index, step);
        let owes = streams.deliver(index, (stream(id), 0), chunk(false, b"x"), SENDS);
        assert_eq!(owes.map(Owes::told), Some(Some(PRODUCER)), "orphan-uncancelled: {id:#x}");
    }
}

/// A slot that sends no more owes a Cancel in place of a Keep it wanted.
#[test]
fn a_close_replaces_a_keep_not_yet_staged_by_the_cancel() {
    let mut streams = StreamBudget::new(1);
    let entry = waiting(&mut streams, 1 << 16);
    assert_eq!(keeps_wanted(&mut streams, 2_000), [PRODUCER]);
    let step = streams.owed_step(entry.index(), false).expect("a step is owed");
    assert_eq!((step.sequence, step.action), (1, StreamAction::Cancel));
    streams.staged(entry.index(), step);
    assert_eq!(streams.receiver(&entry), b"", "no client reads the chunk");
    assert!(lands(&mut streams, entry.index(), (stream(1 << 16), 1), StreamResult::Cancelled));
    assert_eq!(streams.stands(&entry), Some(Stands::Landed(Landed::Cancelled)));
}

/// A stream its producer lost, learned by a Keep, is read at its reply's turn
/// (ADR-0249 D4): with no byte of the reply in `out` the chunk that waits is
/// dropped for the error; with one, the loss is read once the chunk in hand
/// has left. A `Stale` reads as a cap's end. No step is owed after it.
#[test]
fn a_loss_a_keep_learned_waits_for_the_replys_turn() {
    let lost = |cause| Some(Stands::Landed(Landed::Released(cause)));
    let (capacity, changed) = (ReleaseCause::Capacity, ReleaseCause::Changed);
    for (result, cause) in [
        (StreamResult::Stale, capacity),
        (StreamResult::Released(capacity), capacity),
        (StreamResult::Released(changed), changed),
    ] {
        for (copied, left) in [(false, false), (true, false), (true, true)] {
            let mut streams = StreamBudget::new(1);
            let entry = waiting(&mut streams, 1 << 16);
            assert_eq!(keeps_wanted(&mut streams, 2_000), [PRODUCER]);
            let _ = stage(&mut streams, &entry);
            if copied {
                streams.copied(&entry, false);
            }
            if left {
                assert_eq!(streams.sent(&entry, true).told(), None);
            }
            assert!(lands(&mut streams, entry.index(), (stream(1 << 16), 1), result));
            assert_eq!(streams.owed_at_close().count(), 0, "a stream that is gone has no Cancel");
            if copied && !left {
                assert_eq!(streams.stands(&entry), Some(Stands::Sending), "the chunk leaves first");
                assert_eq!(streams.sent(&entry, true).told(), None);
            }
            assert_eq!(streams.stands(&entry), lost(cause), "copied {copied}, left {left}");
            assert_eq!(keeps_wanted(&mut streams, 60_000), []);
            assert_eq!(streams.receivers_capacity(), 0, "a stream that is gone lands no chunk");
            streams.close(entry);
        }
    }
}

/// Once a byte of the reply has left, a chunk that waits is the client's though its stream is gone:
/// the loss is read after it (ADR-0249 D4).
#[test]
fn a_loss_past_the_first_chunk_leaves_the_one_in_hand() {
    let mut streams = StreamBudget::new(1);
    let id = stream(1 << 16);
    let entry = waiting(&mut streams, 1 << 16);
    streams.copied(&entry, true);
    assert_eq!(streams.sent(&entry, true).told(), Some(PRODUCER));
    assert_eq!(stage(&mut streams, &entry), (1, StreamAction::Next));
    assert!(lands(&mut streams, entry.index(), (id, 1), chunk(false, b"y")));
    assert_eq!(keeps_wanted(&mut streams, 2_000), [PRODUCER]);
    assert_eq!(stage(&mut streams, &entry), (2, StreamAction::Keep));
    let released = StreamResult::Released(ReleaseCause::Capacity);
    assert!(lands(&mut streams, entry.index(), (id, 2), released));
    let in_hand = Some(Stands::Landed(Landed::Chunk { last: false }));
    assert_eq!((streams.stands(&entry), streams.receiver(&entry)), (in_hand, &b"y"[..]));
    streams.copied(&entry, true);
    assert_eq!(streams.sent(&entry, true).told(), None);
    let lost = Some(Stands::Landed(Landed::Released(ReleaseCause::Capacity)));
    assert_eq!(streams.stands(&entry), lost);
}

/// A result no step of the entry asked for moves nothing: a `Kept` for a Next,
/// a chunk for a Keep, and a Keep's answer of the chunk's own sequence.
#[test]
fn a_keeps_answer_is_matched_to_a_keep() {
    let mut streams = StreamBudget::new(1);
    let id = stream(1 << 16);
    let entry = opened(&mut streams, 1 << 16);
    let _ = stage(&mut streams, &entry);
    assert!(!lands(&mut streams, entry.index(), (id, 0), StreamResult::Kept), "a Next is out");
    assert_eq!(streams.stands(&entry), Some(Stands::Out));
    assert!(lands(&mut streams, entry.index(), (id, 0), chunk(false, b"x")));
    assert!(!lands(&mut streams, entry.index(), (id, 1), StreamResult::Kept), "none is out");
    assert_eq!(keeps_wanted(&mut streams, 2_000), [PRODUCER]);
    let _ = stage(&mut streams, &entry);
    for (sequence, stray) in
        [(1, chunk(false, b"y")), (1, StreamResult::Cancelled), (0, StreamResult::Kept)]
    {
        assert!(!lands(&mut streams, entry.index(), (id, sequence), stray));
    }
    assert!(lands(&mut streams, entry.index(), (id, 1), StreamResult::Kept), "the Keep's answer");
    assert!(!lands(&mut streams, entry.index(), (id, 1), StreamResult::Kept), "a duplicate");
}
