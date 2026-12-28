//! Every row of every milestone's file is owed by the command it names.

use super::*;
use crate::cli::Flags;
use crate::gaterun::GATE_RUN_FLAGS;

const FILES: [&str; 6] = ["m0", "m1", "m2", "m3", "m4", "m4.5"];

fn file(milestone: &str) -> String {
    format!("{}/../../docs/milestones/{milestone}-gates.toml", env!("CARGO_MANIFEST_DIR"))
}

/// The readers that a verb declares for the words of a command: its last flag gets a value where it
/// takes one. `None` for a command that is no verb of this harness.
fn declared(command: &str) -> Option<Vec<Reader>> {
    let mut words: Vec<String> = command.split(' ').map(String::from).collect();
    let verb = words.remove(0);
    let lists = match verb.as_str() {
        "gate-run" => GATE_RUN_FLAGS,
        "ycsb" => crate::ycsb::FLAGS,
        _ => return None,
    };
    let milestone = (verb == "gate-run").then(|| words.remove(0));
    if let Some(last) = words.last().and_then(|word| word.strip_prefix("--"))
        && !lists.0.contains(&last)
    {
        words.push("x".into());
    }
    let flags = Flags::parse(&words, lists.0, lists.1).expect("the reader's words are its flags");
    Some(match milestone.as_deref() {
        None => crate::ycsb::readers(&flags).unwrap(),
        Some("m0") => vec![Reader::M0],
        Some("m1") => crate::m1rows::readers(&flags),
        Some("m2") => crate::m2rows::readers(&flags),
        Some("m4") => vec![Reader::M4],
        Some("m4.5") => crate::m45rows::readers(&flags).unwrap(),
        Some(other) => panic!("no milestone {other}"),
    })
}

#[test]
fn every_row_is_owed_by_the_command_it_names() {
    for milestone in FILES {
        for gate in load(&file(milestone)).expect("the file parses") {
            let command = gate.reader.command();
            if let Some(owed) = declared(command) {
                assert!(owed.contains(&gate.reader), "{milestone} {}: {command} owes it", gate.id);
            }
        }
    }
}

/// A reader outside the harness is one a person can start: the engine's own scripts, recipes and
/// workflows are in its tree. A tool that lives elsewhere is named without a path.
#[test]
fn a_reader_of_this_repository_is_in_it() {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
    let recipes = std::fs::read_to_string(format!("{root}/justfile")).unwrap();
    let mut judged = 0;
    for reader in Reader::ALL {
        let command = reader.command();
        let there = if let Some(recipe) = command.strip_prefix("just ") {
            recipes.lines().any(|line| line.split([' ', ':']).next() == Some(recipe))
        } else if command.starts_with("scripts/") {
            std::path::Path::new(&format!("{root}/{command}")).exists()
        } else if command.ends_with(".yml") {
            std::path::Path::new(&format!("{root}/.github/workflows/{command}")).exists()
        } else {
            continue;
        };
        judged += 1;
        assert!(there, "{command} is not in this repository");
    }
    assert!(judged >= 6, "recipes, scripts and a workflow are among the readers");
}

/// What each command covers beside its own rows, and what covers none.
#[test]
fn a_run_owes_what_it_covers() {
    let of = |command: &str| declared(command).unwrap();
    assert_eq!(of("gate-run m1"), [Reader::M1, Reader::M1EmptyNode]);
    assert_eq!(of("gate-run m1 --only-empty-node"), [Reader::M1EmptyNode]);
    assert_eq!(of("gate-run m1 --only-subscribed-commands"), []);
    assert_eq!(of("gate-run m2"), [Reader::M2, Reader::M2Always, Reader::M2Everysec]);
    assert_eq!(of("gate-run m2 --only-always"), [Reader::M2Always]);
    assert_eq!(of("gate-run m2 --only-everysec"), [Reader::M2Everysec]);
    assert_eq!(of("gate-run m2 --skip-pressure"), of("gate-run m2"), "a skip waives nothing");
    assert_eq!(of("gate-run m4.5"), [Reader::S29, Reader::S27, Reader::S35, Reader::S36]);
    assert_eq!(of("gate-run m4.5 --only-s14"), []);
    assert_eq!(of("gate-run m4.5 --only-s37 --s37-dbsize"), []);
    assert_eq!(of("gate-run m4.5 --only-s37 --s37-ticketed-del"), []);
    assert_eq!(of("gate-run m4.5 --only-s17").len(), 4, "the boot runs only when it is named");
    assert_eq!(of("ycsb"), [Reader::Ycsb]);
    assert_eq!(of("ycsb --skip-fill"), [Reader::Ycsb], "a soak's leg is a run like another");
    assert_eq!(of("ycsb --hot-set-reference"), [Reader::Ycsb, Reader::YcsbHotSet]);
    assert_eq!(of("ycsb --fill-only"), []);
    assert_eq!(of("ycsb --named-absent"), []);
    assert_eq!(of("ycsb --dataset-multiple 1"), [], "the hot set's reference leg");
    assert_eq!(of("ycsb --dataset-multiple 2"), [Reader::Ycsb]);
}

fn parsed(name: &str, reader: &str) -> Result<Vec<Gate>, String> {
    let path = std::env::temp_dir().join(format!("inf-bench-reader-{}-{name}", std::process::id()));
    let row = format!("[[gate]]\nid = \"probe\"\nsource = \"probe:value\"\n{reader}\n");
    std::fs::write(&path, row).unwrap();
    let read = load(path.to_str().unwrap());
    std::fs::remove_file(&path).unwrap();
    read
}

#[test]
fn a_row_nobody_reads_stops_the_file() {
    let refused = parsed("none", "").expect_err("no reader");
    assert!(refused.contains("gate \"probe\" names no reader"), "{refused}");
    // The last row of a file and one before it are closed at two places.
    let refused = parsed("first", "[[gate]]\nid = \"next\"\nreader = \"gate-run m4\"")
        .expect_err("the first has none");
    assert!(refused.contains("\"probe\""), "{refused}");
}

#[test]
fn a_readers_name_misspelt_stops_the_file() {
    let refused = parsed("misspelt", "reader = \"gate-run m44\"").expect_err("no such reader");
    assert!(refused.contains(":4: no reader is named \"gate-run m44\""), "{refused}");
    assert_eq!(parsed("right", "reader = \"gate-run m4\"").unwrap()[0].reader, Reader::M4);
}
