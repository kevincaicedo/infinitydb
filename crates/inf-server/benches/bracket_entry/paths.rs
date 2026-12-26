//! The paths of a connection's reply account that no row of `ROWS` runs, for
//! the count alone: a remote `GET` through the pump, one message to a
//! connection of its publisher's cell, and an idle connection's visit by
//! RESPOND and by MAINTAIN. A line prints a path's units of work, which its
//! dump's instructions are divided by; no budget judges them here, and the
//! fixed cost of an iteration is in the visits' figures, a [`VISITED`]th each.

use inf_server::BenchRig;

use super::{Counts, FD, ROUNDS, VALUE, buffers, drive, exchange, frame};

/// The receivers of one publish, whose own cost each delivery has a share of.
const SUBSCRIBERS: i32 = 64;
/// The connections an iteration visits.
const VISITED: i32 = 256;
const MESSAGE: [u8; 64] = [b'm'; 64];

fn line(path: &str, units: usize, live: bool) {
    let verdict = if live { "LIVE" } else { "VACUOUS" };
    println!("row=path_{path} units={units} verdict={verdict}");
}

/// A client of cell 0 reads a key of cell 1, a buffer of `GET`s at a time.
fn remote_get(counts: &Counts) {
    let mut rig = BenchRig::with_cells(2);
    rig.plane().set_parse_batch_prefetch(true);
    rig.accept(FD);
    let key = rig.key_on(1, "bench");
    let set = exchange(&mut rig, FD, &frame(&[b"SET", &key, VALUE]));
    let get = frame(&[b"GET", &key]);
    let reply = [format!("${}\r\n", VALUE.len()).as_bytes(), VALUE, b"\r\n"].concat();
    let buffers = buffers(&[get.clone(), get], counts.commands);
    let mut live = set == b"+OK\r\n";
    // Its own dump, so the next holds the rounds alone.
    line("remote_get_begin", 0, live);
    for _ in 0..ROUNDS {
        live &= drive(&mut rig, FD, &buffers, reply.len());
        live &= rig.take_written(FD) == reply.repeat(counts.commands);
    }
    line("remote_get", ROUNDS * counts.commands, live);
}

/// A client publishes on a channel of [`SUBSCRIBERS`] others of its cell,
/// which read each message.
fn delivery(counts: &Counts) {
    let mut rig = BenchRig::with_cells(1);
    rig.accept(FD);
    let subscribers: Vec<i32> = (0..SUBSCRIBERS).map(|at| FD + 1 + at).collect();
    for &fd in &subscribers {
        rig.accept(fd);
        let begin = [frame(&[b"HELLO", b"3"]), frame(&[b"SUBSCRIBE", b"news"])].concat();
        let _ = exchange(&mut rig, fd, &begin);
    }
    let publish = frame(&[b"PUBLISH", b"news", &MESSAGE]);
    let count = format!(":{SUBSCRIBERS}\r\n");
    let buffers = buffers(&[publish.clone(), publish], counts.commands);
    let push = [&b">3\r\n$7\r\nmessage\r\n$4\r\nnews\r\n$64\r\n"[..], &MESSAGE, b"\r\n"].concat();
    let want = push.repeat(counts.commands);
    line("delivery_begin", 0, true);
    let mut live = drive(&mut rig, FD, &buffers, count.len());
    rig.rounds(2);
    live &= rig.take_written(FD) == count.repeat(counts.commands).as_bytes();
    live &= subscribers.iter().all(|&fd| rig.take_written(fd) == want);
    line("delivery", counts.commands * subscribers.len(), live);
}

/// Iterations over [`VISITED`] idle connections: RESPOND and MAINTAIN each
/// visit every one, and under a stall of the cell MAINTAIN alone does.
fn visits(counts: &Counts) {
    let mut rig = BenchRig::with_cells(1);
    let visited: Vec<i32> = (0..VISITED).map(|at| FD + at).collect();
    visited.iter().for_each(|&fd| rig.accept(fd));
    let mut live = visited.iter().all(|&fd| exchange(&mut rig, fd, b"PING\r\n") == b"+PONG\r\n");
    line("visit_begin", 0, live);
    rig.rounds(counts.commands);
    line("visit_both", counts.commands * visited.len(), live);
    let slept = exchange(&mut rig, FD, &frame(&[b"DEBUG", b"SLEEP", b"3600"]));
    live &= slept.is_empty();
    line("visit_stall", 0, live);
    rig.rounds(counts.commands);
    line("visit_maintain", counts.commands * visited.len(), live && rig.written_len(FD) == 0);
}

pub fn run(counts: &Counts) {
    remote_get(counts);
    delivery(counts);
    visits(counts);
}
