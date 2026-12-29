//! What a write reads of the cold record it displaces: its head alone, one or
//! two frames, when the answer needs none of the old value; the whole of it
//! when it does.

// nextest-stall-default: `tiered_ns_create` states the bound, `hang::STALL_MS`,
// so no write of this file parks under the default.

use super::*;

/// A tier frame on the device.
const FRAME: u64 = 4096;
/// Keys the test fills: about 6.5 MB against a 3 MB budget.
const KEYS: usize = 1_200;

/// A key of the format's longest, so its head often spans two frames.
fn key(i: usize) -> Vec<u8> {
    let mut key = format!("k:{i:05}:").into_bytes();
    key.resize(255, b'k');
    key
}

/// A value past one frame and below the blob threshold: a whole record spans
/// two frames at least.
fn value(i: usize, tag: u8) -> Vec<u8> {
    let mut value = format!("{i}:").into_bytes();
    value.resize(5 << 10, tag);
    value
}

/// Device reads and their bytes since the boot, of the commands' own reads.
fn cold_reads(c: &mut TcpStream) -> (u64, u64) {
    let read = |c: &mut TcpStream, field| scrape_u64(c, b"persistence", field);
    (
        read(c, "io_budget_ops_cold_read_foreground:"),
        read(c, "io_budget_bytes_cold_read_foreground:"),
    )
}

/// Runs `each` over `keys` and answers the reads it made and their bytes.
fn reads_of(
    c: &mut TcpStream,
    keys: core::ops::Range<usize>,
    mut each: impl FnMut(&mut TcpStream, usize),
) -> (u64, u64) {
    let before = cold_reads(c);
    keys.for_each(|i| each(c, i));
    let after = cold_reads(c);
    (after.0 - before.0, after.1 - before.1)
}

fn expect_value(c: &mut TcpStream, i: usize, tag: u8) {
    let value = value(i, tag);
    let mut bulk = format!("${}\r\n", value.len()).into_bytes();
    bulk.extend_from_slice(&value);
    bulk.extend_from_slice(b"\r\n");
    read_exactly(c, &bulk);
}

#[test]
fn a_write_that_needs_no_old_value_reads_a_cold_records_head_alone() {
    let dir = temp_data_dir("tiered-cold-head");
    let node = Node::start_durable(1, &dir);
    let mut c = node.connect();
    let create: &[&[u8]] = &[b"FSYNC", b"everysec", b"MEM-BUDGET", b"3mb"];
    c.write_all(&tiered_ns_create(b"t", create)).expect("write");
    read_exactly(&mut c, b"+OK\r\n");
    c.write_all(&cmd(&[b"INF.NS", b"USE", b"t"])).expect("write");
    read_exactly(&mut c, b"+OK\r\n");
    for i in 0..KEYS {
        c.write_all(&cmd(&[b"SET", &key(i), &value(i, b'a')])).expect("write");
        read_exactly(&mut c, b"+OK\r\n");
    }
    wait_demoted(&mut c, 2 << 20);

    // The first keys written are the first demoted: each write below meets a
    // cold record, reads it once, and reads its head alone.
    let set = reads_of(&mut c, 0..100, |c, i| {
        c.write_all(&cmd(&[b"SET", &key(i), &value(i, b'b')])).expect("write");
        read_exactly(c, b"+OK\r\n");
    });
    assert_eq!(set.0, 100, "each overwrite read its cold record once");
    assert!(set.1 <= set.0 * 2 * FRAME, "an overwrite read past the head: {set:?}");
    let del = reads_of(&mut c, 100..200, |c, i| {
        c.write_all(&cmd(&[b"DEL", &key(i)])).expect("write");
        read_exactly(c, b":1\r\n");
    });
    assert_eq!(del.0, 100, "each delete read its cold record once");
    assert!(del.1 <= del.0 * 2 * FRAME, "a delete read past the head: {del:?}");

    // One whose reply is the old value reads the whole record.
    let get = reads_of(&mut c, 200..250, |c, i| {
        c.write_all(&cmd(&[b"SET", &key(i), &value(i, b'c'), b"GET"])).expect("write");
        expect_value(c, i, b'a');
    });
    assert_eq!(get.0, 50, "each read its cold record once");
    assert!(get.1 > get.0 * 2 * FRAME, "the arm that needs the value read a head: {get:?}");

    for (i, tag) in (0..100).map(|i| (i, b'b')).chain((200..250).map(|i| (i, b'c'))) {
        c.write_all(&cmd(&[b"GET", &key(i)])).expect("write");
        expect_value(&mut c, i, tag);
    }
    for i in 100..200 {
        c.write_all(&cmd(&[b"GET", &key(i)])).expect("write");
        read_exactly(&mut c, b"$-1\r\n");
    }
    drop(c);
    node.stop();
    std::fs::remove_dir_all(&dir).ok();
}
