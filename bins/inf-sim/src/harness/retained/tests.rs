use std::path::Path;

use super::oracle::Letter;
use super::replay;
use super::trace::Trace;

/// The letters `PLANT_PROPERTY` plants: each must be red in at least one
/// fixture (the replay's liveness).
const PLANTED: [Letter; 10] = [
    Letter::B,
    Letter::R,
    Letter::F,
    Letter::O,
    Letter::V,
    Letter::M,
    Letter::W,
    Letter::H,
    Letter::L,
    Letter::P,
];

fn fixtures() -> Vec<(String, Trace)> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/retained");
    let mut names: Vec<_> = std::fs::read_dir(&dir)
        .expect("the retained fixtures' directory")
        .map(|entry| {
            entry.expect("a fixture entry").file_name().into_string().expect("a UTF-8 name")
        })
        .filter(|name| name.ends_with(".trace"))
        .collect();
    names.sort();
    names
        .into_iter()
        .map(|name| {
            let text = std::fs::read_to_string(dir.join(&name)).expect("a fixture's text");
            let trace =
                Trace::read(&text).unwrap_or_else(|bad| panic!("{name}:{}: {}", bad.line, bad.why));
            (name, trace)
        })
        .collect()
}

/// On every fixture the port's verdict is the model's, step by step;
/// a plain trace is green, a planted one red on its plant's letter, and
/// every planted letter is red somewhere.
#[test]
fn retained_port_replays_the_model() {
    let mut reds = Vec::new();
    let mut plain = 0;
    let mut disagree = Vec::new();
    for (name, trace) in fixtures() {
        if let Some(why) = replay(&trace) {
            disagree.push(format!("{name}: {why}"));
        }
        let stem = name.trim_end_matches(".trace");
        let (head, plant) =
            stem.split_once('-').expect("a fixture is <letter>-<plant> or plain-<config>");
        if head == "plain" {
            assert_eq!(trace.plant, None, "{name}: a plain trace names no plant");
            assert_eq!(trace.red, None, "{name}: a plain trace is green");
            plain += 1;
            continue;
        }
        let letter = head.chars().next().and_then(Letter::of).expect("a planted fixture's letter");
        assert_eq!(trace.plant.as_deref(), Some(plant), "{name}: its header names its plant");
        assert!(
            trace.red.as_ref().is_some_and(|red| red.contains(&letter)),
            "{name}: red on {letter:?}"
        );
        reds.push(letter);
    }
    assert!(disagree.is_empty(), "the port disagrees with the model:\n{}", disagree.join("\n"));
    assert!(plain >= 3, "one plain trace a configuration");
    for letter in PLANTED {
        assert!(reds.contains(&letter), "no fixture is red on {}", letter.name());
    }
}

/// The reader is total: a bad line is a typed error naming it.
#[test]
fn retained_trace_reader_refuses_a_bad_line() {
    let good = concat!(
        "trace 1 seed 0 config floor plant - steps 1\nstep 1 maintain\nresult -\n",
        "counts 0 0 0 0 0\nqueue\ndrained\nverdict green\n",
    );
    assert!(Trace::read(good).is_ok());
    for (bad, line) in [
        (good.replace("trace 1", "trace 2"), 1),
        (good.replace("counts 0 0 0 0 0", "counts 0 0 0"), 4),
        (good.replace("result -", "effect wobble 1"), 3),
        (good.replace("verdict green", "verdict red q"), 7),
        (good.replace("queue", "queue [x"), 5),
    ] {
        let found = Trace::read(&bad).err().map(|e| e.line);
        assert_eq!(found, Some(line), "{bad:?}");
    }
    assert!(Trace::read(good.trim_end()).is_err(), "no final LF");
    assert!(Trace::read(&good.replace("verdict green\n", "")).is_err(), "no verdict");
}
