//! A fabric drain's named applies run as one batch, as `infinityd` ships
//! (`--fabric-apply-prefetch`). Each cell of a durable node draws at its boot
//! whether it runs them so or one by one: a batch asks for the store's lines
//! earlier and changes nothing else, so no scenario tells the two apart. The
//! tests here force one or the other.

use std::cell::Cell;

use inf_foundation::time::Nanos;
use inf_log::fs::SegmentFs;
use inf_server::{PlaneObserver, ServerPlane};

thread_local! {
    static FORCED: Cell<Option<bool>> = const { Cell::new(None) };
}

/// The stream's own salt: no other draw of a scenario moves.
const SALT: u64 = 0xD15A_7C40_0002;

/// Sets how `cell`, built at the boot that stands at `booted`, runs them.
pub(super) fn arm<O, F>(plane: &mut ServerPlane<O, F>, seed: u64, booted: Nanos, cell: u16)
where
    O: PlaneObserver + 'static,
    F: SegmentFs + Clone + 'static,
{
    let drawn = || crate::dispatch_path::drawn_bit(SALT, seed, booted, cell);
    plane.set_fabric_apply_prefetch(FORCED.get().unwrap_or_else(drawn));
}

#[cfg(test)]
mod tests {
    use inf_foundation::rng::{Entropy, SplitMix64};
    use inf_store::SlotRouter;

    use super::super::park::Quiet;
    use super::super::stage_bound::{
        OK, answered, client_of, hold_the_frame_slot, pipeline, scenario, stats, step_until,
        value_that_leaves,
    };
    use super::super::{DurableScenario, MiniClient};
    use super::FORCED;

    /// Runs `run` with every cell this thread boots in it staging, or none.
    fn forced<T>(staged: bool, run: impl FnOnce() -> T) -> T {
        /// Ends the forcing on an unwind too.
        struct Ends;
        impl Drop for Ends {
            fn drop(&mut self) {
                FORCED.set(None);
            }
        }
        let _ends = Ends;
        FORCED.set(Some(staged));
        run()
    }

    /// The namespaces a batch may hold, and the tiered one it leaves to the
    /// pump.
    const NAMESPACES: [&str; 4] = ["memory", "everysec", "always", "tiered"];

    /// The cell that owns every key of the tag `{h}`, and the other.
    fn owner_and_other() -> (usize, usize) {
        let owner = SlotRouter::new_contiguous(2).cell_of(SlotRouter::slot_of(b"{h}"));
        (usize::from(owner.0), 1 - usize::from(owner.0))
    }

    /// A client on the cell that does not own `{h}`, bound to `name`.
    fn remote(quiet: &mut Quiet, name: &str) -> MiniClient {
        let (_, other) = owner_and_other();
        let mode: &[&[u8]] = match name {
            "memory" => &[b"MODE", b"memory"],
            "tiered" => &[b"MODE", b"durable", b"FSYNC", b"everysec", b"MEM-BUDGET", b"64mb"],
            class => return client_of(quiet, other, class.as_bytes()),
        };
        let mut client = MiniClient::connect(&mut quiet.node, other);
        let create = [&[&b"INF.NS"[..], b"CREATE", name.as_bytes()], mode].concat();
        quiet.call(&mut client, &create, "CREATE");
        let bind: &[&[u8]] = &[b"INF.NS", b"USE", name.as_bytes()];
        assert_eq!(quiet.call(&mut client, bind, "USE"), OK);
        client
    }

    fn batches(quiet: &Quiet) -> u64 {
        quiet.node.plane(owner_and_other().0).named_apply_batches()
    }

    fn sent(quiet: &mut Quiet, client: &mut MiniClient, commands: &[Vec<Vec<u8>>]) -> Vec<String> {
        let argvs: Vec<Vec<&[u8]>> =
            commands.iter().map(|argv| argv.iter().map(Vec::as_slice).collect()).collect();
        let argvs: Vec<&[&[u8]]> = argvs.iter().map(Vec::as_slice).collect();
        let shown = |reply: &Vec<u8>| String::from_utf8_lossy(reply).into_owned();
        pipeline(quiet, client, &argvs).iter().map(shown).collect()
    }

    /// A word of a script: `K` a key by its letter, `W` a value over what a
    /// staged apply may carry.
    fn argv_of(command: &str) -> Vec<Vec<u8>> {
        let word = |word: &str| match word {
            "a" | "b" | "c" => format!("{{h}}{word}").into_bytes(),
            "W" => wide(),
            word => word.as_bytes().to_vec(),
        };
        command.split(' ').map(word).collect()
    }

    fn wide() -> Vec<u8> {
        vec![b'w'; 2_000]
    }

    fn bulk(value: &[u8]) -> String {
        format!("${}\r\n{}\r\n", value.len(), String::from_utf8_lossy(value))
    }

    /// An `always` write of the cell is answered once every record staged
    /// before it is on the disk: what stood before the cut stands after it.
    fn cut(mut quiet: Quiet, scenario: &DurableScenario) -> Quiet {
        let mut last = remote(&mut quiet, "always");
        assert_eq!(quiet.call(&mut last, &[b"SET", b"{h}", b"w"], "SET"), OK);
        quiet.cut_and_reboot(scenario)
    }

    /// One pipeline over one key and its neighbour answers in the order it was
    /// sent, whatever its members are: a value that is staged and one too large
    /// for it, a refused condition, an error, a delete and a write after it.
    /// The last write is what a cut leaves.
    #[test]
    fn a_drain_of_named_applies_answers_in_the_order_it_was_sent() {
        let script = [
            ("SET a 1", OK_TEXT.to_string()),
            ("SET a 2", OK_TEXT.to_string()),
            ("SET a W", OK_TEXT.to_string()),
            ("GET a", bulk(&wide())),
            ("SET a 3 NX", "$-1\r\n".to_string()),
            ("INCR a", "-ERR value is not an integer or out of range\r\n".to_string()),
            ("SET b 5", OK_TEXT.to_string()),
            ("INCR b", ":6\r\n".to_string()),
            ("DEL a", ":1\r\n".to_string()),
            ("GET a", "$-1\r\n".to_string()),
            ("MSET a 7 b 8 c 9 a 7 b 8 c 9 a 7 b 8 c 9", OK_TEXT.to_string()),
            ("GET b", bulk(b"8")),
            ("SET a last", OK_TEXT.to_string()),
            ("APPEND b 0", ":2\r\n".to_string()),
        ];
        let commands: Vec<_> = script.iter().map(|(command, _)| argv_of(command)).collect();
        let expected: Vec<_> = script.iter().map(|(_, reply)| reply.clone()).collect();
        for name in NAMESPACES {
            forced(true, || {
                let scenario = scenario();
                let mut quiet = Quiet::boot_scenario(&scenario, 0);
                let mut client = remote(&mut quiet, name);
                let before = batches(&quiet);
                let answers = sent(&mut quiet, &mut client, &commands);
                assert_eq!(answers, expected, "batch-order: {name}");
                let held = batches(&quiet) - before;
                assert_eq!(held > 0, name != "tiered", "VACUOUS {name}: {held} batches of two");
                if name == "memory" {
                    return;
                }
                let mut quiet = cut(quiet, &scenario);
                let mut client = remote(&mut quiet, name);
                let after = sent(&mut quiet, &mut client, &["GET a", "GET b"].map(argv_of));
                assert_eq!(after, [bulk(b"last"), bulk(b"80")], "write-not-recovered: {name}");
            });
        }
    }

    const OK_TEXT: &str = "+OK\r\n";

    /// An apply that finds no room in the log's buffer parks, and those of its
    /// connection after it in the same batch wait behind it, though they fit.
    #[test]
    fn an_apply_behind_one_that_parked_in_its_batch_waits_its_turn() {
        // Room for a `SET` of one byte as its admission counts it, and not for
        // one of a hundred.
        const LEFT: usize = 260;
        forced(true, || {
            let scenario = scenario();
            let mut quiet = Quiet::boot_scenario(&scenario, 0);
            let mut always = client_of(&mut quiet, 0, b"always");
            let [mut client, mut beside] = [(); 2].map(|()| remote(&mut quiet, "everysec"));
            let owner = hold_the_frame_slot(&mut quiet, &mut always);
            let filler = value_that_leaves(&quiet, owner, b"{h}f", LEFT);
            beside.send(&mut quiet.node, &[b"SET", b"{h}f", &filler]);
            let filled = |quiet: &Quiet| stats(quiet, owner).records_staged == 1;
            step_until(&mut quiet, "buffer-not-filled", filled);

            let before = batches(&quiet);
            let large = [b"SET".to_vec(), b"{h}a".to_vec(), vec![b'l'; 100]].to_vec();
            for argv in [large, argv_of("SET a 1"), argv_of("SET b 1")] {
                let argv: Vec<&[u8]> = argv.iter().map(Vec::as_slice).collect();
                client.send(&mut quiet.node, &argv);
            }
            step_until(&mut quiet, "batch-of-two", |quiet| batches(quiet) > before);
            assert_eq!(stats(&quiet, owner).admission_parked_total, 1, "VACUOUS: none parked");
            quiet.disk.hold_barriers(None);
            assert_eq!(answered(&mut quiet, &mut beside), OK);
            for _ in 0..3 {
                assert_eq!(answered(&mut quiet, &mut client), OK);
            }

            let reads = ["GET a", "GET b"].map(argv_of);
            let last = [bulk(b"1"), bulk(b"1")];
            assert_eq!(sent(&mut quiet, &mut client, &reads), last, "batch-order: one passed it");
            let mut quiet = cut(quiet, &scenario);
            let mut client = remote(&mut quiet, "everysec");
            assert_eq!(sent(&mut quiet, &mut client, &reads), last, "write-not-recovered");
        });
    }

    fn random_command(rng: &mut SplitMix64) -> Vec<Vec<u8>> {
        const FORMS: [&str; 24] = [
            "GET K",
            "GET K",
            "GET K",
            "SET K V",
            "SET K V",
            "SET K V",
            "SET K W",
            "SET K V PX 90000",
            "SET K V NX",
            "SET K V XX GET",
            "SET K V KEEPTTL",
            "SET K V BADOPTION",
            "DEL K",
            "EXISTS K",
            "PEXPIRE K 80000",
            "PERSIST K",
            "INCR K",
            "APPEND K V",
            "GETDEL K",
            "RENAME K K",
            "MSET K V K V",
            "MSET K V K V K V K V K V K V K V K V",
            "GET K K",
            "GET",
        ];
        let mut roll = |below: usize| (rng.next_u64() % below as u64) as usize;
        let words = FORMS[roll(FORMS.len())].split(' ').map(|word| match word {
            "K" => ["a", "b", "c"][roll(3)].to_string(),
            "V" => (roll(10) as u64 * 10_u64.pow(roll(3) as u32 * 7)).to_string(),
            word => word.to_string(),
        });
        argv_of(&words.collect::<Vec<_>>().join(" "))
    }

    /// What one run of the random batches answered, before and after a cut.
    fn random_run(staged: bool, seed: u64) -> (Vec<Vec<String>>, u64) {
        forced(staged, || {
            let scenario = scenario();
            let mut quiet = Quiet::boot_scenario(&scenario, 0);
            let mut rng = SplitMix64::new(seed);
            let reads = ["a", "b", "c"].map(|key| argv_of(&format!("GET {key}")));
            let mut clients = NAMESPACES.map(|name| remote(&mut quiet, name));
            let mut answers = Vec::new();
            for _ in 0..12 {
                for client in &mut clients {
                    let count = 2 + rng.next_u64() % 14;
                    let commands: Vec<_> = (0..count).map(|_| random_command(&mut rng)).collect();
                    answers.push(sent(&mut quiet, client, &commands));
                }
            }
            let held = batches(&quiet);
            let mut left = Vec::new();
            for client in &mut clients[1..] {
                left.push(sent(&mut quiet, client, &reads));
            }
            let mut quiet = cut(quiet, &scenario);
            for (name, left) in NAMESPACES[1..].iter().zip(&left) {
                let mut client = remote(&mut quiet, name);
                let found = sent(&mut quiet, &mut client, &reads);
                assert_eq!(&found, left, "write-not-recovered: {name}, seed {seed}");
            }
            answers.extend(left);
            (answers, held)
        })
    }

    /// Random pipelines over three keys in a memory, two durable and a tiered
    /// namespace answer alike whether a drain's applies run as one batch or one
    /// by one, and leave the same, which a cut keeps.
    #[test]
    fn random_drains_answer_as_their_applies_do_one_by_one() {
        let mut held = 0;
        for seed in 0..12 {
            let [batched, single] = [true, false].map(|staged| random_run(staged, seed));
            for (at, (one, other)) in batched.0.iter().zip(&single.0).enumerate() {
                assert_eq!(one, other, "batch-order: seed {seed}, pipeline {at}");
            }
            assert_eq!(single.1, 0, "a cell that runs them one by one held a batch");
            held += batched.1;
        }
        assert!(held > 200, "VACUOUS: {held} batches of two named applies or more");
    }
}
