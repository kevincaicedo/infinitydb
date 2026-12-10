use std::path::Path;

use inf_foundation::CellId;
use inf_server::RetainedStep;
use inf_store::{
    ArenaKind, EffectKey, EffectOwner, FreedBody, Lent, RetainedEffect, RetainedRead, RetiredCause,
    StreamKind,
};

use super::adapter::Port;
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

fn at(addr: u64) -> EffectKey {
    EffectKey { store: Lent::Db(0), instance: 1, arena: ArenaKind::Record, addr }
}

fn owner(slot: u32) -> EffectOwner {
    EffectOwner { slot, generation: 1 }
}

fn opened(slot: u32) -> RetainedEffect {
    RetainedEffect::Opened {
        owner: owner(slot),
        kind: StreamKind::Read,
        store: Lent::Db(0),
        instance: 1,
    }
}

fn captured(slot: u32, addr: u64, key_hash: u64) -> RetainedEffect {
    RetainedEffect::Captured { owner: owner(slot), version: at(addr), key_hash }
}

fn holding(references: u32, expired_keys: u64) -> RetainedRead {
    RetainedRead {
        references,
        expired_keys,
        cap_bytes: 1 << 20,
        releases_per_turn: 4,
        ..Default::default()
    }
}

/// A key's link (ADR-0229 A2): a capture of a key the port books to
/// another version not yet unlinked is red, a retirement the log missed;
/// the same version captured twice is not.
#[test]
fn a_capture_of_a_key_booked_to_a_live_version_is_red() {
    let missed = |second: u64| {
        let mut port = Port::default();
        let first = [opened(1), captured(1, 100, 7)];
        port.on_retained(CellId(0), RetainedStep::Command, &first, &holding(1, 0));
        let again = [opened(2), captured(2, second, 7)];
        port.on_retained(CellId(0), RetainedStep::Command, &again, &holding(2, 0));
        port.violations.iter().any(|(_, v)| v.contains("a retirement the log missed"))
    };
    assert!(missed(200), "a second version of a booked key is red");
    assert!(!missed(100), "the booked version captured again is green");
}

/// A reap inside an open's engine step is a writer's
/// sub-step by its cause register, and the open's later effects keep the
/// open's kind.
#[test]
fn a_reap_inside_an_open_is_its_own_writer_step_and_the_open_resumes() {
    let mut port = Port::default();
    port.deadlines.insert(9, 0);
    let batch = [
        opened(1),
        RetainedEffect::Retired {
            version: at(900),
            bytes: 10,
            held: false,
            cause: RetiredCause::Expiry,
            key_hash: 9,
        },
        RetainedEffect::Freed { body: FreedBody::Version(at(900)), at: 1 },
        captured(1, 100, 7),
    ];
    port.on_retained(CellId(0), RetainedStep::Command, &batch, &holding(1, 1));
    assert!(port.violations.is_empty(), "{:?}", port.violations);
}

/// A stream that ends at its last chunk is consumed: its `Last` step is
/// the model's `pull` whose fourth word is true, its own end. Read as a
/// `pull` with that word false, the end is a stream released for nothing.
#[test]
fn a_stream_ended_at_its_last_chunk_is_consumed() {
    let mut port = Port::default();
    let open = [opened(1), captured(1, 100, 7)];
    port.on_retained(CellId(0), RetainedStep::Command, &open, &holding(1, 0));
    port.on_retained(CellId(0), RetainedStep::Ask, &[asked(1)], &holding(1, 0));
    let pulled = [RetainedEffect::Pulled { owner: owner(1) }];
    port.on_retained(CellId(0), RetainedStep::Pull, &pulled, &holding(1, 0));
    let last = [
        RetainedEffect::Ended { owner: owner(1), capped: None },
        RetainedEffect::Returned { owner: owner(1), version: at(100) },
    ];
    port.on_retained(CellId(0), RetainedStep::Last, &last, &holding(0, 0));
    assert!(port.violations.is_empty(), "{:?}", port.violations);
    assert_eq!(port.engaged().get("consumed"), Some(&1), "{:?}", port.engaged());
}

fn asked(slot: u32) -> RetainedEffect {
    RetainedEffect::Asked { owner: owner(slot) }
}
