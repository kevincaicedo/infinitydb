//! What an idle cell's iteration asks of the allocator, whatever its connections: a buffer made
//! and freed each iteration, a word a connection long, leaves the heap's top written, and the next
//! accept reserves its queue there, 32 KiB that nothing else writes (ADR-0229 D7). So each idle
//! connection held its reserve resident, 25 KiB of it at 5,000 connections. The oracle is the
//! thread's count of bytes requested, the same at one connection as at 512.
#![cfg(feature = "doc")]

use inf_alloc::CountingAllocator;
use inf_server::BenchRig;

#[global_allocator]
static ALLOC: CountingAllocator = CountingAllocator::new();

const ITERATIONS: usize = 16;

#[test]
fn an_idle_iteration_requests_no_byte_a_connection() {
    let mut rig = BenchRig::new();
    let mut requested = |connections: core::ops::Range<i32>| {
        connections.for_each(|n| rig.accept(100 + n));
        rig.rounds(ITERATIONS);
        let before = ALLOC.thread_bytes();
        rig.rounds(ITERATIONS);
        ALLOC.thread_bytes() - before
    };
    let one = requested(0..1);
    let many = requested(1..512);
    assert_eq!(many, one, "idle-iteration: bytes requested over {ITERATIONS} iterations");
}
