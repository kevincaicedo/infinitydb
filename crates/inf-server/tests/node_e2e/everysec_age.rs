//! The age of the oldest `everysec` write no flush covers, as `INFO` shows it
//! on every cell (ADR-0263 D3), at two cells whose clocks the test steps: the
//! ages read are the steps taken, and no verdict reads the host's clock.

use super::*;

const CELLS: u16 = 2;
/// Steps of the peer's clock, a second each, past any wait of a thread's start.
const STEPS_AHEAD_MAX: u32 = 600;

/// `INFO`'s age and its maximum, as this connection's cell answers.
fn ages(c: &mut TcpStream) -> (u64, u64) {
    let text = info_text(c, b"persistence");
    let read = |field: &str| {
        let value = text.lines().find_map(|line| line.strip_prefix(field));
        value.unwrap_or_else(|| panic!("no {field} in {text}")).parse::<u64>().expect("a number")
    };
    // nextest-clock: the test steps the cells' held clocks, so an age is steps
    let age = read("everysec_uncovered_age_ms:");
    // nextest-clock: as the age, the greatest of the steps taken
    (age, read("everysec_uncovered_age_ms_max:"))
}

fn step(node: &Node, cell: u16, ms: u64) {
    node.clock_gates[usize::from(cell)].step(Duration::from_millis(ms));
}

fn set(c: &mut TcpStream, key: &[u8]) {
    c.write_all(&cmd(&[b"SET", key, b"v"])).expect("write");
    read_exactly(c, b"+OK\r\n");
}

/// Holds both clocks, each at the last reading its cell had: a step moves an age
/// by itself and by nothing the host did.
fn hold_clocks(node: &Node, own: &mut TcpStream, peer: &mut TcpStream) {
    node.clock_gates.iter().for_each(|gate| gate.hold());
    // An answer ends the turn that may have read its clock before the hold.
    ages(own);
    ages(peer);
    node.clock_gates.iter().for_each(|gate| gate.settle());
}

/// Steps the peer's clock on until it reads an age. The two clocks were started
/// and held at different moments, so how far apart they stand is the host's: no
/// fixed step is sure to pass it.
fn step_ahead(node: &Node, peer: &mut TcpStream) -> u64 {
    let read = (0..STEPS_AHEAD_MAX).find_map(|_| {
        step(node, 1, 1_050);
        Some(ages(peer).0).filter(|age| *age > 0)
    });
    read.expect("the peer shows no age for the write another cell owes")
}

/// Steps cell 0 over its tick, until the tick's flush has covered everything:
/// the next tick is a second from the clock's reading here.
fn step_over_the_tick(node: &Node, c: &mut TcpStream, ms: u64) {
    step(node, 0, ms);
    let deadline = hang::Deadline::hang("the tick's flush");
    loop {
        let read = ages(c);
        if read.0 == 0 {
            return;
        }
        deadline.check(|| format!("a write stays uncovered: {read:?}"));
    }
}

/// An answered write ages on the cell that owns it and on the one that does
/// not, whichever of the two stands still, until the tick's flush covers it;
/// then the age is 0 on both and the maximum is what it had.
#[test]
fn an_uncovered_everysec_write_ages_on_every_cell_until_a_flush_covers_it() {
    let dir = temp_data_dir("everysec-age");
    let node = Node::start_durable(CELLS, &dir);
    let mut admin = node.connect();
    admin.write_all(&cmd(&[b"INF.NS", b"CREATE", b"es", b"MODE", b"durable"])).expect("write");
    read_exactly(&mut admin, b"+OK\r\n");
    let mut own = conn_on_cell_use(&node, 0, b"es");
    let mut peer = conn_on_cell(&node, 1);
    let key = key_for_cell(CELLS, 0);
    hold_clocks(&node, &mut own, &mut peer);
    // A second holds one tick, wherever the clock was held.
    set(&mut own, &key);
    step_over_the_tick(&node, &mut own, 1_000);
    let aligned = ages(&mut own);

    set(&mut own, &key);
    // The peer's clock goes ahead of the owner's, so it reads their distance.
    let apart = step_ahead(&node, &mut peer);
    // Cell 0 stands still and cell 1 goes on: the mark is an instant.
    step(&node, 1, 400);
    let (peer_age, _) = ages(&mut peer);
    let mut owner = vec![ages(&mut own).0];
    for ms in [400, 599] {
        step(&node, 0, ms);
        owner.push(ages(&mut own).0);
    }
    step_over_the_tick(&node, &mut own, 501);
    let covered = [ages(&mut own), ages(&mut peer)];
    node.clock_gates.iter().for_each(|gate| gate.open());
    drop((admin, own, peer));
    node.stop_synced();
    std::fs::remove_dir_all(&dir).ok();
    assert_eq!(aligned, (0, 1_000), "the first write, covered by the tick of its second");
    assert_eq!(peer_age, apart + 400, "the peer's reading grew by its own step");
    assert_eq!(owner, [0, 400, 999], "the owner's grew by its steps, up to the tick");
    assert_eq!(covered, [(0, 1_500); 2], "covered on both cells, with the age it had");
}
