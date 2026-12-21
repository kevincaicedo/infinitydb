//! What a command asks of the allocator for its reply's receiver (ADR-0229
//! D8): nothing, since a receiver is a count until a reply or a stream fills
//! it. The oracle is the thread's count of bytes requested, over commands
//! whose replies fit the output block the connection keeps.
#![cfg(feature = "doc")]

use inf_alloc::CountingAllocator;
use inf_server::BenchRig;

#[global_allocator]
static ALLOC: CountingAllocator = CountingAllocator::new();

const CLIENT: i32 = 100;

/// Commands of one pipeline, within the account's 32 receivers.
const DEPTH: usize = 16;

/// A reply chunk, what one receiver counts.
const CHUNK: u64 = 65_536;

/// One command: far more than a small `GET` asks of the allocator, and a
/// 128th of a receiver.
const COMMAND_BYTES_MAX: u64 = CHUNK / 128;

#[test]
fn a_command_requests_no_byte_for_its_receiver() {
    let mut rig = BenchRig::new();
    rig.accept(CLIENT);
    rig.send(CLIENT, b"*3\r\n$3\r\nSET\r\n$1\r\nk\r\n$2\r\nvv\r\n");
    rig.rounds(4);
    assert_eq!(rig.take_written(CLIENT), b"+OK\r\n");
    let pipeline = b"*2\r\n$3\r\nGET\r\n$1\r\nk\r\n".repeat(DEPTH);
    let mut requested = 0;
    // The first pass makes the block and the scratch the second reuses.
    for _ in 0..2 {
        rig.send(CLIENT, &pipeline);
        let before = ALLOC.thread_bytes();
        rig.rounds(4);
        requested = ALLOC.thread_bytes() - before;
        assert_eq!(rig.take_written(CLIENT), b"$2\r\nvv\r\n".repeat(DEPTH));
    }
    let bound = COMMAND_BYTES_MAX * DEPTH as u64;
    assert!(
        requested < bound,
        "receiver-allocated: {DEPTH} GETs requested {requested} B of the allocator, past {bound} B"
    );
}
