use core::num::NonZeroU64;

use inf_fabric::limits::REPLY_CHUNK_BYTES_MAX;
use inf_fabric::{Chunk, FabricToken, ReleaseCause, StreamId, StreamResult};

use super::{CloseOwes, ConsumerStreams, Landed, close_action};

fn stream(generation: u64) -> StreamId {
    StreamId {
        request_token: FabricToken(7),
        owner_generation: NonZeroU64::new(generation).expect("nonzero"),
    }
}

fn chunk(last: bool, bytes: &[u8]) -> StreamResult<'_> {
    StreamResult::Chunk(Chunk::new(last, bytes).expect("a chunk's shape"))
}

/// One entry a connection: a remote op takes it before its send, no second
/// op takes it while it is out, and a first outcome that is no stream gives
/// it back with nothing allocated.
#[test]
fn one_op_takes_the_entry_until_it_returns() {
    let mut streams = ConsumerStreams::new();
    let empty = streams.bytes();
    let taken = streams.take().expect("a free entry is taken");
    assert!(streams.out(), "the pump dispatches nothing more while it is out");
    assert!(streams.take().is_none(), "a second op finds the entry out");
    streams.give_back(taken);
    assert!(!streams.out());
    assert_eq!(streams.bytes(), empty, "an inline outcome allocates no receiver");
}

/// The receiver is reserved to one chunk before sequence 0 and counted in
/// the connection's bytes; a chunk lands in it without growing it; it is
/// freed when the entry returns.
#[test]
fn the_receiver_is_one_chunk_reserved_at_the_open_and_freed_at_the_return() {
    let mut streams = ConsumerStreams::new();
    let empty = streams.bytes();
    let taken = streams.take().expect("free");
    streams.open(&taken, stream(1 << 16));
    let open = streams.bytes();
    assert!(open >= empty + REPLY_CHUNK_BYTES_MAX, "the receiver is counted from the open");
    let (id, sequence) = streams.pull().expect("an idle stream stages its first step");
    assert_eq!((id, sequence), (stream(1 << 16), 0));
    let bytes = vec![b'x'; REPLY_CHUNK_BYTES_MAX];
    assert!(streams.deliver(id, 0, chunk(false, &bytes)));
    assert_eq!(streams.bytes(), open, "a whole chunk lands with no growth");
    assert_eq!(streams.receiver(), &bytes[..]);
    streams.consume();
    assert_eq!(streams.pull(), Some((id, 1)), "the next step carries the next sequence");
    assert!(streams.deliver(id, 1, chunk(true, b"end")));
    assert_eq!(streams.landed(), Some(Landed::Chunk { last: true }));
    streams.give_back(taken);
    assert_eq!(streams.bytes(), empty, "the receiver is freed with the entry");
}

/// The entry's own test: a result whose stream or sequence is not the step
/// out, or one that arrives with no step out, moves nothing.
#[test]
fn a_result_of_no_step_out_moves_nothing() {
    let mut streams = ConsumerStreams::new();
    let taken = streams.take().expect("free");
    assert!(!streams.deliver(stream(1 << 16), 0, StreamResult::Stale), "reserved: no step out");
    streams.open(&taken, stream(1 << 16));
    assert!(!streams.deliver(stream(1 << 16), 0, StreamResult::Stale), "idle: no step out");
    let (id, _) = streams.pull().expect("idle");
    assert!(!streams.deliver(stream(2 << 16), 0, chunk(false, b"x")), "another stream");
    assert!(!streams.deliver(id, 1, chunk(false, b"x")), "another sequence");
    assert_eq!(streams.landed(), None);
    assert!(streams.receiver().is_empty(), "nothing was copied");
    assert!(streams.deliver(id, 0, StreamResult::Released(ReleaseCause::Capacity)));
    assert!(!streams.deliver(id, 0, StreamResult::Stale), "a duplicate finds no step out");
    assert_eq!(streams.landed(), Some(Landed::Released(ReleaseCause::Capacity)));
    streams.give_back(taken);
}

/// A step that did not stage leaves the stream Idle at the same sequence.
#[test]
fn an_unstaged_step_keeps_its_sequence() {
    let mut streams = ConsumerStreams::new();
    let taken = streams.take().expect("free");
    streams.open(&taken, stream(1 << 16));
    let first = streams.pull();
    streams.unpull();
    assert_eq!(streams.pull(), first);
    assert!(streams.deliver(stream(1 << 16), 0, StreamResult::Cancelled));
    streams.give_back(taken);
}

/// A close owes a Cancel from every open state but the stream's end
/// (ADR-0229 D5, *Disconnect*): Idle, Full and a step's result not yet read.
#[test]
fn a_close_owes_the_cancel_until_the_stream_ends() {
    assert_eq!(close_action(None), CloseOwes::Cancel, "idle, or pulling once its result is read");
    assert_eq!(close_action(Some(Landed::Chunk { last: false })), CloseOwes::Cancel, "full");
    for ended in [
        Landed::Chunk { last: true },
        Landed::Cancelled,
        Landed::Stale,
        Landed::Released(ReleaseCause::Changed),
    ] {
        assert_eq!(close_action(Some(ended)), CloseOwes::Nothing, "{ended:?}");
    }
}
