//! What a command asks of the allocator for its reply's receiver (ADR-0249
//! D8): nothing, since a receiver is a count until a reply or a stream fills
//! it. The oracle is the thread's count of bytes requested, over commands
//! whose replies fit the output block the connection keeps. What a message
//! asks past its subscriber's block: nothing, by the thread's count of
//! requests.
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

/// Subscribers of one channel, and the messages of one pipeline, which leave
/// each subscriber's output together.
const SUBSCRIBERS: i32 = 8;
const MESSAGES: usize = 32;

/// Requests the allocator may see for these deliveries: one for four. A block
/// made and grown as they enter asks two or three times a subscriber.
const REQUESTS_MAX: u64 = SUBSCRIBERS as u64 * MESSAGES as u64 / 4;

/// A message is copied into its subscriber's block, charged and judged, with
/// no allocation of its own (ADR-0249 D8, D10): beside what the same publishes
/// request with nobody to hear them, the blocks' own growth alone.
#[test]
fn a_message_requests_nothing_past_its_block() {
    let mut rig = BenchRig::new();
    rig.accept(CLIENT);
    let subscribers = || CLIENT + 1..=CLIENT + SUBSCRIBERS;
    for fd in subscribers() {
        rig.accept(fd);
        rig.send(fd, b"*2\r\n$9\r\nSUBSCRIBE\r\n$2\r\nch\r\n");
        rig.rounds(4);
        assert_eq!(rig.take_written(fd), b"*3\r\n$9\r\nsubscribe\r\n$2\r\nch\r\n:1\r\n");
    }
    let message = b"*3\r\n$7\r\nmessage\r\n$2\r\nch\r\n$2\r\nvv\r\n";
    let mut requests = |channel: &str, heard: usize| {
        let publish = format!("*3\r\n$7\r\nPUBLISH\r\n$2\r\n{channel}\r\n$2\r\nvv\r\n");
        let mut requests = 0;
        // The first pass makes the scratch the second reuses.
        for _ in 0..2 {
            rig.send(CLIENT, publish.repeat(MESSAGES).as_bytes());
            let before = ALLOC.thread_allocations();
            rig.rounds(4);
            requests = ALLOC.thread_allocations() - before;
            let count = format!(":{heard}\r\n").repeat(MESSAGES);
            assert_eq!(rig.take_written(CLIENT), count.as_bytes());
            let want = if heard > 0 { message.repeat(MESSAGES) } else { Vec::new() };
            for fd in subscribers() {
                assert_eq!(rig.take_written(fd), want);
            }
        }
        requests
    };
    let (alone, delivered) = (requests("no", 0), requests("ch", SUBSCRIBERS as usize));
    assert!(
        delivered < alone + REQUESTS_MAX,
        "message-allocated: 256 deliveries made {delivered} requests of the allocator, {alone} \
         without them, past {REQUESTS_MAX} more"
    );
}
