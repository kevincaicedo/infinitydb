#![allow(
    clippy::disallowed_types,
    reason = "test-only: filesystem fixtures outside cell code (ADR-0144 D5)"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "test target: harness deadlines and stamps, not cell code"
)]
//! Records near a tiered namespace's budget, at the wire (ADR-0257): what an
//! operator reads of the longest inline record that the settings in force take
//! and of a tier file which a longer one holds (D1), and the writes behind
//! records that the head must pass whole (D4).
//!
//! A write that nothing gives room answers `-STALLED` at the namespace's
//! ceiling: that answer, and no time, is what turns a row of D4 red.
//!
//! No restart: `lowered_settings.rs` has the boots.
#![cfg(target_os = "linux")]

#[path = "support/hang.rs"]
mod hang;
#[path = "support/node.rs"]
mod node;
#[path = "support/resp_client.rs"]
mod resp_client;
#[path = "support/server.rs"]
mod server;

use resp_client::Client;
use server::{End, Server, data_root};

use std::time::Duration;

const MIB: usize = 1 << 20;

/// A node whose log stages a value of several MiB whole.
const LONG: [&str; 4] = ["--log-staging-mib", "32", "--segment-bytes", "134217728"];

/// How long a write waits for room at the tail, as `INF.NS` takes it.
type Stall<'a> = [&'a str; 2];

/// For a write that nothing gives room, and whose answer ends the test's wait.
// nextest-clock: provokes the stall of a write that nothing gives room
const AT_ONCE: Stall<'static> = ["TAIL-STALL-TIMEOUT", "1"];
// nextest-clock: provokes the stall of a write that nothing gives room
const SOON: Stall<'static> = ["TAIL-STALL-TIMEOUT", "200"];
/// For one that a catalog write is to overtake.
// nextest-clock: provokes the stall of a write that nothing gives room
const LATER: Stall<'static> = ["TAIL-STALL-TIMEOUT", "4000"];

/// A namespace `t` of `keys` on `c`'s connection, its tail stall at the
/// ceiling: no write that gets its room waits so long.
fn create(c: &mut Client, keys: &[&str]) {
    create_stalling(c, "t", ["TAIL-STALL-TIMEOUT", &hang::STALL_MS.to_string()], keys);
}

/// A namespace `name` of `keys` and a tail stall, `c`'s own from here.
fn create_stalling(c: &mut Client, name: &str, stall: Stall<'_>, keys: &[&str]) {
    let fixed = ["INF.NS", "CREATE", name, "MODE", "durable", "FSYNC", "everysec"];
    let create = [&fixed[..], &stall, keys].concat();
    c.ok(&create.iter().map(|part| part.as_bytes()).collect::<Vec<_>>());
    c.ok(&[b"INF.NS", b"USE", name.as_bytes()]);
}

/// `count` writes of `len` bytes, each under a key of its own, all `+OK`.
fn writes(c: &mut Client, prefix: &str, count: usize, len: usize) {
    let value = vec![b'v'; len];
    for write in 0..count {
        let reply = c.call(&[b"SET", format!("{prefix}:{write}").as_bytes(), &value]);
        let said = String::from_utf8_lossy(&reply);
        assert_eq!(said, "+OK\r\n", "write {write} of {len} bytes: {}", needs(c));
    }
}

/// What the writes refused room have cost, for a red's message.
fn needs(c: &mut Client) -> String {
    let names = ["tiering_room_needs", "tiering_stall_seals", "tiering_tail_alloc_stalls"];
    names.map(|name| format!("{name}={}", tiering(c, name))).join(" ")
}

fn set(c: &mut Client, keys: &[&str]) {
    let mut set: Vec<&[u8]> = vec![b"INF.NS", b"SET", b"t"];
    set.extend(keys.iter().map(|key| key.as_bytes()));
    c.ok(&set);
}

/// The counter `name` of `INFO tiering`.
fn tiering(c: &mut Client, name: &str) -> u64 {
    let info = String::from_utf8(c.call(&[b"INFO", b"tiering"])).expect("utf8");
    let field = info.lines().find_map(|line| line.strip_prefix(name)?.strip_prefix(':'));
    field.unwrap_or_else(|| panic!("no {name}: {info}")).trim().parse().expect("a count")
}

/// Waits until `INFO tiering` reads at least `least` for `name`.
fn until(c: &mut Client, name: &'static str, least: u64) {
    let deadline = hang::Deadline::hang(name);
    loop {
        let read = tiering(c, name);
        if read >= least {
            return;
        }
        deadline.check(|| format!("{name} reads {read}, not {least}"));
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn inline_record_max(c: &mut Client, name: &str) -> usize {
    let info = c.strings(&[b"INF.NS", b"INFO", name.as_bytes()]);
    let at = info.iter().position(|key| key == "inline-record-max").expect("the key");
    info[at + 1].parse().expect("a length")
}

/// Lowers the budget of a new namespace `name` under the 3 MiB record `long`
/// that a sealed tier file holds, with dead ones around it.
fn leave_a_long_record(c: &mut Client, name: &str, long: &[u8]) {
    let stall = ["TAIL-STALL-TIMEOUT", &hang::STALL_MS.to_string()];
    create_stalling(c, name, stall, &["MEM-BUDGET", "12mb", "COMPACTION-DEAD-RATIO", "50"]);
    c.ok(&[b"SET", b"long", long]);
    let small = vec![b's'; 32 << 10];
    let keys: Vec<Vec<u8>> = (0..900).map(|key| format!("s:{key}").into_bytes()).collect();
    for some in keys.chunks(16) {
        let sets: Vec<Vec<&[u8]>> = some.iter().map(|key| vec![b"SET", &key[..], &small]).collect();
        c.ok_all(&sets);
    }
    assert_eq!(inline_record_max(c, name), 8 * MIB, "half of a 16 MiB ring");
    let lower = ["INF.NS", "SET", name, "MEM-BUDGET", "3mb", "BLOB-THRESHOLD", "1mb"];
    c.ok(&lower.map(str::as_bytes));
    assert_eq!(inline_record_max(c, name), 2 * MIB, "half of the ring a boot would derive");
    for key in &keys {
        assert_eq!(c.call(&[b"DEL", key]), b":1\r\n");
    }
}

/// The budget is lowered under a 3 MiB record that a sealed tier file holds,
/// with dead ones around it. Compaction empties the rest of the file and
/// leaves that record: the operator reads one kept file, and an idle node
/// reads the device no more. Each read of the record serves it from there,
/// and none promotes it. The budget raised again moves it and the file goes.
#[test]
fn a_file_kept_for_a_long_record_costs_an_idle_node_no_read() {
    let dir = data_root("long-kept");
    let node = Server::boot(&dir, &[]).expect("boots");
    let mut c = Client::connect(node.port);
    let long = vec![b'l'; 3 * MIB];
    leave_a_long_record(&mut c, "t", &long);
    until(&mut c, "tiering_long_kept", 1);
    let info = String::from_utf8(c.call(&[b"INFO", b"tiering"])).expect("utf8");
    let of_ns = info.split([',', '\r']).find_map(|field| field.strip_prefix("long_kept="));
    assert_eq!(of_ns, Some("1"), "the namespace's own line: {info}");
    let served = [b"$3145728\r\n", &long[..], b"\r\n"].concat();
    for read in 1..=3 {
        assert!(c.call(&[b"GET", b"long"]) == served, "read {read} of the long record");
    }
    assert!(tiering(&mut c, "tiering_promote_skip_long") >= 1, "no read offered it to the tail");
    assert_eq!(tiering(&mut c, "tiering_promotions"), 0);
    let reads = tiering(&mut c, "cold_reads_issued");
    // The time a busy loop has to show itself: 11,000 reads a second.
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(tiering(&mut c, "cold_reads_issued"), reads, "an idle node reads the device");

    // The node's count is a sum over its namespaces.
    let mut other = Client::connect(node.port);
    leave_a_long_record(&mut other, "u", &long);
    until(&mut c, "tiering_long_kept", 2);

    let moved = tiering(&mut c, "tiering_compaction_bytes");
    set(&mut c, &["MEM-BUDGET", "12mb"]);
    until(&mut c, "tiering_compaction_bytes", moved + long.len() as u64);
    assert_eq!(tiering(&mut c, "tiering_long_kept"), 1, "its file goes, and the other's stays");
    assert!(c.call(&[b"GET", b"long"]) == served, "the record in the raised budget");
    node.end(End::Stop);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The budget is lowered under a cold record that half the new ring still
/// takes, and nine tenths of the window stay mutable: copy-forward finds no
/// room for it, and no write comes to make any. The move's own need makes it:
/// the record is moved and served, and the idle node then reads the device no
/// more. A move that nobody serves reads its record at every turn.
#[test]
fn a_move_with_no_room_is_given_it_and_the_idle_node_rests() {
    let dir = data_root("move-waits");
    let node = Server::boot(&dir, &[]).expect("boots");
    let mut c = Client::connect(node.port);
    let whole = ["MEM-BUDGET", "12mb", "BLOB-THRESHOLD", "4194004", "COMPACTION-DEAD-RATIO", "50"];
    create(&mut c, &whole);
    let long = vec![b'l'; 3_500_000];
    c.ok(&[b"SET", b"long", &long]);
    writes(&mut c, "small", 900, 32 << 10);
    set(&mut c, &["MEM-BUDGET", "4mb", "MUTABLE-FRACTION", "900"]);
    for key in 0..900 {
        assert_eq!(c.call(&[b"DEL", format!("small:{key}").as_bytes()]), b":1\r\n");
    }

    until(&mut c, "tiering_compaction_bytes", long.len() as u64);
    assert!(tiering(&mut c, "tiering_room_needs") >= 1, "VACUOUS: the move had room");
    let rest = hang::Deadline::hang("an idle node's reads");
    let mut reads = tiering(&mut c, "cold_reads_issued");
    loop {
        // The time a busy loop has to show itself: 7,000 reads a second.
        std::thread::sleep(Duration::from_secs(1));
        let now = tiering(&mut c, "cold_reads_issued");
        if now == reads {
            break;
        }
        rest.check(|| format!("the idle node read the device {} times", now - reads));
        reads = now;
    }
    assert!(c.call(&[b"GET", b"long"]) == [b"$3500000\r\n", &long[..], b"\r\n"].concat());
    node.end(End::Stop);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The budget is lowered under a 6 MiB record that stands last in RAM: twice
/// what the window now holds. No record starts past it, so the next write's
/// room is behind all of it, and one file sealed gives it. The writes after it
/// cost no file.
#[test]
fn a_record_longer_than_the_lowered_budget_lets_the_next_writes_in() {
    let dir = data_root("long-last");
    let node = Server::boot(&dir, &LONG).expect("boots");
    let mut c = Client::connect(node.port);
    create(&mut c, &["MEM-BUDGET", "64mb"]);
    let long = vec![b'l'; 6 * MIB];
    c.ok(&[b"SET", b"long", &long]);
    set(&mut c, &["BLOB-THRESHOLD", "1mb", "MEM-BUDGET", "3mb"]);
    writes(&mut c, "small", 1_000, 100);
    assert_eq!(tiering(&mut c, "tiering_stall_seals"), 1, "the long record's file alone");
    assert!(c.call(&[b"GET", b"long"]) == [b"$6291456\r\n", &long[..], b"\r\n"].concat());
    node.end(End::Stop);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Values near a namespace's budget, or few in a region that is nearly all
/// mutable: each write needs room that the region's seal and the file's give
/// together, on settings that were legal from the start. A write costs one
/// tier file at most.
#[test]
fn a_namespace_whose_values_fill_its_budget_takes_every_write() {
    let rows: [(&[&str], usize, usize); 3] = [
        (&["MEM-BUDGET", "4mb"], 40, 1_945_600),
        (&["MEM-BUDGET", "4mb", "BLOB-THRESHOLD", "4194004"], 16, 3_900 << 10),
        (&["MEM-BUDGET", "8mb", "MUTABLE-FRACTION", "900"], 900, 32 << 10),
    ];
    for (keys, count, len) in rows {
        let dir = data_root("near-budget");
        let node = Server::boot(&dir, &LONG).expect("boots");
        let mut c = Client::connect(node.port);
        create(&mut c, keys);
        writes(&mut c, "v", count, len);
        let (left, files) =
            (tiering(&mut c, "tiering_room_needs"), tiering(&mut c, "tiering_stall_seals"));
        assert!(left > 0, "VACUOUS: no write of {len} bytes waited for room");
        assert!(files <= left, "{files} files for {left} needs");
        assert!(files <= (count * len / MIB) as u64, "{files} files, more than one a MiB");
        node.end(End::Stop);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Long values among small ones that are overwritten in place, in a window
/// with room for one long value: some of them need more than the tail holds,
/// and wait for the writes behind them. Such a need seals nothing: the files
/// are at most one a long write, however many small writes pass beneath it.
#[test]
fn small_writes_beneath_a_need_above_the_tail_cost_no_file() {
    let dir = data_root("mixed");
    let node = Server::boot(&dir, &LONG).expect("boots");
    let mut c = Client::connect(node.port);
    // A need above the tail waits for the writes behind it, and here the one
    // client sends none: each such write is refused, soon.
    create_stalling(&mut c, "t", SOON, &["MEM-BUDGET", "4mb", "BLOB-THRESHOLD", "4194004"]);
    let long = vec![b'l'; 3_900 << 10];
    let small = vec![b's'; 100 << 10];
    const LONGS: u64 = 16;
    let mut refused = 0;
    for write in 0..LONGS {
        let reply = c.call(&[b"SET", format!("long:{}", write % 7).as_bytes(), &long]);
        refused += u64::from(reply != b"+OK\r\n");
        for key in 0..13 {
            c.call(&[b"SET", format!("small:{key}").as_bytes(), &small]);
        }
    }
    let files = tiering(&mut c, "tiering_stall_seals");
    assert!(files <= 2 * LONGS, "{files} files for {LONGS} long writes, {refused} refused");
    node.end(End::Stop);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A client that hangs up while its write waits for room leaves the write and
/// its need: one file is sealed for it, the write is placed when the room is
/// there, and then the cell rests. The next writer gets its room as well.
#[test]
fn a_writer_that_hangs_up_leaves_one_file_and_an_idle_cell() {
    let dir = data_root("hang-up");
    let node = Server::boot(&dir, &[]).expect("boots");
    let mut c = Client::connect(node.port);
    create(&mut c, &["MEM-BUDGET", "4mb"]);
    let value = vec![b'v'; 1_945_600];
    for write in 0..2 {
        c.ok(&[b"SET", format!("v:{write}").as_bytes(), &value]);
    }
    assert_eq!(tiering(&mut c, "tiering_room_needs"), 0, "two values fit");
    let mut gone = Client::connect(node.port);
    gone.ok(&[b"INF.NS", b"USE", b"t"]);
    gone.send(&[b"SET", b"gone", &value]);
    until(&mut c, "tiering_room_needs", 1);
    drop(gone);
    until(&mut c, "tiering_stall_seals", 1);
    let read = |c: &mut Client| {
        ["tiering_room_needs", "tiering_stall_seals", "tiering_demote_slices"]
            .map(|name| tiering(c, name))
    };
    // The region's first step is the first value's, and the second is owed
    // once the write is placed: by then nothing is.
    until(&mut c, "tiering_demote_slices", 2);
    assert_eq!(c.call(&[b"EXISTS", b"gone"]), b":1\r\n", "the write was placed");
    // The time a cell that never rests has to show itself.
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(read(&mut c), [1, 1, 2], "an idle cell seals for a client that is gone");
    writes(&mut c, "next", 1, value.len());
    node.end(End::Stop);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The `INF.NS SET` that makes a value long passes while its write waits for
/// room: the write is routed again under the settings in force, its value
/// goes to an extent, and it ends.
#[test]
fn a_write_that_a_set_makes_long_while_it_waits_is_routed_again() {
    let dir = data_root("parked");
    let node = Server::boot(&dir, &LONG).expect("boots");
    let mut c = Client::connect(node.port);
    create(&mut c, &["MEM-BUDGET", "64mb", "BLOB-THRESHOLD", "8mb", "MUTABLE-FRACTION", "999"]);
    let mut parked = Client::connect(node.port);
    parked.ok(&[b"INF.NS", b"USE", b"t"]);
    let value = vec![b'p'; 6 * MIB];
    let served = [b"$6291456\r\n", &value[..], b"\r\n"].concat();
    // The write may get its room before the `SET` is served: tried until one
    // was still waiting.
    for attempt in 0..20 {
        let before = tiering(&mut c, "tiering_tail_alloc_stalls");
        for fill in 0.. {
            parked.send(&[b"SET", format!("fill:{attempt}:{fill}").as_bytes(), &value]);
            let waits = loop {
                if tiering(&mut c, "tiering_tail_alloc_stalls") > before {
                    break true;
                }
                if parked.replied() {
                    break false;
                }
            };
            if !waits {
                parked.take_ok();
                continue;
            }
            set(&mut c, &["BLOB-THRESHOLD", "1mb", "MEM-BUDGET", "3mb"]);
            let waited = !parked.replied();
            parked.take_ok();
            let key = format!("fill:{attempt}:{fill}");
            assert!(c.call(&[b"GET", key.as_bytes()]) == served, "the write's value");
            if waited {
                node.end(End::Stop);
                let _ = std::fs::remove_dir_all(&dir);
                return;
            }
            break;
        }
        set(&mut c, &["MEM-BUDGET", "64mb", "BLOB-THRESHOLD", "8mb"]);
    }
    panic!("VACUOUS: no write waited across the `SET`");
}

/// The same of a write that nothing but the `SET` lets go, from a connection of
/// its key's cell and from one of the other, whose write waits on a pump and
/// leaves it for its value's extent.
#[test]
fn a_write_that_nothing_serves_is_routed_again_from_either_cell() {
    let ceiling: Stall<'_> = ["TAIL-STALL-TIMEOUT", &hang::STALL_MS.to_string()];
    let dir = data_root("parked-cells");
    let node = Server::boot(&dir, &[&LONG[..], &["--cells", "2"]].concat()).expect("boots");
    // `{bar}` is cell 0's. The gauges of a wait and of a lane are its owner's.
    let mut c = client_on(node.port, 0);
    for (name, from) in [("near", 0), ("far", 1)] {
        create_stalling(&mut c, name, ceiling, &["MEM-BUDGET", "4mb", "BLOB-THRESHOLD", "4194004"]);
        let mut parked = Unserved::from_cell(&node, name, "{bar}", from);
        parked.park(&mut c, false);
        parked.make_long(&mut c);
        parked.client.take_ok();
        let served = [b"$3993600\r\n", &parked.value[..], b"\r\n"].concat();
        let second = parked.second();
        assert!(parked.client.call(&[b"GET", &second]) == served, "{name}: the write's value");
    }
    node.end(End::Stop);
    let _ = std::fs::remove_dir_all(&dir);
}

/// An `MSET` whose first pair is applied is not routed again: its second pair,
/// long now, ends at once as its wait would, the first pair kept, and the next
/// try is taken whole. An older write under the same timeout still waits.
#[test]
fn an_mset_that_a_set_makes_long_at_its_second_pair_ends_as_a_stall() {
    let ceiling: Stall<'_> = ["TAIL-STALL-TIMEOUT", &hang::STALL_MS.to_string()];
    let dir = data_root("parked-mset");
    let node = Server::boot(&dir, &[&LONG[..], &["--cells", "2"]].concat()).expect("boots");
    let mut c = client_on(node.port, 0);
    for name in ["control", "near", "far"] {
        create_stalling(&mut c, name, ceiling, &["MEM-BUDGET", "4mb", "BLOB-THRESHOLD", "4194004"]);
    }
    let [mut control, near, far] = [("control", 0), ("near", 0), ("far", 1)]
        .map(|(name, from)| Unserved::from_cell(&node, name, "{bar}", from));
    control.park(&mut c, false);
    let first = b"{bar}first-pair";
    for mut mset in [near, far] {
        c.ok(&[b"INF.NS", b"USE", mset.name.as_bytes()]);
        mset.send_as_a_second_pair(first);
        let applied = hang::Deadline::hang("the first pair");
        while c.call(&[b"GET", first]) != b"$1\r\n1\r\n" {
            applied.check(|| format!("{}: it is not applied", mset.name));
        }
        assert!(!mset.client.replied(), "VACUOUS: {}: the MSET has ended", mset.name);
        mset.make_long(&mut c);
        mset.answers_stalled();
        assert!(!control.client.replied(), "{}: the second pair waited out its time", mset.name);
        let second = mset.second();
        assert_eq!(c.call(&[b"GET", first]), b"$1\r\n1\r\n", "{}: the first pair", mset.name);
        assert_eq!(c.call(&[b"GET", &second]), b"$-1\r\n", "{}: the second pair", mset.name);
        mset.send_as_a_second_pair(first);
        mset.client.take_ok();
    }
    control.set_timeout(&mut c, AT_ONCE);
    control.answers_stalled();
    node.end(End::Stop);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A write of 3.9 MiB to namespace `name`, created with a tail stall, that
/// waits for room nothing makes. One value of its length and
/// 600 KiB of small ones stand below it: it skips the top of the 8 MiB ring,
/// its need is above the tail, and this connection alone writes there. It
/// ends at its timeout and by nothing else, whatever the device does.
struct Unserved {
    client: Client,
    name: &'static str,
    /// The hash tag of its keys, or none.
    tag: &'static str,
    value: Vec<u8>,
}

impl Unserved {
    fn new(node: &Server, name: &'static str, stall: Stall<'_>) -> Unserved {
        let mut client = Client::connect(node.port);
        create_stalling(
            &mut client,
            name,
            stall,
            &["MEM-BUDGET", "4mb", "BLOB-THRESHOLD", "4194004"],
        );
        Unserved::fill(client, name, "")
    }

    /// The same in a namespace that stands, by a connection of cell `from`.
    fn from_cell(node: &Server, name: &'static str, tag: &'static str, from: u32) -> Unserved {
        let mut client = client_on(node.port, from);
        client.ok(&[b"INF.NS", b"USE", name.as_bytes()]);
        Unserved::fill(client, name, tag)
    }

    /// What stands below the write on the cell of `tag`'s keys, by `client`
    /// in its namespace.
    fn fill(mut client: Client, name: &'static str, tag: &'static str) -> Unserved {
        let value = vec![b'v'; 3_900 << 10];
        client.ok(&[b"SET", format!("{tag}first").as_bytes(), &value]);
        for key in 0..6 {
            client.ok(&[b"SET", format!("{tag}{key}").as_bytes(), &[b's'; 100 << 10]]);
        }
        Unserved { client, name, tag, value }
    }

    fn second(&self) -> Vec<u8> {
        format!("{}second", self.tag).into_bytes()
    }

    fn send(&mut self) {
        self.client.send(&[b"SET", &self.second(), &self.value]);
    }

    /// The write as the second pair of an `MSET`, whose first is `first`.
    fn send_as_a_second_pair(&mut self, first: &[u8]) {
        self.client.send(&[b"MSET", first, b"1", &self.second(), &self.value]);
    }

    /// The budget and the threshold under which the write's record is long.
    fn make_long(&self, c: &mut Client) {
        let lower = ["INF.NS", "SET", self.name, "MEM-BUDGET", "3mb", "BLOB-THRESHOLD", "1mb"];
        c.ok(&lower.map(str::as_bytes));
    }

    /// Sends the write and returns once it waits; no other write may be
    /// waiting on the node, unless `beside` says that one is.
    fn park(&mut self, c: &mut Client, beside: bool) {
        let before = tiering(c, "tiering_tail_alloc_stalls");
        self.send();
        if beside {
            return;
        }
        let deadline = hang::Deadline::hang("the write to wait");
        while tiering(c, "tiering_tail_alloc_stalls") == before {
            deadline.check(|| "it was never refused room".to_owned());
        }
    }

    fn set_timeout(&self, c: &mut Client, [key, value]: Stall<'_>) {
        c.ok(&[b"INF.NS", b"SET", self.name.as_bytes(), key.as_bytes(), value.as_bytes()]);
    }

    fn answers_stalled(&mut self) {
        let reply = self.client.take();
        let said = String::from_utf8_lossy(&reply);
        assert!(said.starts_with("-STALLED"), "{}: {said}", self.name);
    }
}

/// `TAIL-STALL-TIMEOUT` is a hot key (ADR-0062 D3): `INF.NS SET` moves it for
/// the next write that waits and for one that waits already, down and up, and
/// a parked write's time counts from its own arrival. Judged by order alone:
/// each answer is read while a control under the other timeout still waits.
#[test]
fn a_stall_timeout_set_on_a_running_node_rules_the_parked_write_and_the_next() {
    let ceiling: Stall<'_> = ["TAIL-STALL-TIMEOUT", &hang::STALL_MS.to_string()];
    let dir = data_root("stall-timeout");
    let node = Server::boot(&dir, &LONG).expect("boots");
    let mut c = Client::connect(node.port);
    let mut control = Unserved::new(&node, "control", ceiling);
    let mut next = Unserved::new(&node, "next", ceiling);
    let mut parked = Unserved::new(&node, "parked", ceiling);

    control.park(&mut c, false);
    parked.park(&mut c, true);
    next.set_timeout(&mut c, SOON);
    next.park(&mut c, true);
    next.answers_stalled();
    assert!(
        !control.client.replied(),
        "the next write waited the timeout of its namespace's birth"
    );
    parked.set_timeout(&mut c, AT_ONCE);
    parked.answers_stalled();
    assert!(!control.client.replied(), "a parked write kept the timeout it met");
    control.set_timeout(&mut c, AT_ONCE);
    control.answers_stalled();

    // Raised: the write under the longer time is sent first and still waits
    // when one sent after it, under the shorter, is answered.
    let mut next = Unserved::new(&node, "next-raised", SOON);
    next.set_timeout(&mut c, ceiling);
    next.park(&mut c, false);
    let mut control = Unserved::new(&node, "short", SOON);
    control.park(&mut c, true);
    control.answers_stalled();
    assert!(!next.client.replied(), "the next write had the timeout of its namespace's birth");
    next.set_timeout(&mut c, AT_ONCE);
    next.answers_stalled();

    // A parked one is raised within the time it met, or it is not judged: a
    // slow catalog write may outlast it.
    let judged = [("p0", "c0"), ("p1", "c1"), ("p2", "c2"), ("p3", "c3")].into_iter().any(
        |(parked, control)| {
            let mut parked = Unserved::new(&node, parked, LATER);
            let mut control = Unserved::new(&node, control, LATER);
            parked.park(&mut c, false);
            parked.set_timeout(&mut c, ceiling);
            if parked.client.replied() {
                parked.answers_stalled();
                return false;
            }
            control.park(&mut c, true);
            control.answers_stalled();
            assert!(!parked.client.replied(), "a parked write kept the shorter time it met");
            parked.set_timeout(&mut c, AT_ONCE);
            parked.answers_stalled();
            true
        },
    );
    assert!(judged, "VACUOUS: no timeout was raised under a parked write");
    node.end(End::Stop);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The setting reaches every cell's writes (ADR-0062 D3): one write waits on
/// each of two cells, the timeout is lowered on one connection, and both end,
/// while a control of another namespace, older than either, still waits. A cell
/// that kept the timeout of the namespace's birth ends its write after it.
#[test]
fn a_stall_timeout_set_on_one_connection_ends_the_writes_parked_on_both_cells() {
    let ceiling: Stall<'_> = ["TAIL-STALL-TIMEOUT", &hang::STALL_MS.to_string()];
    let dir = data_root("stall-timeout-cells");
    let flags = [&LONG[..], &["--cells", "2"]].concat();
    let node = Server::boot(&dir, &flags).expect("boots");
    let mut on_cells = [0u32, 1].map(|cell| client_on(node.port, cell));
    // Redis's documented slots: 5,061 for `bar`, 12,182 for `foo`. All that
    // stands below a write is its own cell's, so each has its tag. A forwarded
    // write stands in its origin's queue, where one that waits holds the next:
    // each write is sent from the other cell, the control from its own.
    let fill = |name, tag, from| Unserved::from_cell(&node, name, tag, from);
    let [c, _] = &mut on_cells;
    for name in ["t", "control"] {
        create_stalling(c, name, ceiling, &["MEM-BUDGET", "4mb", "BLOB-THRESHOLD", "4194004"]);
    }
    let mut parked = [("{bar}", 1), ("{foo}", 0)].map(|(tag, from)| fill("t", tag, from));
    let mut control = fill("control", "{foo}", 1);
    let [first, last] = &mut on_cells;
    control.park(last, false);
    let before = [&mut *first, last].map(|c| tiering(c, "tiering_room_needs"));
    for write in &mut parked {
        write.send();
    }
    // A need is counted once, whatever the control's looks add to the stalls.
    for (c, before) in on_cells.iter_mut().zip(before) {
        until(c, "tiering_room_needs", before + 1);
    }
    let [c, _] = &mut on_cells;
    parked[0].set_timeout(c, AT_ONCE);
    for write in &mut parked {
        write.answers_stalled();
    }
    assert!(!control.client.replied(), "a cell kept the timeout its namespace was born with");
    control.set_timeout(c, AT_ONCE);
    control.answers_stalled();
    node.end(End::Stop);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A connection that cell `cell` serves.
fn client_on(port: u16, cell: u32) -> Client {
    let deadline = hang::Deadline::hang("a connection on each cell");
    let line = format!("cell:{cell}");
    loop {
        let mut client = Client::connect(port);
        let info = String::from_utf8(client.call(&[b"INFO", b"server"])).expect("utf8");
        if info.lines().any(|said| said.trim() == line) {
            return client;
        }
        deadline.check(|| format!("no connection on cell {cell}"));
    }
}

/// A namespace over its disk budget takes deletes alone, so its tail stands.
/// Copy-forward waits there for the tail, for room that a long record needs
/// above it: the record deleted, the wait is over, the rest of its file moves,
/// and the next checkpoint gives the disk back. A wait that outlives its
/// record leaves the namespace full for good.
#[test]
fn a_namespace_over_its_disk_budget_is_let_go_by_a_delete() {
    let dir = data_root("full-disk");
    let node = Server::boot(&dir, &LONG).expect("boots");
    let mut c = Client::connect(node.port);
    create(&mut c, &["MEM-BUDGET", "8mb", "BLOB-THRESHOLD", "6mb"]);
    c.ok(&[b"SET", b"long", &vec![b'l'; 5 * MIB]]);
    // One lap of the 16 MiB ring is the first file's, the long record at its
    // front. The tail rests in the second at 11.5 MiB: the ring's top skipped,
    // that record needs 9.5 MiB of a window of 9.
    writes(&mut c, "s", 719, 32 << 10);
    set(&mut c, &["DISK-BUDGET", "16mb"]);
    let refused = |c: &mut Client| c.call(&[b"SET", b"over", b"v"]).starts_with(b"-DISKFULL");
    let full = hang::Deadline::hang("the budget to refuse a write");
    while !refused(&mut c) {
        full.check(|| "the budget refuses nothing".to_owned());
    }
    // All but the long record and a small one of its file.
    for key in (0..719).filter(|key| *key != 60) {
        c.call(&[b"DEL", format!("s:{key}").as_bytes()]);
    }
    until(&mut c, "tiering_compact_slices", 1);
    assert_eq!(tiering(&mut c, "tiering_compaction_bytes"), 0, "VACUOUS: the long record moved");
    assert_eq!(c.call(&[b"DEL", b"long"]), b":1\r\n");
    until(&mut c, "tiering_compaction_bytes", 32 << 10);
    c.call(&[b"BGSAVE"]);
    let freed = hang::Deadline::hang("the disk given back");
    while refused(&mut c) {
        freed.check(|| "the namespace is full for good".to_owned());
        std::thread::sleep(Duration::from_millis(20));
    }
    node.end(End::Stop);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The number `name` holds for the one tiered namespace in `INFO tiering`.
fn of_namespace(c: &mut Client, name: &str) -> u64 {
    let info = String::from_utf8(c.call(&[b"INFO", b"tiering"])).expect("utf8");
    let mut fields = info.lines().filter_map(|line| Some(line.split_once(':')?.1.split(',')));
    let field = fields
        .find_map(|mut line| line.find_map(|field| field.strip_prefix(name)?.strip_prefix('=')));
    field.unwrap_or_else(|| panic!("no {name}: {info}")).trim().parse().expect("a count")
}

/// `DISK-BUDGET` is lowered to a few writes above what the namespace holds, so
/// one is refused with fewer bytes than it needs left to admit, while the disk
/// holds less than the 7/8 where compaction starts by itself and a sixth of a
/// sealed file is dead. The refusal asks for those bytes (ADR-0063 D2): the
/// file is taken, and the next checkpoint lets the write in. A refusal that
/// asks for nothing leaves the namespace full for good beside them.
#[test]
fn a_refused_write_is_let_in_by_the_dead_bytes_of_its_namespace() {
    const LEN: usize = 32 << 10;
    let dir = data_root("refused-dead");
    let node = Server::boot(&dir, &LONG).expect("boots");
    let mut c = Client::connect(node.port);
    create(&mut c, &["MEM-BUDGET", "8mb", "MUTABLE-FRACTION", "500", "BLOB-THRESHOLD", "1mb"]);
    // One lap of the 16 MiB ring is the first file's, and the tail rests in
    // the second, half a window above what is flushed.
    writes(&mut c, "s", 719, LEN);
    for key in (0..480).step_by(6) {
        assert_eq!(c.call(&[b"DEL", format!("s:{key}").as_bytes()]), b":1\r\n");
    }
    let used = of_namespace(&mut c, "disk_used_bytes");
    let unflushed = of_namespace(&mut c, "tail") - of_namespace(&mut c, "flushed");
    // Nineteen parts of twenty admit writes.
    let budget = (used + unflushed + 4 * LEN as u64) * 20 / 19;
    assert!(used * 8 < budget * 7, "VACUOUS: {used} of {budget} on disk");
    assert_eq!(tiering(&mut c, "tiering_compact_slices"), 0, "VACUOUS: compaction ran before");
    set(&mut c, &["DISK-BUDGET", &budget.to_string()]);
    let value = vec![b'v'; LEN];
    let refused = |c: &mut Client, key: &str| {
        c.call(&[b"SET", key.as_bytes(), &value]).starts_with(b"-DISKFULL")
    };
    let first = (0..64).find(|n| refused(&mut c, &format!("over:{n}")));
    let last = format!("over:{}", first.expect("VACUOUS: the budget refuses nothing"));
    until(&mut c, "tiering_compaction_bytes", 8 << 20);
    let freed = hang::Deadline::hang("the disk given back");
    while refused(&mut c, &last) {
        c.call(&[b"INF.CKPT", b"WAIT"]);
        freed.check(|| "the namespace is full for good".to_owned());
        std::thread::sleep(Duration::from_millis(20));
    }
    node.end(End::Stop);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A namespace of 48 MiB of live values on a 64 MiB `DISK-BUDGET`, its keys
/// written over until a write is refused, and nobody who asks for a checkpoint.
/// The dead bytes let writes in with no operator action (ADR-0063 D5), and what
/// compaction copies meanwhile passes the budget by one file at most (D3).
#[test]
#[ignore = "a file is given back at a checkpoint's landing alone, a namespace that refuses every \
            write logs nothing that begins one, and compaction copies file after file past the \
            budget meanwhile; red until TIER-BUDGET-STUCK"]
fn a_namespace_full_beside_its_dead_bytes_takes_writes_again_by_itself() {
    const LEN: usize = 16 << 10;
    const KEYS: usize = 3072;
    const BUDGET: u64 = 64 << 20;
    // One lap of the ring, which is what a tier file of this budget holds.
    const FILE: u64 = 1 << 24;
    let dir = data_root("full-beside-dead");
    let node = Server::boot(&dir, &LONG).expect("boots");
    let mut c = Client::connect(node.port);
    create(&mut c, &["MEM-BUDGET", "8mb", "DISK-BUDGET", "64mb"]);
    writes(&mut c, "k", KEYS, LEN);
    let value = vec![b'w'; LEN];
    let refused = |c: &mut Client, write: usize| {
        let key = format!("k:{}", write * 997 % KEYS);
        let reply = c.call(&[b"SET", key.as_bytes(), &value]);
        let said = String::from_utf8_lossy(&reply);
        let full = said.starts_with("-DISKFULL");
        assert!(full || said == "+OK\r\n", "NEITHER TAKEN NOR FULL: write {write}: {said}");
        full
    };
    let first = (0..2 * KEYS).find(|write| refused(&mut c, *write));
    let mut write = first.expect("VACUOUS: the budget refuses nothing");
    // The verdict opens for some writes near its limit: a file's worth is more.
    let enough = write + FILE as usize / LEN;
    let begun = |c: &mut Client| {
        let info = String::from_utf8(c.call(&[b"INFO", b"persistence"])).expect("utf8");
        !(info.contains("\nrdb_bgsave_in_progress:0") && info.contains("\nckpts_completed:0"))
    };
    let taken = hang::Deadline::hang("a file's worth of writes");
    while write < enough {
        if !refused(&mut c, write) {
            write += 1;
            continue;
        }
        let used = of_namespace(&mut c, "disk_used_bytes");
        assert!(used <= BUDGET + FILE, "OVER THE BUDGET: {used} on disk of {BUDGET}");
        // Turns under pressure in which nothing was left to compact.
        let idle = of_namespace(&mut c, "compact_idle_pressure");
        assert!(idle < 4096 || begun(&mut c), "FULL FOR GOOD: no checkpoint begins");
        taken.check(|| format!("{used} on disk of {BUDGET}, idle for {idle} turns"));
        std::thread::sleep(Duration::from_millis(5));
    }
    node.end(End::Stop);
    let _ = std::fs::remove_dir_all(&dir);
}
