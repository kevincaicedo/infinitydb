use std::path::Path;

use inf_foundation::CellId;
use inf_server::RetainedStep;
use inf_store::{
    ArenaKind, EffectKey, EffectOwner, FreedBody, Lent, RetainedEffect, RetainedRead, RetiredCause,
    StreamKind,
};

use super::adapter::{Cause, Port};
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

fn retired(version: EffectKey, cause: RetiredCause, key_hash: u64) -> [RetainedEffect; 2] {
    [
        RetainedEffect::Retired { version, bytes: 10, held: false, cause, key_hash },
        RetainedEffect::Freed { body: FreedBody::Version(version), at: 1 },
    ]
}

fn body(addr: u64) -> EffectKey {
    EffectKey { arena: ArenaKind::Doc, ..at(addr) }
}

/// A document's death retires its record, a shell, beside its body: the
/// shell is judged as a version but engages no pair, so an unheld pair is
/// reached only by an unheld body. Red when the shell counts.
#[test]
fn a_documents_shell_engages_no_retirement_pair() {
    let mut port = Port::default();
    port.ledger.insert(7, Some(Cause::Delete));
    let mut batch = retired(at(100), RetiredCause::Step, 7).to_vec();
    batch.extend(retired(body(200), RetiredCause::Step, 7));
    port.on_retained(CellId(0), RetainedStep::Command, &batch, &holding(0, 0));
    assert!(port.violations.is_empty(), "{:?}", port.violations);
    assert_eq!(port.engaged().get("[unheld,delete]"), Some(&1), "{:?}", port.engaged());
    // An inline document's record is its body: no shell.
    port.ledger.insert(8, Some(Cause::Delete));
    let alone = retired(at(300), RetiredCause::Step, 8);
    port.on_retained(CellId(0), RetainedStep::Command, &alone, &holding(0, 0));
    assert_eq!(port.engaged().get("[unheld,delete]"), Some(&2), "{:?}", port.engaged());
}

/// A command's retirement takes its cause from the last command that named
/// the key: a read or no command is red, as is an eviction of a key the
/// scenario did not keep.
#[test]
fn a_retirement_reads_its_cause_from_a_write_of_its_key() {
    let red = |ledger: Option<Option<Cause>>, cause: RetiredCause, kept: bool| {
        let mut port = Port::default();
        if let Some(cause) = ledger {
            port.ledger.insert(7, cause);
        }
        if kept {
            port.kept.insert(7);
        }
        port.eviction_phase = true;
        let batch = retired(at(100), cause, 7);
        let evicted = u64::from(cause == RetiredCause::Eviction);
        let read = RetainedRead { evicted_keys: evicted, ..holding(0, 0) };
        port.on_retained(CellId(0), RetainedStep::Command, &batch, &read);
        !port.violations.is_empty()
    };
    assert!(!red(Some(Some(Cause::Overwrite)), RetiredCause::Step, true), "a write's");
    assert!(red(Some(None), RetiredCause::Step, true), "a read's Step retirement");
    assert!(red(None, RetiredCause::Step, true), "a key no command named");
    assert!(!red(Some(None), RetiredCause::Eviction, true), "a kept key evicted");
    assert!(red(Some(None), RetiredCause::Eviction, false), "an unkept key evicted");
}

/// The books hold the versions that still exist: a version freed and
/// named by no stream leaves them at its step's end; one a stream still
/// names stays until its holder returns it.
#[test]
fn a_freed_version_leaves_the_books_once_no_stream_names_it() {
    let mut port = Port::default();
    port.ledger.insert(7, Some(Cause::Delete));
    for addr in [100, 200, 300] {
        let batch = retired(at(addr), RetiredCause::Step, 7);
        port.on_retained(CellId(0), RetainedStep::Command, &batch, &holding(0, 0));
    }
    assert!(port.violations.is_empty(), "{:?}", port.violations);
    assert_eq!(port.books(), 0, "three versions freed, none left in the books");
}

fn edited(version: EffectKey, key_hash: u64) -> RetainedEffect {
    RetainedEffect::Edited { version, bytes: 10, key_hash }
}

/// A document's record rewritten in place beside its body's retirement or
/// rewrite is its shell too (a tape overwritten to an inline value; a tape
/// rewritten in place, record and blob): judged as a version, it engages
/// no `[unheld,edit]`. A record edited alone is an
/// inline document's body, and engages it. Red when the rule takes only a
/// `Retired` shell.
#[test]
fn a_documents_shell_rewritten_beside_its_body_engages_no_edit_pair() {
    let mut port = Port::default();
    port.ledger.insert(7, Some(Cause::Overwrite));
    let mut batch = vec![edited(at(100), 7)];
    batch.extend(retired(body(200), RetiredCause::Step, 7));
    port.on_retained(CellId(0), RetainedStep::Command, &batch, &holding(0, 0));
    assert!(port.violations.is_empty(), "{:?}", port.violations);
    assert_eq!(port.engaged().get("[unheld,edit]"), None, "{:?}", port.engaged());
    assert_eq!(port.engaged().get("[unheld,overwrite]"), Some(&1), "{:?}", port.engaged());
    // Both rewritten in place: the body's edit alone engages the pair.
    let both = [edited(at(300), 8), edited(body(400), 8)];
    port.on_retained(CellId(0), RetainedStep::Command, &both, &holding(0, 0));
    assert_eq!(port.engaged().get("[unheld,edit]"), Some(&1), "{:?}", port.engaged());
    // An inline document's record is its body: no shell.
    port.on_retained(CellId(0), RetainedStep::Command, &[edited(at(500), 9)], &holding(0, 0));
    assert!(port.violations.is_empty(), "{:?}", port.violations);
    assert_eq!(port.engaged().get("[unheld,edit]"), Some(&2), "{:?}", port.engaged());
}

/// A stream's books leave at the end of the batch that holds its `Ended`:
/// a consumed stream's and a cancelled one's at once, a released one's keys
/// kept until its reply's check takes them; an effect naming its owner
/// after that is red. Red when a stream's books outlive it.
#[test]
fn a_streams_books_leave_with_its_end() {
    let mut port = Port::default();
    let cell = CellId(0);
    port.on_retained(
        cell,
        RetainedStep::Command,
        &[opened(1), captured(1, 100, 7)],
        &holding(1, 0),
    );
    port.on_retained(cell, RetainedStep::Ask, &[asked(1)], &holding(1, 0));
    let pulled = [RetainedEffect::Pulled { owner: owner(1) }];
    port.on_retained(cell, RetainedStep::Pull, &pulled, &holding(1, 0));
    let end = |slot: u32, addr: u64| {
        [
            RetainedEffect::Ended { owner: owner(slot), capped: None },
            RetainedEffect::Returned { owner: owner(slot), version: at(addr) },
        ]
    };
    port.on_retained(cell, RetainedStep::Last, &end(1, 100), &holding(0, 0));
    assert_eq!(port.streams_booked(), 0, "a consumed stream leaves the books");
    // Cancelled: its books leave in the cancel's batch.
    port.on_retained(
        cell,
        RetainedStep::Command,
        &[opened(2), captured(2, 200, 8)],
        &holding(1, 0),
    );
    port.on_retained(cell, RetainedStep::Cancel, &end(2, 200), &holding(0, 0));
    assert_eq!(port.streams_booked(), 0, "a cancelled stream leaves the books");
    // Released: its store dropped under it, its next serve ends it with no
    // pull; its key waits for its reply's check, which takes it once.
    port.on_retained(
        cell,
        RetainedStep::Command,
        &[opened(3), captured(3, 300, 9)],
        &holding(1, 0),
    );
    let flush = [RetainedEffect::StoreDropped { store: Lent::Db(0), instance: 1 }];
    port.on_retained(cell, RetainedStep::Command, &flush, &holding(1, 0));
    port.on_retained(cell, RetainedStep::Pull, &end(3, 300), &holding(0, 0));
    assert!(port.violations.is_empty(), "{:?}", port.violations);
    assert_eq!(port.streams_booked(), 1, "the released read's key, its reply not judged");
    assert!(port.take_released(9), "the released read's key");
    assert!(!port.take_released(9), "taken once");
    assert_eq!(port.streams_booked(), 0, "nothing left booked");
    // An effect naming an owner past its end names no stream: red.
    port.on_retained(cell, RetainedStep::Ask, &[asked(1)], &holding(0, 0));
    assert!(
        port.violations.iter().any(|(_, v)| v.contains("which has no stream")),
        "{:?}",
        port.violations
    );
}
