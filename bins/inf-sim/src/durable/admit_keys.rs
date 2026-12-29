//! A durable write of many keys is admitted by the records of all of them, on
//! their own cell and across the fabric.

use inf_log::SegmentIoMode;

use super::park::{Quiet, STEPS_MAX};
use super::{DurableScenario, MiniClient};

/// What the `SET` leaves of the staging buffer: room for the `MSET`'s
/// arguments and one key's record, not for the records of all its keys.
const LEFT: usize = 5 << 10;

/// Their records, 12 bytes and more each, pass `LEFT`. A command takes 1,024
/// arguments.
const PAIRS: usize = 510;

fn stats(quiet: &Quiet, cell: usize) -> inf_server::DurableStats {
    quiet.node.plane(cell).durable_stats().expect("the cell's durable plane")
}

fn step_until(quiet: &mut Quiet, what: &str, reached: impl Fn(&Quiet) -> bool) {
    for _ in 0..STEPS_MAX {
        if reached(quiet) {
            return;
        }
        quiet.step();
    }
    panic!("VACUOUS {what}: not reached in {STEPS_MAX} steps");
}

/// The cell's one frame slot is held by an `always` write's frame, so what is
/// staged behind it stays in the buffer. A `SET` nearly fills the buffer, then
/// an `MSET` comes whose records are more than what is left. Oracle: the
/// `MSET` waits, and both answer once the frame is written. Counted by its
/// first key alone it is let in, and its staging stops the node
/// (`admission pre-checked`).
#[test]
fn a_durable_mset_is_admitted_by_every_key() {
    let scenario = DurableScenario {
        cells: 2,
        io_mode: SegmentIoMode::Direct,
        frames_in_flight: 1,
        segment_bytes: 256 << 10,
        ckpt_interval_bytes: 0,
        ckpt_section_bound: None,
        fill: Default::default(),
        group: Default::default(),
        ..DurableScenario::m2_durable(1)
    };
    let keys: Vec<Vec<u8>> = (0..PAIRS).map(|n| format!("{{h}}{n:03}").into_bytes()).collect();
    let mut owners = Vec::new();
    for home in 0..2 {
        let mut quiet = Quiet::boot_scenario(&scenario, 0);
        let mut clients = [&b"always"[..], b"everysec"].map(|class| {
            let mut client = MiniClient::connect(&mut quiet.node, home);
            let create: &[&[u8]] =
                &[b"INF.NS", b"CREATE", class, b"MODE", b"durable", b"FSYNC", class];
            assert_eq!(quiet.call(&mut client, create, "CREATE"), b"+OK\r\n");
            assert_eq!(quiet.call(&mut client, &[b"INF.NS", b"USE", class], "USE"), b"+OK\r\n");
            client
        });
        let [always, everysec] = &mut clients;
        let before = [0, 1].map(|cell| stats(&quiet, cell).records_appended);
        assert_eq!(quiet.call(always, &[b"SET", b"{h}", b"v"], "SET"), b"+OK\r\n");
        let wrote = |cell: &usize| stats(&quiet, *cell).records_appended > before[*cell];
        let owner = (0..2).find(wrote).expect("VACUOUS owner-unknown");
        owners.push(owner == usize::from(home));

        quiet.disk.hold_barriers(Some(|_| true));
        always.send(&mut quiet.node, &[b"SET", b"{h}", b"v"]);
        step_until(&mut quiet, "frame-not-out", |quiet| {
            stats(quiet, owner).frames_in_flight_now == 1
        });
        let capacity = stats(&quiet, owner).staging_capacity_bytes as usize;
        everysec.send(&mut quiet.node, &[b"SET", b"{h}most", &vec![b'v'; capacity - LEFT]]);
        step_until(&mut quiet, "buffer-not-filled", |quiet| {
            stats(quiet, owner).records_staged == 1
        });
        let mut mset: Vec<&[u8]> = vec![b"MSET"];
        mset.extend(keys.iter().flat_map(|key| [&key[..], b"1"]));
        everysec.send(&mut quiet.node, &mset);
        step_until(&mut quiet, "mset-not-parked", |quiet| {
            stats(quiet, owner).admission_parked_total > 0
        });
        assert_eq!(stats(&quiet, owner).records_staged, 1, "the MSET staged a record");

        quiet.disk.hold_barriers(None);
        let mut answered = 0;
        for _ in 0..STEPS_MAX {
            quiet.step();
            while let Some(reply) = everysec.recv(&mut quiet.node) {
                assert_eq!(reply, b"+OK\r\n");
                answered += 1;
            }
            if answered == 2 {
                break;
            }
        }
        assert_eq!(answered, 2, "the SET and the MSET were not both answered");
        let last = quiet.call(everysec, &[b"GET", &keys[PAIRS - 1]], "GET");
        assert_eq!(last, b"$1\r\n1\r\n");
    }
    owners.sort_unstable();
    assert_eq!(
        owners,
        [false, true],
        "VACUOUS one-route: a client is on the keys' cell, one is not"
    );
}
