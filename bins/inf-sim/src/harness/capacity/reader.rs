//! The legs of a connection's reader at its queue's marks (ADR-0229 D7): a pipeline behind a `DEL`
//! that a held cell keeps, so the reader stops with a tail unparsed. The oracles read the wire (the
//! replies, and each name read back by a surviving client), the net's counts and the node's gauges,
//! each against a bound the leg computes from its own pool and the largest frame it sent.

use inf_store::NsSpec;

use super::{
    CELLS, DEL_NONE, FROZEN_MESH, HIGH_WATER, Rig, Shape, WINDOW, X, Y, encode, names_anywhere,
    names_on, oks, sets,
};
use crate::driver::Clause;

/// The binary's receive pool.
const BINARY_POOL: Shape = Shape { recv_buffers: 4_096, recv_buffer_bytes: 4_096, ..Shape::SMALL };

/// The two clients of an ended-reader leg.
struct Ended {
    /// The surviving client the oracles read the store by.
    survivor: usize,
    fin: usize,
    reset: usize,
}

impl Rig {
    fn shaped(seed: u64, shape: Shape) -> Rig {
        let none: [&[NsSpec]; CELLS as usize] = [&[]; CELLS as usize];
        Rig::with_setup(seed, 0, 15_000, none, FROZEN_MESH, None, shape)
    }

    /// Two clients whose pipelines stop their readers behind a `DEL` cell 1 holds, the net posting
    /// each the rest of its bytes and its end after the disarm, one a FIN and one a reset. Returns
    /// with cell 1 held, both ends read and the reset one's descriptor closed.
    fn ended_while_stopped(seed: u64, pipelines: [Vec<u8>; 2]) -> (Rig, Ended) {
        let mut rig = Rig::shaped(seed, BINARY_POOL);
        let survivor = rig.admitted(X);
        let clients = Ended { survivor, fin: rig.admitted(X), reset: rig.admitted(X) };
        {
            let mut net = rig.nets[X].borrow_mut();
            net.deliver_after_disarm(u32::MAX);
            net.set_end_after_disarm(true);
        }
        rig.held = Some(Y);
        for (id, bytes) in [clients.fin, clients.reset].into_iter().zip(pipelines) {
            rig.send(id, &Rig::held_pipeline(Y, &bytes));
        }
        rig.fin(clients.fin);
        rig.reset(clients.reset);
        rig.until("the two ends", |rig| {
            rig.nets[X].borrow().eof_posted(rig.fd(clients.fin)) && rig.server_closed(clients.reset)
        });
        // The reset one's `Closed` is reaped, so its slot drains.
        (0..4).for_each(|_| rig.step());
        (rig, clients)
    }

    /// Cell 1 answers, and the half-closed client is closed once its replies are read. Judges what
    /// both legs share: the two slots vacant, the readers' bytes in their bounds, and the legs'
    /// engagement, both ends posted to a disarmed receive and both readers resumed after them.
    fn release_ended(&mut self, clients: &Ended, frame_bytes: usize) {
        self.held = None;
        self.until("the half-closed client's close", |rig| rig.ended(clients.fin));
        self.settle();
        self.expect_vacant(X, 1);
        self.expect_reader_bounds(BINARY_POOL, frame_bytes);
        let ends = self.nets[X].borrow().ends_after_disarm();
        self.read("ends_after_disarm", ends);
        let resumes = self.drain_count("closed_reader_resumes", |n| n.closed_reader_resumes.get());
        if ends < 2 || resumes < 2 {
            let text = "VACUOUS half-close-unengaged: an end was read before its receive's disarm, \
                        or no reader resumed after its end";
            self.violate(Clause::here(), text.to_string());
        }
    }

    /// What a reader holds (ADR-0229 D7): its stash the pool's bytes at most, its parser's carry a
    /// frame and a buffer, `frame_bytes` the largest the leg sent.
    fn expect_reader_bounds(&mut self, pool: Shape, frame_bytes: usize) {
        let stash_most = (pool.recv_buffers * pool.recv_buffer_bytes) as u64;
        let carry_most = (frame_bytes + pool.recv_buffer_bytes) as u64;
        let stash = self.drain_count("conn_stash_bytes_max", |n| n.conn_stash_bytes_max.get());
        let carry = self.drain_count("conn_carry_bytes_max", |n| n.conn_carry_bytes_max.get());
        if stash > stash_most || carry > carry_most {
            let text = format!(
                "reader-bytes: a stash of {stash} B against {stash_most}, a carry of {carry} B \
                 against {carry_most}"
            );
            self.violate(Clause::here(), text);
        }
        if stash == 0 {
            let text = "VACUOUS stash-unengaged: no stopped reader kept a byte";
            self.violate(Clause::here(), text.to_string());
        }
    }
}

/// The longest frame of a pipeline of `names`' `SET`s: its held `DEL`'s, or a `SET`'s.
fn longest_frame(names: &[Vec<u8>]) -> usize {
    let set = names.iter().map(|name| sets(core::slice::from_ref(name)).len()).max();
    set.unwrap_or(0).max(Rig::held_pipeline(Y, &[]).len())
}

/// 5,000 `SET`s of keys cell 0 owns behind the held `DEL`, then the client's end: about 3,700 wait
/// in the reader, the queue at its mark. Every one lands (`pre-eof-unrun`), and the half-closed
/// client reads every reply in order, then the close.
pub(super) fn half_close_stopped_leg(seed: u64) -> Rig {
    const SETS: usize = 5_000;
    let names = ["stopped-fin", "stopped-reset"].map(|stem| names_on(X, stem, SETS));
    let pipelines = names.each_ref().map(|names| sets(names));
    let (mut rig, clients) = Rig::ended_while_stopped(seed, pipelines);
    rig.release_ended(&clients, longest_frame(&names[1]));
    rig.expect_landed(clients.survivor, &names[0], "pre-eof-unrun", "the half-closed client");
    rig.expect_landed(clients.survivor, &names[1], "pre-eof-unrun", "the reset client");
    let owed = [vec![DEL_NONE.to_vec()], oks(SETS)].concat();
    rig.judge_replies(clients.fin, 1, &owed, "the half-closed client");
    rig
}

/// 1,500 `SET`s, a `QUIT` and 2,000 more. At most the pump's window and the queue leave a reader
/// before its end, so the `QUIT` reaches the queue from a reader whose stream ended, and more of
/// the 2,000 are still the reader's when the pump dequeues it: none of them runs
/// (`post-quit-ran`), every one of the 1,500 does. Engagement: a draining slot's pump met the
/// `QUIT` with bytes in its reader.
pub(super) fn queued_quit_stopped_leg(seed: u64) -> Rig {
    const BEFORE: usize = 1_500;
    const AFTER: usize = 2_000;
    const { assert!(BEFORE > HIGH_WATER && AFTER > HIGH_WATER, "the tail outruns the queue") };
    let names = ["quit-fin", "quit-reset"].map(|stem| names_on(X, stem, BEFORE + AFTER));
    let pipelines = names.each_ref().map(|names| {
        let (before, after) = names.split_at(BEFORE);
        [sets(before), encode(&[b"QUIT"]), sets(after)].concat()
    });
    let (mut rig, clients) = Rig::ended_while_stopped(seed, pipelines);
    rig.release_ended(&clients, longest_frame(&names[1]));
    for (names, who) in names.iter().zip(["the half-closed client", "the reset client"]) {
        let (before, after) = names.split_at(BEFORE);
        rig.expect_landed(clients.survivor, before, "pre-eof-unrun", who);
        let ran = rig.existing(clients.survivor, after);
        if ran > 0 {
            let text = format!("post-quit-ran: {ran} of {who}'s {AFTER} SETs behind its QUIT ran");
            rig.violate(Clause::here(), text);
        }
    }
    let owed = [vec![DEL_NONE.to_vec()], oks(BEFORE + 1)].concat();
    rig.judge_replies(clients.fin, 1, &owed, "the half-closed client");
    let quits = rig.drain_count("draining_reader_quits", |n| n.draining_reader_quits.get());
    if quits == 0 {
        let text = "VACUOUS quit-unengaged: no draining slot dequeued a QUIT ahead of kept bytes";
        rig.violate(Clause::here(), text.to_string());
    }
    rig
}

/// One client's `SET`s behind the held `DEL`, on a net that holds its receives a few reaps and
/// posts up to `burst` full buffers of one together.
struct Flood {
    shape: Shape,
    burst: u32,
    sets: usize,
    /// The stops and the passes that engage the leg.
    stops: u64,
}

impl Flood {
    /// Cell 1 is released once the reader stopped: every reply in order (`reply-wrong`, a stall),
    /// every name set, and what the reader held in its bounds.
    fn run(&self, seed: u64) -> Rig {
        let mut rig = Rig::shaped(seed, self.shape);
        let survivor = rig.admitted(X);
        let client = rig.admitted(X);
        // Keys of every cell, so the pump waits on its peers and a resumed parse defers and stops.
        let names = names_anywhere("flood", self.sets);
        {
            let mut net = rig.nets[X].borrow_mut();
            net.hold_receives(4, self.burst);
            net.deliver_whole();
        }
        rig.held = Some(Y);
        rig.send(client, &Rig::held_pipeline(Y, &sets(&names)));
        rig.until("the reader's stop", |rig| rig.nodes[X].conn_stops.get() > 0);
        rig.held = None;
        rig.until("the flood's replies", |rig| rig.clients[client].replies.len() >= self.sets + 2);
        rig.settle();
        // Before the survivor's longer frames.
        rig.expect_reader_bounds(self.shape, longest_frame(&names));
        rig.expect_landed(survivor, &names, "queue-flood-unrun", "the client");
        let owed = [vec![DEL_NONE.to_vec()], oks(self.sets)].concat();
        rig.judge_replies(client, 1, &owed, "the client");
        let closes = rig.drain_count("conn_stash_closes", |n| n.conn_stash_closes.get());
        if closes != 0 {
            let text = format!("stash-closed: {closes} connections closed at the stash's bound");
            rig.violate(Clause::here(), text);
        }
        let stops = rig.drain_count("conn_stops", |n| n.conn_stops.get());
        let passes = rig.drain_count("resume_passes", |n| n.resume_passes.get());
        let bursts = rig.nets[X].borrow().receive_bursts();
        let late = rig.nets[X].borrow().late_delivered();
        rig.read("receive_bursts", bursts);
        rig.read("late_delivered", late);
        if stops < self.stops || passes < self.stops || bursts == 0 || late == 0 {
            let text = format!(
                "VACUOUS queue-flood-unengaged: {stops} stops and {passes} passes of {}, {bursts} \
                 bursts, {late} buffers after a disarm",
                self.stops
            );
            rig.violate(Clause::here(), text);
        }
        rig
    }
}

/// 20,000 `SET`s on the binary's pool: the reader stops and resumes several times in the run, and
/// no cell parks with a pass owed (`resume-owed-park`).
pub(super) fn queue_flood_leg(seed: u64, spin_iters: u32) -> Rig {
    let shape = Shape { spin_iters, ..BINARY_POOL };
    let mut rig = Flood { shape, burst: 64, sets: 20_000, stops: 3 }.run(seed);
    let parks = rig.drain_count("resume_owed_parks", |n| n.resume_owed_parks.get());
    if parks != 0 {
        let text = format!("resume-owed-park: cell {X} parked {parks} times over an owed pass");
        rig.violate(Clause::here(), text);
    }
    // A loop that never spins asks to park in every iteration without work, so a pass owed past
    // one meets the veto; a loop that spins runs it first.
    let vetoes = rig.drain_count("resume_park_vetoes", |n| n.resume_park_vetoes.get());
    if spin_iters == 0 && vetoes == 0 && parks == 0 {
        let text = "VACUOUS park-veto-unengaged: no park was asked for with a pass owed";
        rig.violate(Clause::here(), text.to_string());
    }
    rig
}

/// The flood on a pool of 64 buffers of 512 B, 32 KiB of it under a pipeline of 300 KB. The leg
/// reads a stop that never disarms its receive, whose stash passes the pool's bytes, its bound
/// (`stash-closed`), and kept bytes lost (a stall, `reply-wrong`). It cannot see a receive armed
/// over a stash that keeps its bytes: a stash of 32 KiB always runs out in the one pass, so the
/// receive is armed in the iteration it would be anyway. `inf-server`'s `reader_tests` hold that
/// rule, by the count of arms: `kept_bytes_parse_before_the_inbox`,
/// `a_pipeline_past_the_count_stops_there_and_resumes_in_order` and
/// `a_pass_stops_at_its_budget_and_goes_on_there` among them.
pub(super) fn queue_small_pool_leg(seed: u64) -> Rig {
    let shape = Shape { recv_buffers: 64, recv_buffer_bytes: 512, ..Shape::SMALL };
    Flood { shape, burst: 32, sets: 8_000, stops: 1 }.run(seed)
}

/// A `DEBUG SLEEP` behind the held `DEL` and past the pump's window, so it waits in the queue; the
/// reader stops on what follows it. Cell 1's answer lets the pump run the sleep, then the pops that
/// resume the reader: the pass is owed while the stall holds PARSE, runs at the stall's end, and
/// the cell parks meanwhile, its loop never polling past its spin without work (`stall-spun`).
/// The sleep lies near the queue's front: at its end the pop that resumes the reader comes first,
/// the pump may yield between the two, and the pass runs before any stall. Engagement: the pass is
/// owed, and none ran, through the stall's last tenth.
pub(super) fn queue_stall_leg(seed: u64) -> Rig {
    const SLEEP_NS: u64 = 1_000_000_000;
    const BEFORE: usize = 2 * WINDOW;
    const AFTER: usize = 2_000;
    const { assert!(AFTER > HIGH_WATER + WINDOW, "the reader stops behind the sleep") };
    let none: [&[NsSpec]; CELLS as usize] = [&[]; CELLS as usize];
    let mut rig = Rig::with_setup(seed, 0, 1_000_000, none, FROZEN_MESH, None, Shape::SMALL);
    let survivor = rig.admitted(X);
    let client = rig.admitted(X);
    let names = names_on(X, "asleep", BEFORE + AFTER);
    let (before, after) = names.split_at(BEFORE);
    let sleep = encode(&[b"DEBUG", b"SLEEP", b"1"]);
    rig.held = Some(Y);
    rig.send(client, &Rig::held_pipeline(Y, &[sets(before), sleep, sets(after)].concat()));
    rig.until("the reader's stop", |rig| rig.nodes[X].conn_stops.get() > 0);
    rig.held = None;
    let owed = |rig: &Rig| rig.plane(X).resume_owed_for_sim();
    rig.until("the owed pass", owed);
    let begin = rig.clock_now().0;
    rig.until("the sleep's last tenth", |rig| rig.clock_now().0 >= begin + SLEEP_NS / 10 * 9);
    let asleep = owed(&rig) && rig.nodes[X].resume_passes.get() == 0;
    // The loop polls its spin out once the stall leaves it no work, and parks from there on.
    let spun = rig.idle_polls[X].1;
    rig.read("idle_polls_most", u64::from(spun));
    if spun > Shape::SMALL.spin_iters {
        let spin = Shape::SMALL.spin_iters;
        let text = format!("stall-spun: {spun} polls without work, a spin of {spin}");
        rig.violate(Clause::here(), text);
    }
    let replies = BEFORE + 1 + AFTER;
    rig.until("the stall's end", |rig| rig.clients[client].replies.len() >= replies + 2);
    rig.settle();
    rig.expect_landed(survivor, &names, "queue-flood-unrun", "the client");
    let owed = [vec![DEL_NONE.to_vec()], oks(replies)].concat();
    rig.judge_replies(client, 1, &owed, "the client");
    let passes = rig.drain_count("resume_passes", |n| n.resume_passes.get());
    if !asleep || passes == 0 {
        let text = "VACUOUS queue-stall-unengaged: no pass was owed through the sleep, or one ran";
        rig.violate(Clause::here(), text.to_string());
    }
    rig
}
