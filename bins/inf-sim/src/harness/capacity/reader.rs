//! The legs of a connection's reader at its queue's marks (ADR-0229 D7): a pipeline behind a `DEL`
//! that a held cell keeps, so the reader stops with a tail unparsed. The oracles read the wire (the
//! replies, and each name read back by a surviving client), the net's counts and the node's gauges,
//! each against a bound the leg computes from its own pool and the largest frame it sent.

use inf_store::NsSpec;

use super::{
    CELLS, DEL_NONE, FROZEN_MESH, HIGH_WATER, Rig, Shape, X, Y, encode, names_on, oks, sets,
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

/// A cell's run of iterations that polled without work, now and at most: past a loop's `spin_iters`
/// it is a cell that spins (ADR-0181 R2's rule, read by the loop's own `had_work`).
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct IdleRun {
    now: u32,
    most: u32,
}

impl IdleRun {
    pub(super) fn note(&mut self, ran: inf_runtime::IterStats) {
        self.now = if ran.parked || ran.had_work { 0 } else { self.now + 1 };
        self.most = self.most.max(self.now);
    }
}

/// A client's 5,000 `SET`s behind the held `DEL`, cell 1 released once the reader stopped: every
/// reply in order (`reply-wrong`, a stall), every name set, and no cell parked with a pass owed
/// (`resume-owed-park`). Engagement: the reader stopped twice at least and a pass ran.
pub(super) fn queue_flood_leg(seed: u64, shape: Shape) -> Rig {
    const SETS: usize = 5_000;
    let mut rig = Rig::shaped(seed, shape);
    let survivor = rig.admitted(X);
    let client = rig.admitted(X);
    let names = names_on(X, "flood", SETS);
    rig.held = Some(Y);
    rig.send(client, &Rig::held_pipeline(Y, &sets(&names)));
    rig.until("the reader's stop", |rig| rig.nodes[X].conn_stops.get() > 0);
    rig.held = None;
    rig.until("the flood's replies", |rig| rig.clients[client].replies.len() >= SETS + 2);
    rig.settle();
    rig.expect_landed(survivor, &names, "queue-flood-unrun", "the client");
    let owed = [vec![DEL_NONE.to_vec()], oks(SETS)].concat();
    rig.judge_replies(client, 1, &owed, "the client");
    rig.expect_no_owed_park();
    let stops = rig.drain_count("conn_stops", |n| n.conn_stops.get());
    let passes = rig.drain_count("resume_passes", |n| n.resume_passes.get());
    if stops < 2 || passes == 0 {
        let text = "VACUOUS queue-flood-unengaged: the reader stopped once, or no pass ran";
        rig.violate(Clause::here(), text.to_string());
    }
    rig
}

impl Rig {
    /// No cell parked with a resume pass owed and no stall: its client would wait out the park.
    fn expect_no_owed_park(&mut self) {
        let parks = self.drain_count("resume_owed_parks", |n| n.resume_owed_parks.get());
        if parks != 0 {
            let text = format!("resume-owed-park: cell {X} parked {parks} times over an owed pass");
            self.violate(Clause::here(), text);
        }
    }
}

/// A `DEBUG SLEEP` as the queue's last entry at the stop, so the pops of one EXECUTE resume the
/// reader and then stall PARSE, the pass owed. While the sleep lasts the cell parks between its
/// polls: no run of polls without work is longer than its `spin_iters` (`stall-spun`), and no pass
/// runs. At its end the kept bytes run, every reply in order. Engagement: the client read every
/// reply before the sleep's in it, with no pass yet, and a pass ran after.
pub(super) fn queue_stall_leg(seed: u64) -> Rig {
    const SLEEP_NS: u64 = 1_000_000_000;
    const AFTER: usize = 1_000;
    let mut rig = Rig::shaped(seed, Shape::SMALL);
    rig.step_ns_max = 1_000_000;
    let client = rig.admitted(X);
    // The `DEL` and the sleep are two of the queue's entries at its mark.
    let before = HIGH_WATER - 2;
    let names = names_on(X, "stall", before + AFTER);
    let pipeline =
        [sets(&names[..before]), encode(&[b"DEBUG", b"SLEEP", b"1"]), sets(&names[before..])];
    rig.held = Some(Y);
    rig.send(client, &Rig::held_pipeline(Y, &pipeline.concat()));
    rig.until("the reader's stop", |rig| rig.nodes[X].conn_stops.get() > 0);
    rig.held = None;
    let answered = before + 2;
    rig.until("the replies before the sleep's", |rig| {
        rig.clients[client].replies.len() >= answered
    });
    let slept = rig.clock_now();
    rig.idle_runs[X] = IdleRun::default();
    rig.until("the sleep's last tenth", |rig| rig.clock_now().0 >= slept.0 + SLEEP_NS * 9 / 10);
    let most = rig.idle_runs[X].most;
    rig.read("stall_idle_run_max", u64::from(most));
    let passes = rig.nodes[X].resume_passes.get();
    let stalled = rig.clients[client].replies.len() <= answered + 1;
    if most > Shape::SMALL.spin_iters {
        let text = format!(
            "stall-spun: cell {X} polled {most} times without work, its spin {}",
            Shape::SMALL.spin_iters
        );
        rig.violate(Clause::here(), text);
    }
    rig.until("every reply", |rig| rig.clients[client].replies.len() >= names.len() + 3);
    rig.settle();
    rig.judge_replies(
        client,
        1,
        &[vec![DEL_NONE.to_vec()], oks(names.len() + 1)].concat(),
        "the client",
    );
    rig.expect_no_owed_park();
    let after = rig.drain_count("resume_passes", |n| n.resume_passes.get());
    if passes != 0 || !stalled || after == 0 {
        let text = "VACUOUS queue-stall-unengaged: no pass was owed under the sleep";
        rig.violate(Clause::here(), text.to_string());
    }
    rig
}
