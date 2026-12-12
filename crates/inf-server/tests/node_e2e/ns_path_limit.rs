//! A namespace's path entry limit at the node, four cells (ADR-0244 D3, D5):
//! the `CREATE` leg carries it to every peer, `META` carries it across a
//! restart, and a command over keys of every cell meters at it. A row's
//! verdict is its reply and the refusing cell's counter.

use super::path_limit_charges::{CHAIN_DEPTH, PATH, S48_CHARGES, chain};
use super::*;

const CELLS: u16 = 4;
const SPENT: &[u8] = b"-ERR path examined too many entries\r\n";
const EMPTY: &[u8] = b"$2\r\n[]\r\n";

/// `JSON.GET`'s own charge over the chain, the table's row.
fn get_charge() -> u64 {
    S48_CHARGES.iter().find(|row| row.command == "JSON.GET").expect("a JSON.GET row").entries
}

/// Sets the chain under a key of each cell in `ns` and reads it back with
/// the table's path: each reply, and whether the cell counted a refusal.
fn read_on_every_cell(node: &Node, ns: &[u8]) -> Vec<(Vec<u8>, u64)> {
    let chain = chain(CHAIN_DEPTH);
    (0..CELLS)
        .map(|cell| {
            let mut c = conn_on_cell(node, cell);
            c.write_all(&cmd(&[b"INF.NS", b"USE", ns])).expect("write");
            read_exactly(&mut c, b"+OK\r\n");
            let key = key_for_cell(CELLS, cell);
            c.write_all(&cmd(&[b"JSON.SET", &key, b"$", chain.as_bytes()])).expect("write");
            read_exactly(&mut c, b"+OK\r\n");
            let before = scrape_u64(&mut c, b"stats", "json_path_walks_refused_cell:");
            c.write_all(&cmd(&[b"JSON.GET", &key, PATH.as_bytes()])).expect("write");
            let reply = read_line(&mut c);
            let reply =
                if reply.starts_with(b"$") { [reply, read_line(&mut c)].concat() } else { reply };
            let after = scrape_u64(&mut c, b"stats", "json_path_walks_refused_cell:");
            (reply, after - before)
        })
        .collect()
}

fn create(c: &mut TcpStream, ns: &[u8], limit: Option<u64>) -> Vec<u8> {
    let limit = limit.map(|v| v.to_string());
    let mut argv: Vec<&[u8]> = vec![b"INF.NS", b"CREATE", ns, b"MODE", b"durable"];
    // Each write is durable at its reply, so a stop needs no sync first.
    argv.extend([b"FSYNC".as_slice(), b"always"]);
    if let Some(v) = &limit {
        argv.extend([b"PATH-ENTRIES-MAX".as_slice(), v.as_bytes()]);
    }
    c.write_all(&cmd(&argv)).expect("write");
    read_line(c)
}

fn assert_cells(node: &Node, ns: &[u8], want: &[u8], what: &str) {
    for (cell, (reply, refused)) in read_on_every_cell(node, ns).into_iter().enumerate() {
        let shown = String::from_utf8_lossy(&reply).into_owned();
        assert_eq!(reply, want, "{what}: cell {cell} answered {shown}");
        assert_eq!(refused, u64::from(want == SPENT), "{what}: cell {cell}'s refusals");
    }
}

/// ADR-0244 F3: a `CREATE … PATH-ENTRIES-MAX` cut after its `META` swap and
/// before any cell applied it is served at its limit on every cell after
/// the restart: at V − 1 the table's `JSON.GET` is refused on every cell,
/// while a namespace with no key answers on every cell.
#[test]
fn a_limit_cut_after_its_swap_is_served_on_every_cell_after_restart() {
    use inf_foundation::fault::FaultSpec;
    let v = get_charge();
    let dir = temp_data_dir("pem-cut-after-meta");
    let faults = vec![(inf_server::fault::NS_CREATE_AFTER_META, FaultSpec::Nth(1))];
    let node = Node::start_durable_with_faults(CELLS, &dir, faults);
    let mut c = node.connect();
    let cut = create(&mut c, b"lim", Some(v - 1));
    assert_eq!(cut, b"-ERR fault: ns_create_after_meta\r\n", "VACUOUS: the cut fired");
    drop(c);
    node.stop();
    let node = Node::start_durable(CELLS, &dir);
    let mut c = node.connect();
    assert_eq!(create(&mut c, b"open", None), b"+OK\r\n");
    assert_eq!(create(&mut c, b"at", Some(v)), b"+OK\r\n");
    drop(c);
    assert_cells(&node, b"open", EMPTY, "no key, the ceiling");
    assert_cells(&node, b"at", EMPTY, "at V");
    assert_cells(&node, b"lim", SPENT, "the restarted node serves the limit it decoded");
    node.stop();
    std::fs::remove_dir_all(&dir).ok();
    receipt::verified("ns_create_after_meta", "limit-seeded-from-meta");
}

/// ADR-0244 F4: the `CREATE` leg carries the limit to every peer, so a
/// command over a peer's keys meters at it; a second `CREATE` sent on a
/// peer's connection persists it too, and a restart serves both at it.
#[test]
fn the_create_leg_carries_the_limit_to_every_cell() {
    let v = get_charge();
    let dir = temp_data_dir("pem-leg");
    let node = Node::start_durable(CELLS, &dir);
    let mut origin = conn_on_cell(&node, 0);
    assert_eq!(create(&mut origin, b"lim", Some(v - 1)), b"+OK\r\n");
    assert_eq!(create(&mut origin, b"at", Some(v)), b"+OK\r\n");
    let mut peer = conn_on_cell(&node, 2);
    assert_eq!(create(&mut peer, b"lim2", Some(v - 1)), b"+OK\r\n");
    drop((origin, peer));
    let peers = "the leg carried the limit to the peers";
    assert_cells(&node, b"lim", SPENT, peers);
    assert_cells(&node, b"lim2", SPENT, peers);
    assert_cells(&node, b"at", EMPTY, "at V");
    node.stop();
    let node = Node::start_durable(CELLS, &dir);
    let restarted = "the restarted node serves the limit META holds";
    assert_cells(&node, b"lim", SPENT, restarted);
    assert_cells(&node, b"lim2", SPENT, restarted);
    node.stop();
    std::fs::remove_dir_all(&dir).ok();
}
