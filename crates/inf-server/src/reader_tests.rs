//! A connection's reader at its queue's marks (ADR-0229 D7), over real cells and frames: the parse
//! stops before the frame the queue does not admit, the buffers the receive completed before its
//! disarm landed are kept (the rig's driver applies no disarm, so every later buffer is one), and
//! the resume pass parses them before the inbox, in order, arming the receive once they ran out.

use inf_foundation::time::Clock;

use super::wire_rig::{Rig, frame};
use super::*;
use crate::limits::{CONN_QUEUE_BYTES_HIGH_WATER, CONN_RESUME_PASS_BYTES};

/// The one client, on cell 0, and the second of the tests that need two.
const CLIENT: RawFd = 41;
const OTHER: RawFd = 42;

/// Scheduler rounds a drain may take before the test calls it stalled.
const ROUNDS_MAX: usize = 256;

/// The commands behind a pipeline's remote head: past the count's high water and the pump's
/// window by a queue more, so a stopped reader keeps bytes after the pump took a window.
const BEHIND_HEAD: usize = 2 * CONN_QUEUE_ENTRIES_HIGH_WATER + PENDING_REPLIES_MAX;

/// A `GET` of `head`, a key of cell 1, then an `ECHO` of each number: the remote head holds the
/// pump, so PARSE queues every command behind it, and each reply names its command.
fn numbered(head: &[u8], numbers: core::ops::Range<usize>) -> Vec<u8> {
    let mut bytes = frame(&[b"GET", head]);
    for number in numbers {
        bytes.extend_from_slice(&frame(&[b"ECHO", number.to_string().as_bytes()]));
    }
    bytes
}

/// What the client reads for [`numbered`]: the absent head, then every number once, in order.
fn numbered_replies(numbers: core::ops::Range<usize>) -> Vec<u8> {
    let mut bytes = b"$-1\r\n".to_vec();
    for number in numbers {
        let digits = number.to_string();
        bytes.extend_from_slice(format!("${}\r\n{digits}\r\n", digits.len()).as_bytes());
    }
    bytes
}

fn node(rig: &Rig) -> &NodeInfo {
    &rig.cells[0].plane.shared.node
}

/// Cell 0's one connection: its queued entries, and whether its reader is open.
fn reader(rig: &Rig) -> (usize, bool) {
    let mut read = None;
    rig.cells[0].plane.shared.conns.borrow_mut().for_each_mut(|conn| {
        let queued = conn.queue.len();
        read = conn.slot_parts().reader().map(|reader| (queued, reader.is_open()));
    });
    read.expect("one connection with a reader on cell 0")
}

/// Rounds until the client read `expected`, then its reader open and its receive armed once more.
fn drained(rig: &mut Rig, fd: RawFd, arms: usize, expected: &[u8]) {
    for _ in 0..ROUNDS_MAX {
        if rig.written(0, fd).len() >= expected.len() {
            break;
        }
        rig.rounds(1);
    }
    assert!(rig.written(0, fd) == expected, "reader-order: every command once, in order");
    rig.rounds(2);
    assert_eq!(rig.recv_arms(0, fd), arms + 1, "armed again once, when the stash ran out");
}

/// The count's mark: 1,024 entries and no more, though the take holds twice as many commands.
/// The rest waits in the carry and the stash, and runs in order once the head's reply comes.
#[test]
fn a_pipeline_past_the_count_stops_there_and_resumes_in_order() {
    let mut rig = Rig::new(2);
    let head = rig.key_on(1, "count");
    rig.accept(0, CLIENT);
    let arms = rig.recv_arms(0, CLIENT);
    rig.freeze(1, true);
    rig.send(0, CLIENT, &numbered(&head, 0..BEHIND_HEAD));
    rig.rounds(1);
    // The pump took its window of the queue the parse filled to its mark, less the head's entry.
    let (queued, open) = reader(&rig);
    let filled = CONN_QUEUE_ENTRIES_HIGH_WATER - PENDING_REPLIES_MAX;
    assert_eq!((queued, open), (filled, false), "queue-count: the parse stopped at the mark");
    assert_eq!(node(&rig).conn_stops.get(), 1);
    assert_eq!(node(&rig).conn_recv_disarms.get(), 1);
    let kept = node(&rig).conn_stash_bytes_max.get();
    assert!(kept > 0, "engagement: buffers arrived after the stop");
    rig.freeze(1, false);
    drained(&mut rig, CLIENT, arms, &numbered_replies(0..BEHIND_HEAD));
    assert_eq!(reader(&rig), (0, true));
}

/// The byte mark: the account passes the mark less one by one frame at most, whatever a receive
/// buffer completes and whatever arrives after the stop. The bound is computed from the mark and
/// the frame's flat bytes: an argument count, three end offsets and the arguments.
#[test]
fn a_pipeline_past_the_byte_mark_is_bounded_by_the_mark_and_one_frame() {
    const VALUE: usize = 1500;
    const SETS: usize = 2200;
    let mut rig = Rig::new(2);
    let head = rig.key_on(1, "bytes");
    rig.accept(0, CLIENT);
    let arms = rig.recv_arms(0, CLIENT);
    rig.freeze(1, true);
    let value = [b'v'; VALUE];
    let set = frame(&[b"SET", &head, &value]);
    let sets: Vec<u8> = set.iter().copied().cycle().take(SETS * set.len()).collect();
    // A round's take is a part of the pool, so the tail arrives over several.
    for part in sets.chunks(200 * 4096) {
        rig.send(0, CLIENT, part);
        rig.rounds(1);
    }
    let flat = (4 + 4 * 3 + 3 + head.len() + VALUE) as u64;
    let peak = node(&rig).conn_queue_bytes_max.get();
    assert!(peak >= CONN_QUEUE_BYTES_HIGH_WATER, "engagement: the queue reached its mark: {peak}");
    let bound = CONN_QUEUE_BYTES_HIGH_WATER - 1 + flat;
    assert!(peak <= bound, "queue-bytes: {peak} B past the mark and one frame, {bound} B");
    assert!(node(&rig).conn_stash_bytes_max.get() > 0, "engagement: a tail after the stop");
    rig.freeze(1, false);
    drained(&mut rig, CLIENT, arms, &b"+OK\r\n".repeat(SETS));
    let peak = node(&rig).conn_queue_bytes_max.get();
    assert!(peak <= bound, "queue-bytes: {peak} B after the resumes, past {bound} B");
    assert!(node(&rig).conn_stops.get() > 1, "engagement: a resumed parse stopped again");
}

/// With the loop's remote-first ordering the head's reply wakes the pump in the pass before PARSE,
/// so the reader resumes there and the same iteration's PARSE finds a resume owed and a new buffer
/// of the connection in its inbox: the kept bytes parse first.
#[test]
fn kept_bytes_parse_before_the_inbox() {
    let mut rig = Rig::remote_first(2);
    let head = rig.key_on(1, "order");
    rig.accept(0, CLIENT);
    let arms = rig.recv_arms(0, CLIENT);
    let pipeline = numbered(&head, 0..BEHIND_HEAD);
    let (first, tail) = pipeline.split_at(pipeline.len() - 64);
    rig.send(0, CLIENT, first);
    rig.rounds(1);
    assert!(!reader(&rig).1, "engagement: the first bytes stop the reader");
    rig.send(0, CLIENT, tail);
    drained(&mut rig, CLIENT, arms, &numbered_replies(0..BEHIND_HEAD));
}

/// A `DEBUG SLEEP` behind the head starts a stall in the EXECUTE whose pops resume the reader: the
/// pass is owed while PARSE is held, and it runs at the stall's end, the replies in order.
#[test]
fn a_pass_owed_under_a_stall_runs_at_its_end() {
    let mut rig = Rig::new(2);
    let head = rig.key_on(1, "stall");
    rig.accept(0, CLIENT);
    let arms = rig.recv_arms(0, CLIENT);
    // The sleep is the queue's last entry the first parse admits, so the pops that follow the head
    // leave the queue empty in the pass that stalls the cell.
    let last = CONN_QUEUE_ENTRIES_HIGH_WATER - 2;
    let mut pipeline = numbered(&head, 0..last);
    pipeline.extend_from_slice(&frame(&[b"DEBUG", b"SLEEP", b"1"]));
    let kept = numbered(&head, last..BEHIND_HEAD);
    pipeline.extend_from_slice(&kept[frame(&[b"GET", &head]).len()..]);
    rig.send(0, CLIENT, &pipeline);
    rig.rounds(4);
    let shared = &rig.cells[0].plane.shared;
    assert!(shared.stall_until.get() > rig.clock.now(), "engagement: DEBUG SLEEP stalls the cell");
    assert!(shared.resume_owed.get(), "engagement: the stalled pass's pops resumed the reader");
    let passes = shared.node.resume_passes.get();
    rig.rounds(8);
    assert_eq!(node(&rig).resume_passes.get(), passes, "PARSE is held, and the pass with it");
    rig.clock.advance(Nanos::from_secs(2));
    let mut expected = numbered_replies(0..last);
    expected.extend_from_slice(b"+OK\r\n");
    expected.extend_from_slice(&numbered_replies(last..BEHIND_HEAD)[b"$-1\r\n".len()..]);
    drained(&mut rig, CLIENT, arms, &expected);
}

/// Two readers whose stashes are each past a pass's budget: every pass feeds at most the budget, a
/// frame and two receive buffers, the pass its budget cut leaves itself owed and goes on at the
/// reader it cut, and both run out with their replies whole.
#[test]
fn a_pass_stops_at_its_budget_and_goes_on_there() {
    const VALUE: usize = 3000;
    let mut rig = Rig::new(2);
    let head = rig.key_on(1, "budget");
    let local = rig.key_on(0, "budget");
    let clients = [CLIENT, OTHER];
    for fd in clients {
        rig.accept(0, fd);
    }
    let arms = clients.map(|fd| rig.recv_arms(0, fd));
    rig.freeze(1, true);
    let set = frame(&[b"SET", &local, &[b'v'; VALUE]]);
    // The pump's window, the queue's mark, then two budgets kept.
    let behind = 3 * CONN_RESUME_PASS_BYTES + CONN_QUEUE_BYTES_HIGH_WATER;
    let sets = usize::try_from(behind).expect("fits") / set.len() + PENDING_REPLIES_MAX;
    let mut pipeline = frame(&[b"GET", &head]);
    (0..sets).for_each(|_| pipeline.extend_from_slice(&set));
    for part in pipeline.chunks(100 * 4096) {
        for fd in clients {
            rig.send(0, fd, part);
        }
        rig.rounds(1);
    }
    let kept = node(&rig).conn_stash_bytes_max.get();
    assert!(kept > CONN_RESUME_PASS_BYTES, "engagement: a stash past the budget: {kept}");
    rig.freeze(1, false);
    let expected = [b"$-1\r\n".to_vec(), b"+OK\r\n".repeat(sets)].concat();
    for (fd, arms) in clients.into_iter().zip(arms) {
        drained(&mut rig, fd, arms, &expected);
    }
    let counters = node(&rig);
    let bound = CONN_RESUME_PASS_BYTES + (set.len() + 2 * 4096) as u64;
    let peak = counters.resume_pass_bytes_max.get();
    assert!(peak <= bound, "resume-budget: a pass fed {peak} B, past {bound} B");
    let (passes, laps) = (counters.resume_passes.get(), counters.resume_laps.get());
    assert!(passes > laps, "engagement: the budget cut a pass: {passes} passes, {laps} laps");
}
