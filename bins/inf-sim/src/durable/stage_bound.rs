//! What a durable command stages is within what its admission let in.
//!
//! The oracle is the cell's own allowance (`inf-server`'s
//! `durable::admission::Allowance`, kept in every simulator build): an
//! admission sets it, each staged effect takes from it, and the effect that
//! passes it ends the run by name. So a command is judged at the first run
//! that stages too much, whatever room the buffer has.

use inf_doc::JsonParser;
use inf_log::SegmentIoMode;
use inf_store::SlotRouter;
use inf_wire::{COMMANDS, CmdFlags};

use super::park::{Quiet, STEPS_MAX};
use super::{DurableScenario, MiniClient};

pub(super) const OK: &[u8] = b"+OK\r\n";

/// The scenario's own ring is the shipped one, 4 MiB: what ended a node ends
/// this one, by the same commands.
pub(super) fn scenario() -> DurableScenario {
    DurableScenario {
        cells: 2,
        io_mode: SegmentIoMode::Buffered,
        frames_in_flight: 1,
        segment_bytes: 32 << 20,
        ckpt_interval_bytes: 0,
        ckpt_section_bound: None,
        fill: Default::default(),
        group: Default::default(),
        ..DurableScenario::m2_durable(1)
    }
}

pub(super) fn stats(quiet: &Quiet, cell: usize) -> inf_server::DurableStats {
    quiet.node.plane(cell).durable_stats().expect("the cell's durable plane")
}

fn staged_total(quiet: &Quiet) -> u64 {
    (0..2).map(|cell| stats(quiet, cell).records_appended).sum()
}

pub(super) fn step_until(quiet: &mut Quiet, what: &str, reached: impl Fn(&Quiet) -> bool) {
    for _ in 0..STEPS_MAX {
        if reached(quiet) {
            return;
        }
        quiet.step();
    }
    panic!("VACUOUS {what}: not reached in {STEPS_MAX} steps");
}

/// A client of cell `home` bound to the namespace of `class`, new or not.
pub(super) fn client_of(quiet: &mut Quiet, home: usize, class: &[u8]) -> MiniClient {
    let mut client = MiniClient::connect(&mut quiet.node, home);
    let create: &[&[u8]] = &[b"INF.NS", b"CREATE", class, b"MODE", b"durable", b"FSYNC", class];
    quiet.call(&mut client, create, "CREATE");
    assert_eq!(quiet.call(&mut client, &[b"INF.NS", b"USE", class], "USE"), OK);
    client
}

/// Sends `commands` in one pipeline and takes their replies.
pub(super) fn pipeline(
    quiet: &mut Quiet,
    client: &mut MiniClient,
    commands: &[&[&[u8]]],
) -> Vec<Vec<u8>> {
    for argv in commands {
        client.send(&mut quiet.node, argv);
    }
    let mut replies = Vec::new();
    for _ in 0..STEPS_MAX {
        quiet.step();
        while let Some(reply) = client.recv(&mut quiet.node) {
            replies.push(reply);
        }
        if replies.len() == commands.len() {
            return replies;
        }
    }
    panic!("unanswered: {} of {} commands", commands.len() - replies.len(), commands.len());
}

/// Runs `check` with a client on the keys' own cell and one on the other, so
/// both callers of the admission are judged: the local pump and the fabric's.
fn on_both_routes(class: &[u8], check: impl Fn(&mut Quiet, &mut MiniClient)) {
    let mut owners = Vec::new();
    for home in 0..2 {
        let mut quiet = Quiet::boot_scenario(&scenario(), 0);
        let mut client = client_of(&mut quiet, home, class);
        let before = [0, 1].map(|cell| stats(&quiet, cell).records_appended);
        assert_eq!(quiet.call(&mut client, &[b"SET", b"{h}", b"v"], "SET"), OK);
        let wrote = |cell: &usize| stats(&quiet, *cell).records_appended > before[*cell];
        owners.push((0..2).find(wrote).expect("VACUOUS owner-unknown") == home);
        check(&mut quiet, &mut client);
    }
    owners.sort_unstable();
    assert_eq!(owners, [false, true], "VACUOUS one-route: no client is on another cell");
}

/// Three quarters of the staging buffer.
fn large(byte: u8) -> Vec<u8> {
    vec![byte; 3 << 20]
}

/// A refused condition leaves the old value, which nothing charged: two in one
/// pipeline staged 6 MiB of a 4 MiB buffer.
#[test]
fn a_refused_nx_stages_nothing_of_the_old_value() {
    on_both_routes(b"everysec", |quiet, client| {
        let old = large(b'o');
        assert_eq!(quiet.call(client, &[b"SET", b"{h}lock", &old], "SET"), OK);
        let before = staged_total(quiet);
        let setnx: &[&[u8]] = &[b"SETNX", b"{h}lock", b"1"];
        assert_eq!(pipeline(quiet, client, &[setnx, setnx]), [b":0\r\n", b":0\r\n"]);
        let nx: &[&[u8]] = &[b"SET", b"{h}lock", b"1", b"NX"];
        assert_eq!(pipeline(quiet, client, &[nx, nx]), [b"$-1\r\n", b"$-1\r\n"]);
        let get: &[&[u8]] = &[b"SET", b"{h}lock", b"1", b"NX", b"GET"];
        for reply in pipeline(quiet, client, &[get, get]) {
            assert_eq!(reply.len(), old.len() + b"$3145728\r\n\r\n".len());
        }
        assert_eq!(staged_total(quiet), before, "a refused write staged a record");
        assert_eq!(quiet.call(client, &[b"STRLEN", b"{h}lock"], "STRLEN"), b":3145728\r\n");
    });
}

/// The same of many keys: a refused `MSETNX`, and an `MSET` that answers an
/// error, which stages despite it.
#[test]
fn a_command_that_wrote_no_key_stages_none_of_their_old_values() {
    on_both_routes(b"everysec", |quiet, client| {
        for key in [&b"{h}a"[..], b"{h}b"] {
            assert_eq!(quiet.call(client, &[b"SET", key, &large(b'o')], "SET"), OK);
        }
        let before = staged_total(quiet);
        let msetnx: &[&[u8]] = &[b"MSETNX", b"{h}a", b"x", b"{h}b", b"y"];
        assert_eq!(quiet.call(client, msetnx, "MSETNX"), b":0\r\n");
        let odd: &[&[u8]] = &[b"MSET", b"{h}a", b"x", b"{h}b", b"y", b"{h}c"];
        let refused = quiet.call(client, odd, "MSET odd");
        assert!(refused.starts_with(b"-ERR wrong number"), "an odd MSET answered {refused:?}");
        let long = [b"{h}".to_vec(), vec![b'k'; 253]].concat();
        let bounds: &[&[u8]] = &[b"MSET", b"{h}a", b"x", b"{h}b", b"y", &long, b"z"];
        let refused = quiet.call(client, bounds, "MSET bounds");
        assert!(refused.starts_with(b"-ERR key or value"), "a long key answered {refused:?}");
        // The over-long key stages its `Delete`, as a `DEL` of an absent key
        // does; `{h}c`, with no value beside it, stages nothing.
        assert_eq!(staged_total(quiet), before + 1, "an old value was staged");
        assert_eq!(quiet.call(client, &[b"STRLEN", b"{h}a"], "STRLEN"), b":3145728\r\n");
    });
}

/// The last key of an odd count has no value beside it, and here it holds a
/// large one, which nothing charged: two in one pipeline ended the node.
#[test]
fn a_key_with_no_value_beside_it_stages_nothing() {
    on_both_routes(b"everysec", |quiet, client| {
        let set: &[&[u8]] = &[b"MSET", b"{h}a", b"old", b"{h}b", &large(b'o')];
        assert_eq!(quiet.call(client, set, "MSET"), OK);
        let before = staged_total(quiet);
        let mset: &[&[u8]] = &[b"MSET", b"{h}a", b"x", b"{h}b"];
        let msetnx: &[&[u8]] = &[b"MSETNX", b"{h}a", b"x", b"{h}b"];
        for refused in pipeline(quiet, client, &[mset, mset, msetnx, msetnx]) {
            assert!(refused.starts_with(b"-ERR wrong number"), "it answered {refused:?}");
        }
        assert_eq!(staged_total(quiet), before, "a refused command staged a record");
        assert_eq!(quiet.call(client, &[b"STRLEN", b"{h}b"], "STRLEN"), b":3145728\r\n");
    });
}

/// One key at each of 511 positions, the last value alone long: it was
/// charged once and staged at every position, 4.2 MB of a 4 MiB buffer.
#[test]
fn a_key_named_many_times_is_staged_as_it_was_carried() {
    on_both_routes(b"everysec", |quiet, client| {
        let last = vec![b'z'; 8_300];
        let mut mset: Vec<&[u8]> = vec![b"MSET"];
        mset.extend((0..510).flat_map(|_| [&b"{h}k"[..], b"x"]));
        mset.extend([&b"{h}k"[..], &last]);
        let before = staged_total(quiet);
        assert_eq!(quiet.call(client, &mset, "MSET"), OK);
        assert_eq!(staged_total(quiet), before + 1, "the last position alone carried its value");
        let want = [&b"$8300\r\n"[..], &last, b"\r\n"].concat();
        assert_eq!(quiet.call(client, &[b"GET", b"{h}k"], "GET"), want);
    });
}

/// What the filler leaves of the buffer. Its `SET` is charged 201 bytes over
/// its record, so no less can be left; less than each record below.
const LEFT: usize = 210;

/// The frame's own bytes, header and trailer.
const FRAMING: usize = 44;

/// The next reply of `client`.
pub(super) fn answered(quiet: &mut Quiet, client: &mut MiniClient) -> Vec<u8> {
    for _ in 0..STEPS_MAX {
        quiet.step();
        if let Some(reply) = client.recv(&mut quiet.node) {
            return reply;
        }
    }
    panic!("unanswered in {STEPS_MAX} steps");
}

/// Holds the one frame slot of `{h}`'s owner by the barrier of a write of
/// `always`, so what is staged next stays in the buffer. Returns the owner.
pub(super) fn hold_the_frame_slot(quiet: &mut Quiet, always: &mut MiniClient) -> usize {
    let before = [0, 1].map(|cell| stats(quiet, cell).records_appended);
    assert_eq!(quiet.call(always, &[b"SET", b"{h}", b"v"], "SET"), OK);
    let wrote = |cell: &usize| stats(quiet, *cell).records_appended > before[*cell];
    let owner = (0..2).find(wrote).expect("VACUOUS owner-unknown");
    step_until(quiet, "buffer-not-empty", |quiet| stats(quiet, owner).records_staged == 0);
    quiet.disk.hold_barriers(Some(|_| true));
    always.send(&mut quiet.node, &[b"SET", b"{h}", b"v"]);
    step_until(quiet, "frame-not-out", |quiet| stats(quiet, owner).frames_in_flight_now == 1);
    owner
}

/// The value whose `SET` at `key` leaves `left` bytes of the empty buffer of
/// cell `owner`.
pub(super) fn value_that_leaves(quiet: &Quiet, owner: usize, key: &[u8], left: usize) -> Vec<u8> {
    let capacity = stats(quiet, owner).staging_capacity_bytes as usize;
    let record = |value: usize| {
        let value = &vec![b'f'; value][..];
        inf_log::MutationEffect::StringSet { ns: inf_log::NsId(16), key, value }.encoded_len()
    };
    let room = capacity - FRAMING - left;
    vec![b'f'; room - (record(room) - room)]
}

/// Runs `argv` with [`LEFT`] bytes of the buffer left and no frame to free
/// more ([`hold_the_frame_slot`]). Oracle: the command waits, for
/// what it may stage is more, and answers once the frame is out. Charged less
/// than it stages, it is let in and ends the node.
fn waits_for_its_whole_bound(setup: &[&[&[u8]]], argv: &[&[u8]]) -> Vec<u8> {
    let mut quiet = Quiet::boot_scenario(&scenario(), 0);
    let mut client = client_of(&mut quiet, 0, b"everysec");
    let mut filler = client_of(&mut quiet, 0, b"everysec");
    let mut always = client_of(&mut quiet, 0, b"always");
    for argv in setup {
        assert_eq!(quiet.call(&mut client, argv, "setup"), OK);
    }
    let owner = hold_the_frame_slot(&mut quiet, &mut always);
    let fill = value_that_leaves(&quiet, owner, b"{h}fill", LEFT);
    filler.send(&mut quiet.node, &[b"SET", b"{h}fill", &fill]);
    step_until(&mut quiet, "buffer-not-filled", |quiet| stats(quiet, owner).records_staged == 1);

    let parked = stats(&quiet, owner).admission_parked_total;
    client.send(&mut quiet.node, argv);
    step_until(&mut quiet, "not-parked", |quiet| {
        stats(quiet, owner).admission_parked_total > parked
    });
    quiet.disk.hold_barriers(None);
    assert_eq!(answered(&mut quiet, &mut filler), OK);
    answered(&mut quiet, &mut client)
}

/// The text a double is stored as, 327 bytes at the longest, is in no argument
/// and in no image.
#[test]
fn an_incrbyfloat_is_admitted_by_its_longest_text() {
    let reply = waits_for_its_whole_bound(&[], &[b"INCRBYFLOAT", b"{h}k", b"1e308"]);
    let digits = format!("{}", 1e308f64);
    assert_eq!(reply, format!("${}\r\n{digits}\r\n", digits.len()).into_bytes());
}

/// A document's key of the longest name, so the records that hold it alone are
/// more than [`LEFT`].
fn long_key() -> Vec<u8> {
    [b"{h}".to_vec(), vec![b'k'; 252]].concat()
}

/// The text of a document whose image is `slack` bytes shorter than the staging
/// buffer. At 600 the estimate of any edit of it is above an empty buffer and
/// bounds nothing.
fn near_capacity_text(slack: usize) -> Vec<u8> {
    let head = br#"{"n":1,"b":true,"s":"ab","a":[1,2,3],"p":""#;
    let text = |pad: usize| [head, &vec![b'x'; pad][..], br#""}"#].concat();
    let image = |pad: usize| JsonParser::new().parse(&text(pad)).expect("a document").len();
    let most = inf_log::DEFAULT_STAGING_BYTES as usize - FRAMING - slack;
    text(most - (image(most) - most))
}

/// A document's record and its expiry's are reserved together, expiry or not.
/// One byte past an empty buffer no retry can pass, so the refusal says so,
/// and `-BUSY` is not answered for ever.
#[test]
fn a_document_that_leaves_no_room_for_its_expiry_is_too_large() {
    let (ns, key) = (inf_log::NsId(16), &b"{h}d"[..]);
    let most = inf_log::DEFAULT_STAGING_BYTES as usize - FRAMING;
    let text = |pad: usize| [br#"{"n":1,"p":""#, &vec![b'x'; pad][..], br#""}"#].concat();
    let record = |pad: usize| {
        let document = JsonParser::new().parse(&text(pad)).expect("a document");
        let (lineage, idoc) = (inf_log::DocLineage::FIRST, &document[..]);
        inf_log::MutationEffect::DocFull { ns, key, lineage, version: 0, idoc }.encoded_len()
    };
    let at = u64::MAX;
    let expiry = inf_log::MutationEffect::ExpireAt { ns, at_unix_ms: at, key }.encoded_len();
    let overhead = record(most) - most;
    let of_record = |bytes: usize| {
        let pad = bytes - overhead;
        assert_eq!(record(pad), bytes, "the document's record is of another length");
        text(pad)
    };
    let mut quiet = Quiet::boot_scenario(&scenario(), 0);
    let mut client = client_of(&mut quiet, 0, b"everysec");
    for (what, bytes) in [("alone", most), ("one byte over", most - expiry + 1)] {
        let text = of_record(bytes);
        let refused = quiet.call(&mut client, &[b"JSON.SET", key, b"$", &text], "JSON.SET");
        let line = String::from_utf8_lossy(&refused);
        assert_eq!(line, "-ERR document too large for durable log staging\r\n", "{what}");
        assert_eq!(quiet.call(&mut client, &[b"EXISTS", key], "EXISTS"), b":0\r\n", "{what}");
    }
    step_until(&mut quiet, "buffer-not-empty", |quiet| {
        (0..2).all(|cell| stats(quiet, cell).records_staged == 0)
    });
    let text = of_record(most - expiry);
    assert_eq!(quiet.call(&mut client, &[b"JSON.SET", key, b"$", &text], "JSON.SET"), OK);
}

/// `JSON.DEL` of the root stages the key's `Delete` and meets no late check.
#[test]
fn a_document_near_the_buffers_size_is_deleted_within_its_charge() {
    let (key, text) = (long_key(), near_capacity_text(600));
    let set: &[&[u8]] = &[b"JSON.SET", &key, b"$", &text];
    assert_eq!(waits_for_its_whole_bound(&[set], &[b"JSON.DEL", &key]), b":1\r\n");
}

/// A number patched in place: its delta here, and below the whole image its
/// cadence owes after 64 of them.
#[test]
fn a_document_near_the_buffers_size_is_patched_within_its_charge() {
    let (key, text) = (long_key(), near_capacity_text(600));
    let set: &[&[u8]] = &[b"JSON.SET", &key, b"$", &text];
    let patch: &[&[u8]] = &[b"JSON.NUMINCRBY", &key, b".n", b"1"];
    assert_eq!(waits_for_its_whole_bound(&[set], patch), b"$1\r\n2\r\n");
}

/// Patches the store counts before it owes the log the whole document
/// (`DOC_FULL_AFTER_DELTAS`).
const DELTAS: usize = 63;

/// The patch that owes the document whole meets another record in the buffer,
/// so the image has no room. Oracle: it is refused, and passes once the buffer
/// is out. Its document patched before any late check, it ends the node.
#[test]
fn a_document_near_the_buffers_size_is_logged_whole_only_where_it_fits() {
    let mut quiet = Quiet::boot_scenario(&scenario(), 0);
    let mut client = client_of(&mut quiet, 0, b"everysec");
    let mut always = client_of(&mut quiet, 0, b"always");
    let (key, text) = (long_key(), near_capacity_text(600));
    let patch: &[&[u8]] = &[b"JSON.NUMINCRBY", &key, b".n", b"1"];
    let emptied = |quiet: &mut Quiet| {
        step_until(quiet, "buffer-not-empty", |quiet| {
            (0..2).all(|cell| stats(quiet, cell).records_staged == 0)
        });
    };
    assert_eq!(quiet.call(&mut client, &[b"JSON.SET", &key, b"$", &text], "JSON.SET"), OK);
    for _ in 0..DELTAS {
        emptied(&mut quiet);
        let number = quiet.call(&mut client, patch, "a patch");
        assert!(number.starts_with(b"$"), "a patch alone answered {number:?}");
    }

    let owner = hold_the_frame_slot(&mut quiet, &mut always);
    let beside: &[&[u8]] = &[b"SET", b"{h}s", &[b's'; 4_000]];
    assert_eq!(quiet.call(&mut client, beside, "SET"), OK);
    assert!(stats(&quiet, owner).records_staged > 0, "VACUOUS: the buffer is empty");
    let refused = quiet.call(&mut client, patch, "the patch that owes the document");
    assert!(refused.starts_with(b"-BUSY"), "it answered {refused:?}");
    quiet.disk.hold_barriers(None);
    emptied(&mut quiet);
    let number = quiet.call(&mut client, patch, "a patch");
    assert!(number.starts_with(b"$"), "a patch alone answered {number:?}");
}

/// `{V}`: an existing value, longer than any slack of an estimate.
static VALUE: [u8; 40_000] = [b'v'; 40_000];
/// `{A}`: an argument.
static ARGUMENT: [u8; 30_000] = [b'a'; 30_000];
/// Members of `{D}`: an operand is written at each, so an edit's image grows
/// by many times what its arguments charge.
const MEMBERS: usize = 200;

/// Every write row of the registry at its worst shapes over a long existing
/// value, a run a line, the judged command last. `k`, `l` and `m` are keys of
/// one cell, `far` one of another; `m` and `far` are absent; `{E}` is a value of
/// no bytes. A line that begins with `!` is refused before it stages anything: a
/// durable named namespace takes no `COPY`, no flush and no command over two
/// cells.
const SHAPES: &str = r#"
SET k {V} EX 100 | SET k v
SET k {V} EX 100 | SET k {A} EX 100
SET k {V} EX 100 | SET k v KEEPTTL
SET k {V} EX 100 | SET k v NX
SET k {V} EX 100 | SET k v XX GET
SET k {V} EX 100 | SET k v PXAT 1
JSON.SET k $ {D} | SET k v
JSON.SET k $ {D} | SET k v NX
SET k {V} EX 100 | SET k {E}
SETNX k {A}
SET k {V} EX 100 | SETNX k v
JSON.SET k $ {D} | SETNX k v
SET k {V} EX 100 | SETEX k 100 {A}
SET k {V} EX 100 | PSETEX k 100000 {A}
SET k {V} EX 100 | GETSET k {A}
SET k {V} EX 100 | GETDEL k
MSET k {V} l {V} | DEL k l k m
MSET k {V} l {V} | UNLINK k l k m
MSET k {V} l {V} | MSET k v k {A} l v l v
MSET k {V} l {V} | MSET k v l v m
MSET k {V} l {V} | MSET k v l
MSET k {V} l {V} | MSET k {E} l v k {E}
SET k {V} EX 100 | MSET k v l v
MSETNX k v k {A}
MSET k {V} l {V} | MSETNX m v k v l v
SET k {V} EX 100 | APPEND k {A}
SET k {V} EX 100 | SETRANGE k 5 v
SET k {V} EX 100 | SETRANGE k 60000 {A}
SET k 9 EX 100 | INCR k
SET k 9 EX 100 | DECR k
SET k -9 EX 100 | INCRBY k -9223372036854775000
SET k -9 EX 100 | DECRBY k 9223372036854775000
SET k -2.2250738585072014e-308 EX 100 | INCRBYFLOAT k 0
INCRBYFLOAT k 1e308
SET k {V} | EXPIRE k 100
JSON.SET k $ {D} | EXPIRE k 100
SET k {V} EX 100 | EXPIRE k 200 NX
SET k {V} | PEXPIRE k 100000
SET k {V} | EXPIREAT k 99999999999
SET k {V} | PEXPIREAT k 99999999999999
SET k {V} EX 100 | PERSIST k
SET k {V} | PERSIST k
SET k {V} | GETEX k EX 100
SET k {V} EX 100 | GETEX k
SET k {V} EX 100 | SET l {V} EX 100 | RENAME k l
SET k {V} EX 100 | RENAME k k
!SET k {V} EX 100 | RENAME k far
JSON.SET k $ {D} | EXPIRE k 100 | RENAME k l
MSET k {V} l {V} | RENAMENX k l
SET k {V} EX 100 | RENAMENX k m
!SET k {V} | SET far {V} | RENAMENX k far
!SET k {V} | COPY k l
!SET k {V} | FLUSHDB
!SET k {V} | FLUSHALL
JSON.SET k $ {D}
JSON.SET k $ {D} | EXPIRE k 100 | JSON.SET k $[*].s {J}
JSON.SET k $ {D} | JSON.SET k $ 1 NX
JSON.SET k $ {D} | JSON.DEL k
JSON.SET k $ {D} | JSON.DEL k $[*].n
JSON.SET k $ {D} | JSON.FORGET k
JSON.SET k $ {D} | JSON.FORGET k $[*].n
JSON.SET k $ {D} | JSON.NUMINCRBY k $[*].n 1
JSON.SET k $ {D} | EXPIRE k 100 | JSON.NUMINCRBY k $[0].n 1
JSON.SET k $ {D} | JSON.NUMMULTBY k $[*].n 2
JSON.SET k $ {D} | JSON.NUMMULTBY k $[0].n 2
JSON.SET k $ {D} | EXPIRE k 100 | JSON.STRAPPEND k $[*].s {J}
JSON.SET k $ {D} | JSON.TOGGLE k $[*].b
JSON.SET k $ {D} | JSON.TOGGLE k $[0].b
JSON.SET k $ {D} | JSON.CLEAR k $[*].a
JSON.SET k $ {D} | EXPIRE k 100 | JSON.ARRAPPEND k $[*].a {J}
JSON.SET k $ {D} | JSON.ARRINSERT k $[*].a 0 {J}
JSON.SET k $ {D} | JSON.ARRPOP k $[*].a
JSON.SET k $ {D} | JSON.ARRTRIM k $[*].a 0 0
JSON.SET k $ {D} | JSON.MERGE k $ {D}
JSON.MERGE k $ {D}
"#;

/// Rows no client names, beside the command whose legs they are where its keys
/// lie on two cells. A named namespace refuses it there, so no durable one
/// reaches them; the run asserts that refusal.
const LEGS: [(&str, &str); 2] = [("INF.TAKE", "RENAME k far"), ("INF.PUT", "RENAME k far")];

/// The names a run may use, and nothing else a run writes.
const KEYS: [&str; 4] = ["k", "l", "m", "far"];

/// The key a run calls `name`, of the run's own hash tag; `far` is owned by
/// the cell that does not own the tag.
fn key_of(name: &str, tag: &str) -> Vec<u8> {
    if name != "far" {
        return format!("{{{tag}}}{name}").into_bytes();
    }
    let router = SlotRouter::new_contiguous(2);
    let owner = |key: &[u8]| router.cell_of(SlotRouter::slot_of(key));
    let home = owner(format!("{{{tag}}}").as_bytes());
    let mut keys = (0..64).map(|n| format!("{{{tag}f{n}}}far").into_bytes());
    keys.find(|key| owner(key) != home).expect("a tag of the other cell")
}

fn argv_of(command: &str, tag: &str) -> Vec<Vec<u8>> {
    let member = r#"{"s":"ab","a":[1,2],"o":{"x":0},"n":1,"b":true}"#;
    let argument = |word: &str| match word {
        "{V}" => VALUE.to_vec(),
        "{A}" => ARGUMENT.to_vec(),
        "{E}" => Vec::new(),
        "{D}" => format!("[{}]", vec![member; MEMBERS].join(",")).into_bytes(),
        "{J}" => format!("\"{}\"", "j".repeat(2_000)).into_bytes(),
        name if KEYS.contains(&name) => key_of(name, tag),
        _ => word.as_bytes().to_vec(),
    };
    command.split(' ').map(argument).collect()
}

/// Every run, and whether its last command is refused.
fn runs() -> Vec<(&'static str, bool)> {
    let line = |line: &'static str| (line.trim_start_matches('!'), line.starts_with('!'));
    SHAPES.lines().filter(|line| !line.is_empty()).map(line).collect()
}

/// Runs the commands of `run` in turn under `tag`: the last one's reply. The
/// others are its setup and answer no error.
fn run_of(
    quiet: &mut Quiet,
    client: &mut MiniClient,
    (run, tag): (&str, &str),
    before_last: impl FnOnce(&mut Quiet),
) -> Vec<u8> {
    let commands: Vec<Vec<Vec<u8>>> =
        run.split(" | ").map(|command| argv_of(command, tag)).collect();
    let (last, setup) = commands.split_last().expect("a run has a command");
    let call = |quiet: &mut Quiet, client: &mut MiniClient, argv: &[Vec<u8>]| {
        let argv: Vec<&[u8]> = argv.iter().map(Vec::as_slice).collect();
        quiet.call(client, &argv, run)
    };
    for argv in setup {
        let reply = call(quiet, client, argv);
        assert!(!reply.starts_with(b"-"), "{run}: the setup answered {reply:?}");
    }
    before_last(quiet);
    call(quiet, client, last)
}

/// Every write row has a shape here, and each ran within its charge on both
/// routes: the allowance judges it. A new write row is red until it is placed.
#[test]
fn every_write_of_the_registry_stages_within_its_admission() {
    let runs = runs();
    let judged = |run: &str| run.rsplit(" | ").next().expect("a run has a command").to_string();
    let named = |run: &str| judged(run).split(' ').next().expect("a name").to_string();
    for meta in COMMANDS.iter().filter(|meta| meta.flags.contains(CmdFlags::WRITE)) {
        let leg = LEGS.iter().find(|(row, _)| *row == meta.name);
        let placed = match leg {
            Some((_, sender)) => runs.iter().any(|(run, _)| judged(run) == *sender),
            None => runs.iter().any(|(run, _)| named(run) == meta.name),
        };
        assert!(placed, "{} is a write with no shape in SHAPES", meta.name);
    }
    on_both_routes(b"everysec", |quiet, client| {
        let mut staged = std::collections::BTreeSet::new();
        for (run, refused) in &runs {
            for name in KEYS {
                quiet.call(client, &[b"DEL", &key_of(name, "h")], "DEL");
            }
            let mut before = 0;
            let reply = run_of(quiet, client, (run, "h"), |quiet| before = staged_total(quiet));
            let wrote = staged_total(quiet) > before;
            if *refused {
                assert!(reply.starts_with(b"-") && !wrote, "{run} was not refused");
            }
            if wrote {
                staged.insert(named(run));
            }
        }
        for name in runs.iter().filter(|(_, refused)| !refused).map(|(run, _)| named(run)) {
            assert!(staged.contains(&name), "VACUOUS {name}: no shape of it staged");
        }
    });
}

/// The head of a reply, for a message.
fn shown(reply: &[u8]) -> String {
    reply[..reply.len().min(48)].escape_ascii().to_string()
}

/// What a client reads of `key`: type, deadline and value.
fn read_key(quiet: &mut Quiet, client: &mut MiniClient, key: &[u8]) -> [Vec<u8>; 3] {
    let kind = quiet.call(client, &[b"TYPE", key], "TYPE");
    let deadline = quiet.call(client, &[b"PEXPIRETIME", key], "PEXPIRETIME");
    let get: &[u8] = if kind == b"+string\r\n" { b"GET" } else { b"JSON.GET" };
    let value = quiet.call(client, &[get, key], "GET");
    [kind, deadline, value]
}

/// The same of the keys of every run.
fn read_back(quiet: &mut Quiet, client: &mut MiniClient) -> Vec<(String, [Vec<u8>; 3])> {
    let mut read = Vec::new();
    for (n, (run, _)) in runs().iter().enumerate() {
        for name in KEYS {
            let key = key_of(name, &format!("r{n}"));
            read.push((format!("`{name}` after {run}"), read_key(quiet, client, &key)));
        }
    }
    read
}

/// The other half of the bound: what a write left is what a restart gives
/// back, for every shape, in the class whose replies promise it. A record that
/// is not staged is no stop anywhere else (`write-not-recovered`). A plain
/// `SET` over a key with a deadline is one of them: its `StringSet` record
/// clears the deadline at replay.
#[test]
fn every_write_of_the_registry_recovers_what_it_left() {
    let scenario = scenario();
    let mut quiet = Quiet::boot_scenario(&scenario, 0);
    let mut client = client_of(&mut quiet, 0, b"always");
    for (n, (run, _)) in runs().into_iter().enumerate() {
        run_of(&mut quiet, &mut client, (run, &format!("r{n}")), |_| {});
    }
    let left = read_back(&mut quiet, &mut client);
    for (what, reply) in [
        ("a string", &b"+string\r\n"[..]),
        ("a document", b"+ReJSON-RL\r\n"),
        ("no key", b"+none\r\n"),
    ] {
        assert!(left.iter().any(|(_, read)| read[0] == reply), "VACUOUS: no run leaves {what}");
    }
    let dated = left.iter().filter(|(_, read)| !read[1].starts_with(b":-")).count();
    assert!(dated > 0, "VACUOUS: no run leaves a deadline");

    let mut quiet = quiet.cut_and_reboot(&scenario);
    let mut client = MiniClient::connect(&mut quiet.node, 0);
    assert_eq!(quiet.call(&mut client, &[b"INF.NS", b"USE", b"always"], "USE"), OK);
    for ((what, left), (_, found)) in left.iter().zip(read_back(&mut quiet, &mut client)) {
        for (n, read) in ["type", "deadline", "value"].iter().enumerate() {
            assert!(
                left[n] == found[n],
                "write-not-recovered: the {read} of {what} was {} and came back {}",
                shown(&left[n]),
                shown(&found[n])
            );
        }
    }
}

/// A plain `SET` is staged from its arguments, and the key it wrote had a
/// deadline. The record says nothing of it: at replay the `StringSet` clears
/// it, so the deadline does not come back with the older records.
#[test]
fn a_plain_set_clears_a_deadline_that_a_restart_does_not_bring_back() {
    let scenario = scenario();
    let mut quiet = Quiet::boot_scenario(&scenario, 0);
    let mut client = client_of(&mut quiet, 0, b"always");
    let own = [&b"{h}set"[..], b"{h}pexpire"];
    let far = key_of("far", "h");
    let keys = [own[0], own[1], &far];
    for key in keys {
        assert_eq!(quiet.call(&mut client, &[b"SET", key, b"old", b"EX", b"100"], "SET"), OK);
        assert_eq!(quiet.call(&mut client, &[b"PEXPIRE", key, b"50000"], "PEXPIRE"), b":1\r\n");
        assert_eq!(quiet.call(&mut client, &[b"SET", key, b"new"], "SET"), OK);
    }
    let dated: &[&[u8]] = &[b"SET", b"{h}dated", b"old", b"EX", b"100"];
    assert_eq!(quiet.call(&mut client, dated, "SET"), OK);

    let mut quiet = quiet.cut_and_reboot(&scenario);
    let mut client = MiniClient::connect(&mut quiet.node, 0);
    assert_eq!(quiet.call(&mut client, &[b"INF.NS", b"USE", b"always"], "USE"), OK);
    for key in keys {
        assert_eq!(quiet.call(&mut client, &[b"GET", key], "GET"), b"$3\r\nnew\r\n");
        assert_eq!(quiet.call(&mut client, &[b"PEXPIRETIME", key], "PEXPIRETIME"), b":-1\r\n");
    }
    let kept = quiet.call(&mut client, &[b"PTTL", b"{h}dated"], "PTTL");
    assert!(!kept.starts_with(b":-"), "VACUOUS: no deadline outlives a restart: {kept:?}");
}

/// Every command that edits, replaces or removes the document `k`, and some
/// that are refused over one.
const NEAR_EDITS: &str = r#"
JSON.SET k .n 7
JSON.SET k .q 7
JSON.SET k $ 1
JSON.SET k $ 1 NX
JSON.DEL k
JSON.DEL k .n
JSON.DEL k .p
JSON.FORGET k
JSON.NUMINCRBY k .n 1
JSON.NUMINCRBY k .n 1.5
JSON.NUMMULTBY k .n 3
JSON.STRAPPEND k .s "abc"
JSON.STRAPPEND k .p "abc"
JSON.STRAPPEND k .p {J}
JSON.TOGGLE k .b
JSON.CLEAR k .a
JSON.CLEAR k $
JSON.ARRAPPEND k .a 5
JSON.ARRAPPEND k .a {J}
JSON.ARRINSERT k .a 0 5
JSON.ARRPOP k .a
JSON.ARRTRIM k .a 0 0
JSON.MERGE k $ {"n":9}
JSON.MERGE k $ {"p":null}
EXPIRE k 100
EXPIRE k 0
PERSIST k
RENAME k l
SET k v NX
SET k v
SETNX k v
GETDEL k
DEL k
MSETNX l v k v
MSET l v k v
"#;

/// Steps a frame slot is held for while an edit is answered or waits.
const HELD_STEPS: usize = 200;

/// The reply of `argv`, sent while another write waits in the buffer for the
/// frame slot. The slot is freed after [`HELD_STEPS`], for an edit that waits.
fn behind_another_write(
    quiet: &mut Quiet,
    (client, always): (&mut MiniClient, &mut MiniClient),
    argv: &[&[u8]],
) -> Vec<u8> {
    let owner = hold_the_frame_slot(quiet, always);
    let beside: &[&[u8]] = &[b"SET", b"{h}s", &[b's'; 1_000]];
    assert_eq!(quiet.call(client, beside, "SET"), OK);
    assert!(stats(quiet, owner).records_staged > 0, "VACUOUS: the buffer is empty");
    client.send(&mut quiet.node, argv);
    let mut reply = None;
    for _ in 0..HELD_STEPS {
        quiet.step();
        reply = reply.or_else(|| client.recv(&mut quiet.node));
    }
    quiet.disk.hold_barriers(None);
    reply.unwrap_or_else(|| answered(quiet, client))
}

/// Runs `edit` over the document `text`, cuts the power and boots; whether the
/// edit was refused. Oracle: a refusal changed nothing, and what a client read
/// before the cut it reads after it.
fn edit_near_the_buffers_size(edit: &str, text: &[u8], behind: bool) -> bool {
    let scenario = scenario();
    let mut quiet = Quiet::boot_scenario(&scenario, 0);
    let mut client = client_of(&mut quiet, 0, b"everysec");
    let mut always = client_of(&mut quiet, 0, b"always");
    let keys = [key_of("k", "h"), key_of("l", "h")];
    let read = |quiet: &mut Quiet, client: &mut MiniClient| {
        [&keys[0], &keys[1]].map(|key| read_key(quiet, client, key))
    };
    let set: &[&[u8]] = &[b"JSON.SET", &keys[0], b"$", text];
    assert_eq!(quiet.call(&mut client, set, "JSON.SET"), OK);
    let first = read(&mut quiet, &mut client);
    let argv = argv_of(edit, "h");
    let argv: Vec<&[u8]> = argv.iter().map(Vec::as_slice).collect();
    let reply = if behind {
        behind_another_write(&mut quiet, (&mut client, &mut always), &argv)
    } else {
        quiet.call(&mut client, &argv, edit)
    };
    let refused = reply.starts_with(b"-");
    let left = read(&mut quiet, &mut client);
    assert!(!refused || left == first, "{edit}: refused, and it changed a key");

    // The reply of a later `always` write of the cell promises every record
    // staged before it. Its client is a new one: `always` can owe a reply yet.
    let mut last = client_of(&mut quiet, 0, b"always");
    assert_eq!(quiet.call(&mut last, &[b"SET", b"{h}", b"w"], "SET"), OK);
    let mut quiet = quiet.cut_and_reboot(&scenario);
    let mut client = MiniClient::connect(&mut quiet.node, 0);
    assert_eq!(quiet.call(&mut client, &[b"INF.NS", b"USE", b"everysec"], "USE"), OK);
    let found = read(&mut quiet, &mut client);
    assert!(left == found, "write-not-recovered: {edit}, which answered {}", shown(&reply));
    refused
}

fn edits_near_the_buffers_size(slack: usize, behind: bool) {
    let text = near_capacity_text(slack);
    let edits: Vec<&str> = NEAR_EDITS.lines().filter(|line| !line.is_empty()).collect();
    let refused =
        edits.iter().filter(|edit| edit_near_the_buffers_size(edit, &text, behind)).count();
    assert!(refused > 0, "VACUOUS: no edit was refused");
    assert!(refused < edits.len(), "VACUOUS: every edit was refused");
}

/// Alone the buffer is empty, and the document's own bound judges the edit.
#[test]
fn an_edit_900_bytes_under_the_buffers_size_recovers() {
    edits_near_the_buffers_size(900, false);
}

/// Another write in the buffer: an image that would fit alone does not.
#[test]
fn an_edit_900_bytes_under_the_buffers_size_recovers_behind_another_write() {
    edits_near_the_buffers_size(900, true);
}

/// So near that a small edit's estimate is over the whole buffer: it does not
/// wait for the frame slot, and the document's own bytes are judged by the
/// room beside the other write.
#[test]
fn an_edit_100_bytes_under_the_buffers_size_recovers_behind_another_write() {
    edits_near_the_buffers_size(100, true);
}
