//! A connection's reader at its queue's marks (ADR-0229 D7), over real cells and frames: the parse
//! stops before the frame the queue does not admit, the buffers the receive completed before its
//! disarm landed are kept (the rig's driver applies no disarm, so every later buffer is one), and
//! the resume pass parses them before the inbox, in order, arming the receive once they ran out.

use inf_foundation::fault::{self, FaultSpec};
use inf_foundation::time::Clock;
use inf_runtime::LoopConfig;

use super::wire_rig::{Rig, frame};
use super::*;
use crate::limits::{
    CONN_QUEUE, CONN_QUEUE_BYTES_HIGH_WATER, CONN_QUEUE_ENTRIES_HIGH_WATER, CONN_RESUME_PASS_BYTES,
};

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

/// Cell 0's `conn-queue` row: the most entries a queue held, and the stops on the count.
fn queue_row(rig: &Rig) -> (u32, u64) {
    let row = rig.cells[0].plane.shared.census.row("conn-queue").expect("a queue was built");
    (row.high_water, row.crossings)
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
    assert_eq!(node(&rig).conn_stash_bytes_moved.get(), 0, "an open reader moves nothing");
    rig.send(0, CLIENT, &numbered(&head, 0..BEHIND_HEAD));
    rig.rounds(1);
    // The pump took what its reply account has receivers for, the head's among them, and the one
    // it holds (ADR-0229 D8), of the queue the parse filled to its mark.
    let (queued, open) = reader(&rig);
    let receivers = crate::limits::reply_receivers(2).expect("the widest fits") as usize;
    let filled = CONN_QUEUE_ENTRIES_HIGH_WATER - receivers - 1;
    assert_eq!((queued, open), (filled, false), "queue-count: the parse stopped at the mark");
    assert_eq!(node(&rig).conn_stops.get(), 1);
    assert_eq!(node(&rig).conn_recv_disarms.get(), 1);
    assert_eq!(queue_row(&rig), (CONN_QUEUE.entries_max(), 1), "queue-count: full once");
    rig.freeze(1, false);
    drained(&mut rig, CLIENT, arms, &numbered_replies(0..BEHIND_HEAD));
    assert_eq!(reader(&rig), (0, true));
    let stops = node(&rig).conn_stops.get();
    assert_eq!(queue_row(&rig), (CONN_QUEUE.entries_max(), stops), "one crossing a stop");
    // A stopped reader's later buffers are no carry's: a partial frame and a buffer at most.
    let carry = node(&rig).conn_carry_bytes_max.get();
    let bound = (frame(&[b"ECHO", b"2304"]).len() + 4096) as u64;
    assert!(carry > 0 && carry <= bound, "carry-bound: {carry} B carried, past {bound} B");
    let kept = node(&rig).conn_stash_bytes_max.get();
    assert!(kept > 0, "engagement: buffers arrived after the stop");
    // Growth alone moves a kept byte, under twice each, and no slice does.
    let moved = node(&rig).conn_stash_bytes_moved.get();
    assert!(moved > 0 && moved < 2 * kept, "stash-work: {moved} B moved to keep {kept} B");
}

/// The byte mark: the account passes the mark less one by one frame at most, whatever a receive
/// buffer completes and whatever arrives after the stop. The bound is computed from the mark and
/// the frame's flat bytes: an argument count, three end offsets and the arguments.
#[test]
fn a_pipeline_past_the_byte_mark_is_bounded_by_the_mark_and_one_frame() {
    const VALUE: usize = 1500;
    const SETS: usize = 2200;
    let mut rig = Rig::with_binary_pool(2);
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
    assert_eq!(node(&rig).conn_recv_disarms.get(), 1, "a resumed reader's stop disarms nothing");
    assert!(node(&rig).conn_stops.get() > 1, "engagement: a resumed parse stopped again");
    assert_eq!(queue_row(&rig).1, 0, "a stop on the bytes crosses no cap");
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
    // The cell parks between its polls: the veto does not spin it for the stall.
    let spin = LoopConfig::default().spin_iters;
    let cell = &mut rig.cells[0];
    let (mut polls, mut most) = (0, 0);
    for _ in 0..4 * spin {
        let ran = cell.reactor.run_iteration(&mut cell.plane).expect("the script never fails");
        polls = if ran.parked || ran.had_work { 0 } else { polls + 1 };
        most = most.max(polls);
    }
    assert!(cell.plane.shared.resume_owed.get(), "engagement: the pass is owed still");
    assert!(most <= spin, "stall-spun: {most} polls without work, a spin of {spin}");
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
    let mut rig = Rig::with_binary_pool(2);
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
    let last = rig.cells[0].plane.shared.conns.borrow().indices() - 1;
    let mut reached = false;
    for _ in 0..ROUNDS_MAX {
        reached |= rig.cells[0].plane.shared.resume_cursor.get() == last;
        rig.rounds(1);
    }
    for (fd, arms) in clients.into_iter().zip(arms) {
        drained(&mut rig, fd, arms, &expected);
    }
    let counters = node(&rig);
    let bound = CONN_RESUME_PASS_BYTES + (set.len() + 2 * 4096) as u64;
    let peak = counters.resume_pass_bytes_max.get();
    assert!(peak <= bound, "resume-budget: a pass fed {peak} B, past {bound} B");
    assert!(reached, "resume-cursor: the pass goes on at the last reader it cut");
    let (passes, laps) = (counters.resume_passes.get(), counters.resume_laps.get());
    assert!(passes > laps, "engagement: the budget cut a pass: {passes} passes, {laps} laps");
}

/// How a client's stream ends.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum End {
    Eof,
    Reset,
}

impl End {
    fn deliver(self, rig: &Rig) {
        match self {
            End::Eof => rig.eof(0, CLIENT),
            End::Reset => rig.reset(0, CLIENT),
        }
    }
}

/// Behind the head, `SET`s past the count's mark twice over: a reader that resumed stops again.
const PAST_TWO_STOPS: usize = 3 * CONN_QUEUE_ENTRIES_HIGH_WATER + PENDING_REPLIES_MAX;

fn sets(names: &[Vec<u8>]) -> Vec<u8> {
    names.iter().flat_map(|name| frame(&[b"SET", name, b"v"])).collect()
}

/// A pipeline cell 1 holds, `behind` queued past its head: the reader stops, a tail kept.
fn stopped(rig: &mut Rig, behind: &[u8]) {
    let head = rig.key_on(1, "head");
    rig.accept(0, CLIENT);
    rig.freeze(1, true);
    rig.send(0, CLIENT, &[frame(&[b"GET", &head]), behind.to_vec()].concat());
    rig.rounds(1);
    assert!(!reader(rig).1, "engagement: the reader stopped");
}

/// Rounds until the pump's pops made cell 0's reader resuming: the next PARSE owes it a pass.
fn resuming(rig: &mut Rig) {
    for _ in 0..ROUNDS_MAX {
        if rig.cells[0].plane.shared.resume_owed.get() {
            return;
        }
        rig.rounds(1);
    }
    panic!("engagement: no pop resumed the reader");
}

/// Rounds until the client's slot is vacant, its descriptor closed once.
fn vacated(rig: &mut Rig) {
    for _ in 0..ROUNDS_MAX {
        if rig.cells[0].plane.connections() == 0 {
            break;
        }
        rig.rounds(1);
    }
    assert_eq!(rig.cells[0].plane.connections(), 0, "reader-close: the slot is held");
    assert_eq!(rig.closed(0), [CLIENT], "reader-close: one close");
    // A flag a reader that ended left set is cleared by the pass that finds none.
    rig.rounds(1);
    assert!(!rig.cells[0].plane.shared.resume_owed.get(), "reader-close: a pass is owed");
}

/// How many of `names` exist, read by a second client.
fn existing(rig: &mut Rig, names: &[Vec<u8>]) -> usize {
    if rig.recv_arms(0, OTHER) == 0 {
        rig.accept(0, OTHER);
    }
    let mut count = 0;
    for batch in names.chunks(PENDING_REPLIES_MAX) {
        let argv: Vec<&[u8]> =
            core::iter::once(&b"EXISTS"[..]).chain(batch.iter().map(Vec::as_slice)).collect();
        let before = rig.written(0, OTHER).len();
        rig.send(0, OTHER, &frame(&argv));
        rig.rounds(2);
        let reply = String::from_utf8(rig.written(0, OTHER)[before..].to_vec()).expect("ascii");
        let digits = reply.trim_start_matches(':').trim_end();
        count += digits.parse::<usize>().expect("an integer reply");
    }
    count
}

/// An end of stream or a reset at a reader that is stopped, or that a pop just resumed: the reader
/// moves whole with its slot, every byte read before the end runs (ADR-0123 A2), it stops and
/// resumes as before, and nothing is pushed for its receive again (ADR-0196 A1.3).
#[test]
fn an_end_at_a_reader_that_keeps_bytes_runs_every_one_of_them() {
    for end in [End::Eof, End::Reset] {
        for resumed in [false, true] {
            let at = format!("{end:?}, resumed {resumed}");
            let mut rig = Rig::new(2);
            let names = rig.keys_on(0, "end", PAST_TWO_STOPS);
            stopped(&mut rig, &sets(&names));
            let arms = rig.recv_arms(0, CLIENT);
            if resumed {
                rig.freeze(1, false);
                resuming(&mut rig);
            }
            // The next reap dispatches the end ahead of PARSE and the pass.
            assert!(!reader(&rig).1, "engagement: {at}: the end meets kept bytes");
            end.deliver(&rig);
            rig.rounds(1);
            rig.freeze(1, false);
            vacated(&mut rig);
            assert_eq!(existing(&mut rig, &names), names.len(), "pre-eof-unrun: {at}");
            if end == End::Eof {
                let owed = [b"$-1\r\n".to_vec(), b"+OK\r\n".repeat(names.len())].concat();
                assert!(rig.written(0, CLIENT) == owed, "reader-order: {at}");
            }
            assert_eq!(rig.recv_arms(0, CLIENT), arms, "armed-after-end: {at}");
            let counters = node(&rig);
            assert_eq!(counters.conn_recv_disarms.get(), 1, "disarmed-after-end: {at}");
            // A reader that ended as it resumed may run its bytes inline, its pump parked.
            if !resumed {
                assert!(counters.conn_stops.get() > 1, "engagement: {at}: a second stop");
                assert!(counters.closed_reader_resumes.get() > 0, "engagement: {at}: a resume");
            }
        }
    }
}

/// A `QUIT` the pump dequeues while the reader is stopped, or just resumed by the pops before it,
/// or that the pass reads from the kept bytes, on a slot that is active, half-closed or draining:
/// every command before it ran and none behind it does (ADR-0123 A2 rule 3), the reader gone with
/// what it kept. An active slot's receive, disarmed by the stop, is armed once for its end of
/// stream (ADR-0196 A1.3); a reader whose stream ended pushes nothing.
#[test]
fn nothing_behind_a_quit_runs_whatever_the_readers_input() {
    let behind = CONN_QUEUE_ENTRIES_HIGH_WATER;
    // Past the window the pump took ahead of the held reply; the last entries before the low
    // water; and past the queue the first parse filled.
    let places = [("stopped", 300), ("resuming", behind - 10), ("kept", behind + 600)];
    for (place, quit_at) in places {
        for end in [None, Some(End::Eof), Some(End::Reset)] {
            let at = format!("{place}, {end:?}");
            let mut rig = Rig::new(2);
            let names = rig.keys_on(0, "quit", PAST_TWO_STOPS);
            let (before, after) = names.split_at(quit_at);
            let pipeline = [sets(before), frame(&[b"QUIT"]), sets(after)].concat();
            stopped(&mut rig, &pipeline);
            let arms = rig.recv_arms(0, CLIENT);
            if let Some(end) = end {
                end.deliver(&rig);
                // The reset's close, then its `Closed`: the slot drains before the peer answers.
                rig.rounds(2);
            }
            rig.freeze(1, false);
            vacated(&mut rig);
            assert_eq!(existing(&mut rig, after), 0, "post-quit-ran: {at}");
            assert_eq!(rig.recv_arms(0, CLIENT) - arms, usize::from(end.is_none()), "arms: {at}");
            let counters = node(&rig);
            let (stops, passes) = (counters.conn_stops.get(), counters.resume_passes.get());
            let fed = counters.resume_pass_bytes_max.get();
            match place {
                "stopped" => assert_eq!((stops, passes), (1, 0), "engagement: {at}"),
                "resuming" => assert_eq!((passes, fed), (1, 0), "a pass finds no reader: {at}"),
                _ => assert!(fed > 0, "engagement: {at}: the pass read the QUIT"),
            }
            if place != "kept" {
                let quits = u64::from(end == Some(End::Reset));
                assert_eq!(counters.draining_reader_quits.get(), quits, "engagement: {at}");
            }
            assert_eq!(existing(&mut rig, before), before.len(), "pre-quit-unrun: {at}");
        }
    }
}

/// A carry of more frames than the queue has room for at the resume: three-byte inline commands,
/// the stop near the start of their buffer. The pass tests before each of the carry's frames, so
/// it stops at the count's mark again and no frame meets a full queue. A second command of cell 1
/// is the queue's last but a few, so the pump still waits when the pass runs, and frames defer.
#[test]
fn a_carry_past_the_count_stops_at_the_mark_again() {
    const FRAME: &[u8] = b"x\r\n";
    let mut rig = Rig::new(2);
    let first = CONN_QUEUE_ENTRIES_HIGH_WATER - 6;
    let carried = 4096 / FRAME.len();
    let head = rig.key_on(1, "head");
    rig.accept(0, CLIENT);
    rig.freeze(1, true);
    let get = frame(&[b"GET", &head]);
    let queued = [get.clone(), FRAME.repeat(first - 10), get, FRAME.repeat(10)].concat();
    rig.send(0, CLIENT, &queued);
    rig.send(0, CLIENT, &FRAME.repeat(carried));
    rig.rounds(1);
    let carry = node(&rig).conn_carry_bytes_max.get() as usize;
    assert!(carry / FRAME.len() > CONN_QUEUE_ENTRIES_HIGH_WATER, "engagement: {carry} B carried");
    rig.freeze(1, false);
    let error = b"-ERR unknown command";
    for _ in 0..ROUNDS_MAX {
        rig.rounds(1);
    }
    let written = rig.written(0, CLIENT);
    let errors = written.windows(error.len()).filter(|window| window == error).count();
    assert_eq!(errors, first + carried, "reader-order: every frame answered once");
    assert_eq!(node(&rig).conn_stops.get(), 2, "the pass stopped in the carry");
    assert_eq!(queue_row(&rig).0, CONN_QUEUE.entries_max());
}

/// A stash that takes no more bytes, the allocator refusing its growth or the bytes past the pool's
/// (which the rig's driver, applying no disarm, can send): the connection closes unanswered, the
/// commands read before the stop run and none after does. At a closing slot the reader alone ends.
#[test]
fn a_refused_stash_closes_its_connection_and_its_queue_runs() {
    for (refusal, reset) in [("allocator", false), ("allocator", true), ("bound", false)] {
        let at = format!("{refusal}, reset {reset}");
        let mut rig = Rig::new(2);
        let names = rig.keys_on(0, "refused", PAST_TWO_STOPS);
        let queued = sets(&names[..CONN_QUEUE_ENTRIES_HIGH_WATER + 100]);
        stopped(&mut rig, &queued);
        let stops = node(&rig).conn_stops.get();
        let more = sets(&names[CONN_QUEUE_ENTRIES_HIGH_WATER + 100..]);
        if refusal == "allocator" {
            fault::arm(crate::fault::CONN_STASH_RESERVE_FAIL, FaultSpec::Always);
            // Past the vector's slack, so it grows.
            rig.send(0, CLIENT, &more);
            // Reaped with the bytes, so the slot is closing when PARSE takes them.
            if reset {
                rig.reset(0, CLIENT);
            }
            rig.rounds(1);
            assert!(fault::fired(crate::fault::CONN_STASH_RESERVE_FAIL) > 0, "engagement: {at}");
            fault::disarm(crate::fault::CONN_STASH_RESERVE_FAIL);
        } else {
            let filler = vec![b'x'; 200 * 4096];
            for _ in 0..64 {
                rig.send(0, CLIENT, &filler);
                rig.rounds(1);
            }
        }
        let counters = node(&rig);
        let refused = (counters.conn_stash_alloc_refused.get(), counters.conn_stash_closes.get());
        let expected = if refusal == "allocator" { (1, 0) } else { (0, 1) };
        assert_eq!(refused, expected, "stash-refusal: {at}");
        assert_eq!((stops, counters.conn_stops.get()), (1, 1), "nothing more was parsed: {at}");
        rig.freeze(1, false);
        vacated(&mut rig);
        assert!(rig.written(0, CLIENT).is_empty(), "stash-refusal: {at}: unanswered");
        // The head is one entry of the mark's.
        assert_eq!(existing(&mut rig, &names), CONN_QUEUE_ENTRIES_HIGH_WATER - 1, "{at}");
    }
}

/// A pass its budget cut leaves its cursor on a slot whose connection is gone, and another's in
/// it, before the next pass: the cursor is a place, so the new occupant is read afresh, its reader
/// open and armed once, and the reader behind it resumes. A stall holds PARSE between the two.
#[test]
fn a_slot_reused_after_a_cut_is_read_afresh() {
    const NEXT: RawFd = 43;
    let mut rig = Rig::with_binary_pool(2);
    let head = rig.key_on(1, "head");
    let local = rig.key_on(0, "reuse");
    let set = frame(&[b"SET", &local, &[b'v'; 3000]]);
    let kept = usize::try_from(2 * CONN_RESUME_PASS_BYTES + CONN_QUEUE_BYTES_HIGH_WATER);
    let sets = kept.expect("fits") / set.len() + PENDING_REPLIES_MAX;
    let pipeline = [frame(&[b"GET", &head]), set.repeat(sets)].concat();
    [CLIENT, OTHER].into_iter().for_each(|fd| rig.accept(0, fd));
    rig.freeze(1, true);
    for part in pipeline.chunks(100 * 4096) {
        [CLIENT, OTHER].into_iter().for_each(|fd| rig.send(0, fd, part));
        rig.rounds(1);
    }
    rig.freeze(1, false);
    let cut = |rig: &Rig| {
        let counters = node(rig);
        counters.resume_passes.get() > counters.resume_laps.get()
    };
    for _ in 0..ROUNDS_MAX {
        if cut(&rig) {
            break;
        }
        rig.rounds(1);
    }
    assert!(cut(&rig), "engagement: the budget cut a pass");
    let shared = &rig.cells[0].plane.shared;
    shared.stall_until.set(rig.clock.now() + Nanos::from_secs(1));
    let index = shared.resume_cursor.get();
    let key = shared.conns.borrow().key_at(index).expect("the cut reader's slot");
    let id = shared.with_conn(key, |conn| conn.cx.id).expect("a live slot");
    assert!(shared.node.clients.borrow_mut().request_kill(id), "the id resolves");
    for _ in 0..ROUNDS_MAX {
        if rig.cells[0].plane.connections() == 1 {
            break;
        }
        rig.rounds(1);
    }
    rig.accept(0, NEXT);
    let reused = rig.cells[0].plane.shared.conns.borrow().key_at(index);
    assert!(reused.is_some_and(|reused| reused != key), "engagement: the slot has a new occupant");
    rig.clock.advance(Nanos::from_secs(2));
    rig.send(0, NEXT, &frame(&[b"PING"]));
    let survivor = if rig.closed(0) == [CLIENT] { OTHER } else { CLIENT };
    let expected = [b"$-1\r\n".to_vec(), b"+OK\r\n".repeat(sets)].concat();
    drained(&mut rig, survivor, 1, &expected);
    assert_eq!(rig.written(0, NEXT), b"+PONG\r\n", "reader-order: the new occupant");
    assert_eq!(rig.recv_arms(0, NEXT), 1, "slot-reuse: the new occupant is armed once");
}

/// A resume lap costs the slab's slots, one visit each, though one reader of 2,501 resumes: a pass
/// no budget cuts ends after that many.
#[test]
fn a_lap_over_2500_idle_slots_visits_each_at_most_once() {
    const IDLE: RawFd = 2_500;
    let mut rig = Rig::new(2);
    let head = rig.key_on(1, "lap");
    rig.accept(0, CLIENT);
    (0..IDLE).for_each(|idle| rig.accept(0, 1_000 + idle));
    let arms = rig.recv_arms(0, CLIENT);
    rig.send(0, CLIENT, &numbered(&head, 0..BEHIND_HEAD));
    drained(&mut rig, CLIENT, arms, &numbered_replies(0..BEHIND_HEAD));
    let slots = rig.cells[0].plane.shared.conns.borrow().indices() as u64;
    assert!(slots > IDLE as u64, "engagement: {slots} slots");
    let counters = node(&rig);
    let (passes, laps) = (counters.resume_passes.get(), counters.resume_laps.get());
    assert!(laps > 0 && passes == laps, "engagement: {passes} passes, {laps} of them whole laps");
    let visits = counters.resume_visits.get();
    assert_eq!(visits, laps * slots, "lap-bound: {laps} laps over {slots} slots");
}

/// A pass that queues a command for a pump parked on its empty queue wakes it: the kept bytes hold
/// a second remote command, and the pump drained the first window's queue before the pass ran.
#[test]
fn a_pass_wakes_the_parked_pump_it_queues_for() {
    let mut rig = Rig::new(2);
    let head = rig.key_on(1, "wake");
    rig.accept(0, CLIENT);
    let arms = rig.recv_arms(0, CLIENT);
    rig.send(0, CLIENT, &numbered(&head, 0..BEHIND_HEAD));
    rig.send(0, CLIENT, &numbered(&head, 0..1));
    let expected = [numbered_replies(0..BEHIND_HEAD), numbered_replies(0..1)].concat();
    drained(&mut rig, CLIENT, arms, &expected);
    assert!(node(&rig).conn_stash_bytes_max.get() > 0, "engagement: the tail was kept");
}

/// A protocol error among the kept bytes marks the slot from the pass, its reader Resuming: the
/// commands before it are answered, then the error, nothing after it runs, and the disarmed
/// receive is armed once for the client's end of stream (ADR-0196 A1.3).
#[test]
fn a_protocol_error_among_kept_bytes_marks_the_slot_and_arms_it_once() {
    let mut rig = Rig::new(2);
    let names = rig.keys_on(0, "error", PAST_TWO_STOPS);
    let (before, after) = names.split_at(CONN_QUEUE_ENTRIES_HIGH_WATER + 600);
    let pipeline = [sets(before), b"*1\r\n$x\r\n".to_vec(), sets(after)].concat();
    stopped(&mut rig, &pipeline);
    let arms = rig.recv_arms(0, CLIENT);
    rig.freeze(1, false);
    vacated(&mut rig);
    assert_eq!(rig.recv_arms(0, CLIENT), arms + 1, "arms: the mark owes the receive one");
    let written = rig.written(0, CLIENT);
    assert!(written.ends_with(b"-ERR Protocol error: invalid bulk length\r\n"), "reader-order");
    assert_eq!(existing(&mut rig, after), 0, "post-error-ran");
    assert_eq!(existing(&mut rig, before), before.len(), "pre-error-unrun");
}

/// A buffer a stopped reader keeps stores `timeout`'s clock, as a parsed one does (ADR-0193 D2).
#[test]
fn a_kept_buffer_is_the_clients_activity() {
    let mut rig = Rig::new(2);
    let names = rig.keys_on(0, "clock", PAST_TWO_STOPS);
    stopped(&mut rig, &sets(&names));
    let active = |rig: &Rig| {
        let mut read = None;
        rig.cells[0].plane.shared.conns.borrow_mut().for_each_mut(|conn| {
            read = conn.link_mut().map(|link| link.last_active_ms);
        });
        read.expect("an active slot")
    };
    let before = active(&rig);
    rig.clock.advance(Nanos::from_secs(5));
    rig.send(0, CLIENT, b"x");
    rig.rounds(1);
    assert!(!reader(&rig).1, "engagement: the reader is stopped still");
    assert_eq!(active(&rig), before + 5_000, "kept-clock: a kept buffer is no activity");
}

/// A pass that feeds bytes and completes no command, a large frame's middle cut by the budget, is
/// work to the loop: it reaps nothing and pushes nothing, and the cell still spins for the rest.
#[test]
fn a_pass_that_completes_no_command_is_work() {
    let mut rig = Rig::with_binary_pool(2);
    let behind = CONN_QUEUE_ENTRIES_HIGH_WATER - 1;
    let budget = usize::try_from(CONN_RESUME_PASS_BYTES).expect("fits");
    let partial = [b"*2\r\n$4\r\nECHO\r\n$8000000\r\n".to_vec(), vec![b'x'; 3 * budget]].concat();
    stopped(&mut rig, &[frame(&[b"ECHO", b"x"]).repeat(behind), partial].concat());
    rig.freeze(1, false);
    resuming(&mut rig);
    // The iteration of the resume's EXECUTE sent the replies; the next has their completions.
    rig.rounds(2);
    let cell = &mut rig.cells[0];
    let ran = cell.reactor.run_iteration(&mut cell.plane).expect("the script never fails");
    let counters = &cell.plane.shared.node;
    let cuts = counters.resume_passes.get() - counters.resume_laps.get();
    assert_eq!((cuts, ran.commands, ran.reaped), (3, 0, 0), "engagement: a cut pass alone");
    assert!(ran.had_work, "feed-is-work: the loop saw none");
}

/// An accept whose queue cannot be built is answered and closed as one past `maxclients` is, and
/// keeps nothing: no slot, no pump, no gate units. A row of another cap under the queue's name
/// stands in for the allocator's refusal: both are `ConnQueue::build`'s error.
#[test]
fn an_accept_whose_queue_is_refused_is_answered_and_leaves_nothing() {
    use inf_foundation::bounded::{Cap, CapFill, CappedDeque, Reserve};
    const ACCEPTS: core::ops::Range<RawFd> = 51..54;
    let mut rig = Rig::new(2);
    let shared = Rc::clone(&rig.cells[0].plane.shared);
    let held = |rig: &Rig| {
        let tasks = rig.cells[0].reactor.executor().live_tasks();
        (rig.cells[0].plane.connections(), tasks, shared.gate.borrow().units_free())
    };
    let before = held(&rig);
    let planted = Cap::entries::<7>(CONN_QUEUE.name(), CapFill::Serving);
    let row = CappedDeque::<u8, Reserve>::new(planted, &shared.census).expect("a fresh row");
    for fd in ACCEPTS {
        rig.offer(0, fd);
        rig.rounds(3);
        assert_eq!(rig.written(0, fd), MAXCLIENTS_REFUSAL, "queue-refused: answered");
        assert_eq!(rig.recv_arms(0, fd), 0, "queue-refused: no receive");
    }
    assert_eq!(rig.closed(0), ACCEPTS.collect::<Vec<_>>(), "queue-refused: one close each");
    assert_eq!(held(&rig), before, "queue-refused: nothing is kept");
    assert_eq!(node(&rig).conn_queue_refused.get(), 3, "queue-refused: each counted");
    drop(row);
}
