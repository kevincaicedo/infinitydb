//! What an idle connection keeps resident: a page of the reserve its queue takes at the accept
//! (ADR-0229 D7), whatever the heap wrote there before. Each accept here follows a 64 KiB buffer
//! written and freed, as a client's value leaves the heap, so the next reserve lies over written
//! pages; one that kept them held 33 KiB of them. The oracle is the kernel's own account of this
//! process, which is why the test is the one test of its binary: no neighbour's allocation is in
//! the reading. Huge pages are left out: the kernel builds one over a heap by its own setting.
#![cfg(all(feature = "doc", target_os = "linux"))]
#![allow(
    clippy::disallowed_methods,
    reason = "test-only: the kernel's account of this process, outside cell code (ADR-0144 D5)"
)]

use inf_server::BenchRig;

const CONNECTIONS: u64 = 512;
const VALUE_BYTES: usize = 64 * 1024;
/// The most one idle connection may keep resident, its whole state included.
const RESIDENT_BYTES_MAX: u64 = 8 * 1024;

/// This process's anonymous bytes in host pages, those in huge pages left out.
fn anonymous_bytes() -> u64 {
    let rollup = std::fs::read_to_string("/proc/self/smaps_rollup").expect("this process's maps");
    let kib = |field: &str| -> u64 {
        let line = rollup.lines().find(|line| line.starts_with(field)).expect(field);
        line.split_whitespace().nth(1).expect("a size").parse().expect("in kB")
    };
    (kib("Anonymous:") - kib("AnonHugePages:")) * 1024
}

#[test]
fn an_idle_connection_holds_a_page_of_its_reserve() {
    let mut rig = BenchRig::new();
    let before = anonymous_bytes();
    for connection in 0..CONNECTIONS {
        rig.accept(100 + i32::try_from(connection).expect("a descriptor"));
        std::hint::black_box(vec![b'v'; VALUE_BYTES]);
    }
    let held = anonymous_bytes().saturating_sub(before) / CONNECTIONS;
    assert!(held <= RESIDENT_BYTES_MAX, "reserve-resident: {held} B a connection");
}
