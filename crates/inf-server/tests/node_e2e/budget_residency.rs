//! What a tiered namespace keeps in memory: what its budget holds, not the
//! mutable part alone (ADR-0053 D1). The head follows the flush once the
//! committed window comes within a slice of the budget, and no earlier.

// nextest-stall-default: `tiered_ns_create` states the bound, `hang::STALL_MS`,
// so no write of this file parks under the default.

use super::*;

const MIB: u64 = 1 << 20;
/// The namespace's budget and the release step it is let go by.
const BUDGET: u64 = 16 * MIB;
const SLICE: u64 = MIB;
/// 6 MiB of values: past the 4 MiB the budget keeps mutable, so the first are
/// flushed, and with one rewrite of each still under the budget less a slice.
const KEYS: usize = 1_536;
const VALUE: usize = 4 << 10;

fn set(c: &mut TcpStream, i: usize, tag: u8) {
    c.write_all(&cmd(&[b"SET", format!("k:{i:05}").as_bytes(), &[tag; VALUE]])).expect("write");
    read_exactly(c, b"+OK\r\n");
}

fn cold_reads(c: &mut TcpStream) -> u64 {
    scrape_u64(c, b"persistence", "io_budget_ops_cold_read_foreground:")
}

fn wait_flushed(c: &mut TcpStream, least: u64) {
    let deadline = hang::Deadline::hang("the flush of the records past the mutable part");
    while scrape_u64(c, b"tiering", "tiering_flush_confirmed_bytes:") < least {
        deadline.check(|| format!("under {least} bytes are flushed"));
        #[allow(clippy::disallowed_methods)] // test harness thread, not cell code
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_record_the_budget_holds_is_read_from_memory() {
    let dir = temp_data_dir("tiered-budget-residency");
    let node = Node::start_durable(1, &dir);
    let mut c = node.connect();
    let create: &[&[u8]] = &[b"FSYNC", b"everysec", b"MEM-BUDGET", b"16mb"];
    c.write_all(&tiered_ns_create(b"t", create)).expect("write");
    read_exactly(&mut c, b"+OK\r\n");
    c.write_all(&cmd(&[b"INF.NS", b"USE", b"t"])).expect("write");
    read_exactly(&mut c, b"+OK\r\n");
    (0..KEYS).for_each(|i| set(&mut c, i, b'a'));
    wait_flushed(&mut c, MIB);

    // The first keys written are flushed, and the budget holds them all.
    (0..KEYS).for_each(|i| set(&mut c, i, b'b'));
    assert_eq!(cold_reads(&mut c), 0, "a write read a record the budget holds from the disk");
    let let_go = scrape_u64(&mut c, b"tiering", "tiering_region_decommit_pages:");
    assert_eq!(let_go, 0, "pages were let go under the budget");

    // Past the budget the oldest go, and what stays is the budget's.
    for i in KEYS..4 * KEYS {
        set(&mut c, i, b'c');
        if i % 64 != 0 {
            continue;
        }
        let committed = scrape_u64(&mut c, b"tiering", "tiering_committed_bytes:");
        assert!(committed <= BUDGET + SLICE, "{committed} bytes are committed");
    }
    let let_go = scrape_u64(&mut c, b"tiering", "tiering_region_decommit_pages:");
    assert!(let_go > 0, "VACUOUS: the budget was never full");
    let before = cold_reads(&mut c);
    set(&mut c, 0, b'd');
    assert_eq!(cold_reads(&mut c), before + 1, "the oldest record was not let go");
    let committed = scrape_u64(&mut c, b"tiering", "tiering_committed_bytes:");
    assert!(committed > BUDGET / 2, "{committed} bytes: the namespace keeps a part of its budget");
    drop(c);
    node.stop();
    std::fs::remove_dir_all(&dir).ok();
}
